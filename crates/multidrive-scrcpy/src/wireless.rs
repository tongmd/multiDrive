//! Pure-Rust Android 11+ Wireless Debugging (SPAKE2 + TLS 1.3) pairing and direct TCP/TLS ADB sessions.
//! Enables on-device self-driving virtual displays inside an Android APK with zero external `adb` binary.

use adb_client::{ADBDeviceExt, tcp::ADBTcpDevice};
use aes_gcm::{Aes128Gcm, KeyInit, Nonce, aead::Aead};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use curve25519_dalek::{
    constants::ED25519_BASEPOINT_POINT,
    edwards::{CompressedEdwardsY, EdwardsPoint},
    scalar::Scalar,
};
use dashmap::DashMap;
use hkdf::Hkdf;
use num_bigint::{BigUint, ModInverse};
use num_traits::{FromPrimitive, ToPrimitive};
use rcgen::{CertificateParams, KeyPair, PKCS_RSA_SHA256};
use rsa::{
    PrivateKey,
    pkcs8::{DecodePrivateKey, EncodePrivateKey, LineEnding},
    traits::PublicKeyParts,
};
use rustls::{
    ClientConfig, ClientConnection, ServerConfig, ServerConnection, SignatureScheme, StreamOwned,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use sha2::{Digest, Sha256, Sha512};
use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

const RSA_BITS: usize = 2048;
const MODULUS_BYTES: usize = RSA_BITS / 8;
const MODULUS_WORDS: u32 = 64;
const EXPORT_LABEL: &[u8] = b"adb-label\0";
const EXPORT_LEN: usize = 64;
const CLIENT_NAME: &[u8] = b"adb pair client\0";
const SERVER_NAME: &[u8] = b"adb pair server\0";
const HKDF_INFO: &[u8] = b"adb pairing_auth aes-128-gcm key";
const PACKET_VERSION: u8 = 1;
const PACKET_SPAKE2: u8 = 0;
const PACKET_PEER_INFO: u8 = 1;
const PEER_INFO_LEN: usize = 8192;
const PEER_RSA_PUB_KEY: u8 = 0;
const PEER_DEVICE_GUID: u8 = 1;

// BoringSSL SPAKE2 Edwards25519 points M (Alice/Client) and N (Bob/Server).
const POINT_M: [u8; 32] = [
    0x5a, 0xda, 0x7e, 0x4b, 0xf6, 0xdd, 0xd9, 0xad, 0xb6, 0x62, 0x6d, 0x32, 0x13, 0x1c, 0x6b, 0x5c,
    0x51, 0xa1, 0xe3, 0x47, 0xa3, 0x47, 0x8f, 0x53, 0xcf, 0xcf, 0x44, 0x1b, 0x88, 0xee, 0xd1, 0x2e,
];
const POINT_N: [u8; 32] = [
    0x10, 0xe3, 0xdf, 0x0a, 0xe3, 0x7d, 0x8e, 0x7a, 0x99, 0xb5, 0xfe, 0x74, 0xb4, 0x46, 0x72, 0x10,
    0x3d, 0xbd, 0xdc, 0xbd, 0x06, 0xaf, 0x68, 0x0d, 0x71, 0x32, 0x9a, 0x11, 0x69, 0x3b, 0xc7, 0x78,
];

// Ed25519 prime subgroup order l in little-endian u64 limbs.
const ORDER_LIMBS: [u64; 4] = [
    0x5812_631a_5cf5_d3ed,
    0x14de_f9de_a2f7_9cd6,
    0x0000_0000_0000_0000,
    0x1000_0000_0000_0000,
];

static KEY_LOCK: Mutex<()> = Mutex::new(());

#[allow(deprecated)]
fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

#[allow(deprecated)]
fn ensure_rustls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub fn resolve_socket_addr(target: &str) -> Result<SocketAddr> {
    let mapped = match target.trim() {
        "mumu" => "127.0.0.1:16384",
        "ldplayer" | "bluestacks" => "127.0.0.1:5555",
        "nox" => "127.0.0.1:62001",
        other => other,
    };
    mapped
        .to_socket_addrs()
        .with_context(|| format!("invalid socket address {mapped}"))?
        .next()
        .with_context(|| format!("could not resolve {mapped}"))
}

pub struct AdbKeyMaterial {
    pub pem: String,
    pub android_pubkey: String,
    pub cert_der: CertificateDer<'static>,
    pub key_der: PrivatePkcs8KeyDer<'static>,
}

pub fn load_or_create_key(key_path: &Path) -> Result<AdbKeyMaterial> {
    let _guard = KEY_LOCK
        .lock()
        .map_err(|_| anyhow!("ADB key lock poisoned"))?;
    let (pem, rsa_key) = if key_path.exists() {
        let raw = fs::read_to_string(key_path).context("reading ADB RSA key")?;
        let parsed = PrivateKey::from_pkcs8_pem(&raw).context("parsing ADB PKCS#8 key")?;
        (raw, parsed)
    } else {
        if let Some(parent) = key_path.parent() {
            fs::create_dir_all(parent).context("creating ADB key directory")?;
        }
        let mut rng = getrandom::SysRng;
        let generated = PrivateKey::new(&mut rng, RSA_BITS).context("generating 2048-bit RSA")?;
        let encoded = generated
            .to_pkcs8_pem(LineEnding::LF)
            .context("encoding PKCS#8 PEM")?;
        let pem_str = encoded.as_str().to_owned();
        let parent = key_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        tmp.write_all(pem_str.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(key_path)
            .map_err(|e| anyhow!("persisting ADB key: {}", e.error))?;
        (pem_str, generated)
    };
    let android_pubkey = encode_android_pubkey(&rsa_key)?;
    let key_pair = KeyPair::from_pkcs8_pem_and_sign_algo(&pem, &PKCS_RSA_SHA256)
        .context("building X.509 keypair")?;
    let key_der = PrivatePkcs8KeyDer::from(key_pair.serialize_der());
    let cert = CertificateParams::default()
        .self_signed(&key_pair)
        .context("generating self-signed ADB TLS certificate")?;
    let cert_der = cert.der().clone();
    Ok(AdbKeyMaterial {
        pem,
        android_pubkey,
        cert_der,
        key_der,
    })
}

fn encode_android_pubkey(private_key: &PrivateKey) -> Result<String> {
    let exponent = BigUint::from_bytes_be(&private_key.e_bytes())
        .to_u32()
        .context("invalid RSA exponent")?;
    let modulus = BigUint::from_bytes_be(&private_key.n_bytes());
    let r32 = BigUint::from_u64(1u64 << 32).context("r32")?;
    let mut bits = vec![b'1'; 1 + RSA_BITS];
    bits[1..].fill(b'0');
    let r = BigUint::parse_bytes(&bits, 2).context("2^2048")?;
    let rr = r.modpow(&BigUint::from(2u32), &modulus);
    let rem = &modulus % &r32;
    let inv = rem
        .mod_inverse(&r32)
        .and_then(|v| v.to_biguint())
        .context("modulus inverse")?;
    let n0inv = (&r32 - inv).to_u32().context("n0inv")?;

    let pad_le = |val: &BigUint| {
        let mut out = val.to_bytes_le();
        out.resize(MODULUS_BYTES, 0);
        out
    };
    let mut buf = Vec::with_capacity(4 + 4 + MODULUS_BYTES * 2 + 4);
    buf.extend_from_slice(&MODULUS_WORDS.to_le_bytes());
    buf.extend_from_slice(&n0inv.to_le_bytes());
    buf.extend_from_slice(&pad_le(&modulus));
    buf.extend_from_slice(&pad_le(&rr));
    buf.extend_from_slice(&exponent.to_le_bytes());
    Ok(format!("{} multidrive@android", STANDARD.encode(buf)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Client,
    Server,
}

struct BoringSpake2 {
    role: Role,
    priv_key: [u8; 32],
    pw_scalar: [u8; 32],
    pw_hash: [u8; 64],
    my_msg: [u8; 32],
}

fn left_shift_3(n: &mut [u8; 32]) {
    let mut carry = 0u8;
    for byte in n.iter_mut() {
        let next = *byte >> 5;
        *byte = (*byte << 3) | carry;
        carry = next;
    }
}

fn limbs_from_le(bytes: &[u8; 32]) -> [u64; 4] {
    [
        u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
        u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
    ]
}

fn limbs_to_le(limbs: &[u64; 4]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, limb) in limbs.iter().enumerate() {
        out[i * 8..(i + 1) * 8].copy_from_slice(&limb.to_le_bytes());
    }
    out
}

fn limbs_add(a: &mut [u64; 4], b: &[u64; 4]) {
    let mut carry = 0u128;
    for i in 0..4 {
        let sum = u128::from(a[i]) + u128::from(b[i]) + carry;
        a[i] = sum as u64;
        carry = sum >> 64;
    }
}

fn limbs_double(a: &mut [u64; 4]) {
    let b = *a;
    limbs_add(a, &b);
}

fn scalarmult_raw_256(point: &EdwardsPoint, scalar_le: &[u8; 32]) -> EdwardsPoint {
    let mut acc = EdwardsPoint::default();
    for byte in scalar_le.iter().rev() {
        for bit in (0..8).rev() {
            acc = acc + acc;
            if (byte >> bit) & 1 == 1 {
                acc += point;
            }
        }
    }
    acc
}

impl BoringSpake2 {
    fn start(role: Role, password: &[u8]) -> Result<Self> {
        let mut raw_priv = [0u8; 64];
        raw_priv.copy_from_slice(&rand::random::<[u8; 64]>());
        let mut priv_key = Scalar::from_bytes_mod_order_wide(&raw_priv).to_bytes();
        left_shift_3(&mut priv_key);

        let mut pw_hash = [0u8; 64];
        pw_hash.copy_from_slice(&Sha512::digest(password));
        let pw_reduced = Scalar::from_bytes_mod_order_wide(&pw_hash).to_bytes();
        let mut pw_limbs = limbs_from_le(&pw_reduced);
        let mut order = ORDER_LIMBS;
        if pw_limbs[0] & 1 == 1 {
            limbs_add(&mut pw_limbs, &order);
        }
        limbs_double(&mut order);
        if pw_limbs[0] & 2 == 2 {
            limbs_add(&mut pw_limbs, &order);
        }
        limbs_double(&mut order);
        if pw_limbs[0] & 4 == 4 {
            limbs_add(&mut pw_limbs, &order);
        }
        ensure!(
            pw_limbs[0] & 7 == 0,
            "SPAKE2 password scalar cofactor alignment failed"
        );
        let pw_scalar = limbs_to_le(&pw_limbs);

        let p = scalarmult_raw_256(&ED25519_BASEPOINT_POINT, &priv_key);
        let own_point = CompressedEdwardsY(match role {
            Role::Client => POINT_M,
            Role::Server => POINT_N,
        })
        .decompress()
        .context("decompressing SPAKE2 constant")?;
        let mask = scalarmult_raw_256(&own_point, &pw_scalar);
        let my_msg = (p + mask).compress().to_bytes();
        Ok(Self {
            role,
            priv_key,
            pw_scalar,
            pw_hash,
            my_msg,
        })
    }

    fn finish(&self, their_msg: &[u8]) -> Result<[u8; 64]> {
        ensure!(their_msg.len() == 32, "expected 32-byte SPAKE2 peer point");
        let mut peer_bytes = [0u8; 32];
        peer_bytes.copy_from_slice(their_msg);
        let q_star = CompressedEdwardsY(peer_bytes)
            .decompress()
            .context("invalid SPAKE2 peer point")?;
        let peer_point = CompressedEdwardsY(match self.role {
            Role::Client => POINT_N,
            Role::Server => POINT_M,
        })
        .decompress()
        .context("decompressing SPAKE2 peer constant")?;
        let peer_mask = scalarmult_raw_256(&peer_point, &self.pw_scalar);
        let q_ext = q_star - peer_mask;
        let dh_shared = scalarmult_raw_256(&q_ext, &self.priv_key)
            .compress()
            .to_bytes();

        let mut sha = Sha512::new();
        let update_lp = |h: &mut Sha512, data: &[u8]| {
            h.update((data.len() as u64).to_le_bytes());
            h.update(data);
        };
        match self.role {
            Role::Client => {
                update_lp(&mut sha, CLIENT_NAME);
                update_lp(&mut sha, SERVER_NAME);
                update_lp(&mut sha, &self.my_msg);
                update_lp(&mut sha, &peer_bytes);
            }
            Role::Server => {
                update_lp(&mut sha, CLIENT_NAME);
                update_lp(&mut sha, SERVER_NAME);
                update_lp(&mut sha, &peer_bytes);
                update_lp(&mut sha, &self.my_msg);
            }
        }
        update_lp(&mut sha, &dh_shared);
        update_lp(&mut sha, &self.pw_hash);
        let mut key = [0u8; 64];
        key.copy_from_slice(&sha.finalize());
        Ok(key)
    }
}

struct PairingCipher {
    aead: Aes128Gcm,
    enc_seq: u64,
    dec_seq: u64,
}

impl PairingCipher {
    fn new(key_material: &[u8; 64]) -> Result<Self> {
        let mut aes_key = [0u8; 16];
        Hkdf::<Sha256>::new(None, key_material)
            .expand(HKDF_INFO, &mut aes_key)
            .map_err(|_| anyhow!("HKDF expansion failed"))?;
        Ok(Self {
            aead: Aes128Gcm::new_from_slice(&aes_key).map_err(|_| anyhow!("AES-128-GCM init"))?,
            enc_seq: 0,
            dec_seq: 0,
        })
    }

    fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let mut nonce = [0u8; 12];
        nonce[0..8].copy_from_slice(&self.enc_seq.to_le_bytes());
        let out = self
            .aead
            .encrypt(Nonce::from_slice(&nonce), plaintext)
            .map_err(|_| anyhow!("pairing encryption failed"))?;
        self.enc_seq += 1;
        Ok(out)
    }

    fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let mut nonce = [0u8; 12];
        nonce[0..8].copy_from_slice(&self.dec_seq.to_le_bytes());
        let out = self
            .aead
            .decrypt(Nonce::from_slice(&nonce), ciphertext)
            .map_err(|_| anyhow!("invalid wireless debugging pairing code"))?;
        self.dec_seq += 1;
        Ok(out)
    }
}

fn write_packet(stream: &mut impl Write, packet_type: u8, payload: &[u8]) -> Result<()> {
    let mut header = [0u8; 6];
    header[0] = PACKET_VERSION;
    header[1] = packet_type;
    header[2..6].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    stream.write_all(&header)?;
    stream.write_all(payload)?;
    stream.flush()?;
    Ok(())
}

fn read_packet(stream: &mut impl Read, expected_type: u8) -> Result<Vec<u8>> {
    let mut header = [0u8; 6];
    stream
        .read_exact(&mut header)
        .context("reading pairing packet header")?;
    ensure!(
        header[0] == PACKET_VERSION,
        "unsupported pairing packet header {}",
        header[0]
    );
    ensure!(
        header[1] == expected_type,
        "unexpected pairing packet type {} (expected {})",
        header[1],
        expected_type
    );
    let len = u32::from_be_bytes(header[2..6].try_into().unwrap()) as usize;
    ensure!(
        (1..=PEER_INFO_LEN * 2).contains(&len),
        "invalid pairing packet size {len}"
    );
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .context("reading pairing packet payload")?;
    Ok(payload)
}

fn exchange_over_tls<S: Read + Write>(
    tls: &mut S,
    exported: &[u8; EXPORT_LEN],
    role: Role,
    code: &str,
    our_info_type: u8,
    our_info_data: &[u8],
) -> Result<(u8, String)> {
    let mut secret = Vec::with_capacity(code.len() + EXPORT_LEN);
    secret.extend_from_slice(code.as_bytes());
    secret.extend_from_slice(exported);

    let spake = BoringSpake2::start(role, &secret)?;
    write_packet(tls, PACKET_SPAKE2, &spake.my_msg)?;
    let their_msg = read_packet(tls, PACKET_SPAKE2)?;
    let key_material = spake.finish(&their_msg)?;
    let mut cipher = PairingCipher::new(&key_material)?;

    let mut peer_info = vec![0u8; PEER_INFO_LEN];
    peer_info[0] = our_info_type;
    let copy_len = our_info_data.len().min(PEER_INFO_LEN - 2);
    peer_info[1..1 + copy_len].copy_from_slice(&our_info_data[..copy_len]);
    let encrypted = cipher.encrypt(&peer_info)?;
    write_packet(tls, PACKET_PEER_INFO, &encrypted)?;

    let their_encrypted = read_packet(tls, PACKET_PEER_INFO)?;
    let decrypted = cipher.decrypt(&their_encrypted)?;
    ensure!(
        decrypted.len() == PEER_INFO_LEN,
        "unexpected decrypted PeerInfo length {}",
        decrypted.len()
    );
    let info_type = decrypted[0];
    let end = decrypted[1..]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(PEER_INFO_LEN - 1);
    let text = String::from_utf8_lossy(&decrypted[1..1 + end])
        .trim()
        .to_owned();
    Ok((info_type, text))
}

#[derive(Debug)]
struct AcceptAnyServerCert;
impl ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        all_schemes()
    }
}

#[derive(Debug)]
struct AcceptAnyClientCert;
impl ClientCertVerifier for AcceptAnyClientCert {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        all_schemes()
    }
}

fn all_schemes() -> Vec<SignatureScheme> {
    vec![
        SignatureScheme::RSA_PKCS1_SHA256,
        SignatureScheme::RSA_PKCS1_SHA384,
        SignatureScheme::RSA_PKCS1_SHA512,
        SignatureScheme::RSA_PSS_SHA256,
        SignatureScheme::RSA_PSS_SHA384,
        SignatureScheme::RSA_PSS_SHA512,
        SignatureScheme::ECDSA_NISTP256_SHA256,
        SignatureScheme::ECDSA_NISTP384_SHA384,
        SignatureScheme::ECDSA_NISTP521_SHA512,
        SignatureScheme::ED25519,
    ]
}

/// Pair with an Android 11+ Wireless Debugging listener (`_adb-tls-pairing._tcp`) in pure Rust.
pub fn pair_wireless_blocking(addr: SocketAddr, code: &str, key_path: &Path) -> Result<String> {
    ensure_rustls_provider();
    let code = code.trim();
    ensure!(
        !code.is_empty() && code.len() <= 16 && code.bytes().all(|b| b.is_ascii_digit()),
        "invalid wireless debugging pairing code"
    );
    let material = load_or_create_key(key_path)?;
    let config = ClientConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("configuring TLS 1.3")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert))
        .with_client_auth_cert(
            vec![material.cert_der],
            PrivateKeyDer::Pkcs8(material.key_der),
        )
        .context("configuring pairing TLS client")?;
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
        .with_context(|| format!("connecting to wireless pairing port {addr}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(15)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(15)))?;
    let server_name = ServerName::IpAddress(addr.ip().into());
    let mut conn = ClientConnection::new(Arc::new(config), server_name)?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)
            .context("wireless pairing TLS handshake failed")?;
    }
    let mut exported = [0u8; EXPORT_LEN];
    conn.export_keying_material(&mut exported, EXPORT_LABEL, None)
        .map_err(|e| anyhow!("exporting TLS keying material: {e}"))?;
    let mut stream = StreamOwned::new(conn, tcp);
    let (_kind, guid) = exchange_over_tls(
        &mut stream,
        &exported,
        Role::Client,
        code,
        PEER_RSA_PUB_KEY,
        material.android_pubkey.as_bytes(),
    )?;
    if guid.is_empty() {
        Ok(format!("Successfully paired to {addr}"))
    } else {
        Ok(format!("Successfully paired to {addr} [guid={guid}]"))
    }
}

pub fn accept_wireless_pair_blocking(
    mut tcp: TcpStream,
    code: &str,
    guid: &str,
    key_path: &Path,
) -> Result<String> {
    ensure_rustls_provider();
    let material = load_or_create_key(key_path)?;
    let config = ServerConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("configuring TLS 1.3")?
        .with_client_cert_verifier(Arc::new(AcceptAnyClientCert))
        .with_single_cert(
            vec![material.cert_der],
            PrivateKeyDer::Pkcs8(material.key_der),
        )
        .context("configuring pairing TLS server")?;
    tcp.set_read_timeout(Some(Duration::from_secs(15)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(15)))?;
    let mut conn = ServerConnection::new(Arc::new(config))?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)?;
    }
    let mut exported = [0u8; EXPORT_LEN];
    conn.export_keying_material(&mut exported, EXPORT_LABEL, None)
        .map_err(|e| anyhow!("exporting server TLS keying material: {e}"))?;
    let mut stream = StreamOwned::new(conn, tcp);
    let (kind, pubkey) = exchange_over_tls(
        &mut stream,
        &exported,
        Role::Server,
        code,
        PEER_DEVICE_GUID,
        guid.as_bytes(),
    )?;
    ensure!(kind == PEER_RSA_PUB_KEY, "expected client RSA public key");
    Ok(pubkey)
}

/// Direct pure-Rust TCP/TLS ADB device connection pool (`ADBTcpDevice`).
pub struct DirectAdbPool {
    key_path: PathBuf,
    devices: DashMap<String, Arc<ADBTcpDevice>>,
    connect_lock: tokio::sync::Mutex<()>,
}

impl DirectAdbPool {
    pub fn new(key_path: PathBuf) -> Self {
        Self {
            key_path,
            devices: DashMap::new(),
            connect_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn key_path(&self) -> &Path {
        &self.key_path
    }

    pub fn has(&self, serial: &str) -> bool {
        self.devices.contains_key(serial)
    }

    pub fn serials(&self) -> Vec<String> {
        let mut out: Vec<_> = self.devices.iter().map(|e| e.key().clone()).collect();
        out.sort();
        out
    }

    pub async fn connect(&self, target: &str) -> Result<String> {
        ensure_rustls_provider();
        let addr = resolve_socket_addr(target)?;
        let serial = addr.to_string();
        let _guard = self.connect_lock.lock().await;
        let key_path = self.key_path.clone();
        let device = tokio::task::spawn_blocking(move || -> Result<ADBTcpDevice> {
            let _ = load_or_create_key(&key_path)?;
            ADBTcpDevice::new_with_custom_private_key(addr, &key_path)
                .with_context(|| format!("direct TCP/TLS ADB handshake failed for {addr}"))
        })
        .await??;
        self.devices.insert(serial.clone(), Arc::new(device));
        Ok(format!("connected to {serial}"))
    }

    fn device(&self, serial: &str) -> Result<Arc<ADBTcpDevice>> {
        self.devices
            .get(serial)
            .map(|r| r.value().clone())
            .with_context(|| format!("direct ADB device {serial} is not connected"))
    }

    async fn ensure_device(&self, serial: &str) -> Result<Arc<ADBTcpDevice>> {
        if let Ok(dev) = self.device(serial) {
            return Ok(dev);
        }
        if resolve_socket_addr(serial).is_ok() {
            let _ = self.connect(serial).await?;
            return self.device(serial);
        }
        bail!("unknown direct ADB device {serial}")
    }

    pub async fn shell(&self, serial: &str, command: &str) -> Result<String> {
        let bytes = self.shell_bytes(serial, command).await?;
        Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
    }

    pub async fn shell_bytes(&self, serial: &str, command: &str) -> Result<Vec<u8>> {
        let dev = self.ensure_device(serial).await?;
        let cmd = command.to_owned();
        let res = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            let mut out = Vec::new();
            let mut err = Vec::new();
            dev.shell_command(&cmd, Some(&mut out), Some(&mut err))
                .with_context(|| format!("direct ADB shell failed: {cmd}"))?;
            Ok(out)
        })
        .await?;
        if res.is_err() && resolve_socket_addr(serial).is_ok() {
            self.devices.remove(serial);
            let _ = self.connect(serial).await?;
            let dev = self.device(serial)?;
            let cmd = command.to_owned();
            return tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                let mut out = Vec::new();
                let mut err = Vec::new();
                dev.shell_command(&cmd, Some(&mut out), Some(&mut err))?;
                Ok(out)
            })
            .await?;
        }
        res
    }

    pub async fn push(&self, serial: &str, local: &Path, remote: &str) -> Result<()> {
        let dev = self.ensure_device(serial).await?;
        let local = local.to_path_buf();
        let remote = remote.to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut file =
                fs::File::open(&local).with_context(|| format!("opening {}", local.display()))?;
            dev.push(&mut file, &remote)
                .with_context(|| format!("pushing to {remote}"))?;
            Ok(())
        })
        .await?
    }

    pub async fn forward_ephemeral(&self, serial: &str, remote: &str) -> Result<u16> {
        let dev = self.ensure_device(serial).await?;
        let remote = remote.to_owned();
        tokio::task::spawn_blocking(move || -> Result<u16> {
            let bound = dev
                .forward(&remote, "tcp:0")
                .with_context(|| format!("forwarding {remote}"))?;
            let port_str = bound.strip_prefix("tcp:").unwrap_or(&bound);
            let port = port_str.trim().parse::<u16>()?;
            ensure!(port > 0, "invalid forwarded port");
            Ok(port)
        })
        .await?
    }

    pub async fn forward_remove(&self, serial: &str, port: u16) -> Result<()> {
        let Ok(dev) = self.device(serial) else {
            return Ok(());
        };
        tokio::task::spawn_blocking(move || -> Result<()> {
            let _ = dev.forward_remove(&format!("tcp:{port}"));
            Ok(())
        })
        .await?
    }

    /// Spawn a long-lived remote shell command and return its verified remote shell PID (`echo $$; exec env ...`).
    pub async fn spawn_daemon(&self, serial: &str, command: &str) -> Result<u32> {
        let dev = self.ensure_device(serial).await?;
        let full = format!("echo $$; exec env {command}");
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<u32>>();
        std::thread::Builder::new()
            .name(format!("md-adb-shell-{serial}"))
            .spawn(move || {
                struct PidTap {
                    line: Vec<u8>,
                    tx: Option<tokio::sync::oneshot::Sender<Result<u32>>>,
                }
                impl Write for PidTap {
                    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                        if let Some(sender) = self.tx.take() {
                            for &b in buf {
                                if b == b'\n' {
                                    let text = String::from_utf8_lossy(&self.line);
                                    let parsed = text
                                        .trim()
                                        .parse::<u32>()
                                        .context("parsing remote scrcpy PID");
                                    let _ = sender.send(parsed);
                                    return Ok(buf.len());
                                }
                                if self.line.len() < 64 {
                                    self.line.push(b);
                                }
                            }
                            self.tx = Some(sender);
                        }
                        Ok(buf.len())
                    }
                    fn flush(&mut self) -> std::io::Result<()> {
                        Ok(())
                    }
                }
                let mut tap = PidTap {
                    line: Vec::new(),
                    tx: Some(tx),
                };
                if let Err(err) = dev.shell_command(&full, Some(&mut tap), None)
                    && let Some(sender) = tap.tx.take()
                {
                    let _ = sender.send(Err(anyhow!("{err}")));
                }
            })
            .context("spawning direct ADB shell thread")?;
        let pid = tokio::time::timeout(Duration::from_secs(6), rx)
            .await
            .context("timed out waiting for remote server PID")??;
        let pid = pid?;
        ensure!(pid > 1, "invalid remote server PID {pid}");
        Ok(pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn spake2_and_tls13_wireless_pairing_roundtrip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let client_key = dir.path().join("client_adbkey");
        let server_key = dir.path().join("server_adbkey");
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;

        let server = std::thread::spawn(move || -> Result<String> {
            let (tcp, _) = listener.accept()?;
            accept_wireless_pair_blocking(tcp, "482915", "adb-phone-self", &server_key)
        });
        let status = pair_wireless_blocking(addr, "482915", &client_key)?;
        assert!(status.contains("Successfully paired"));
        assert!(status.contains("adb-phone-self"));
        let received_pub = server.join().unwrap()?;
        let expected_pub = load_or_create_key(&client_key)?.android_pubkey;
        assert_eq!(received_pub, expected_pub);

        // Wrong pairing code must be rejected cleanly.
        let listener2 = TcpListener::bind("127.0.0.1:0")?;
        let addr2 = listener2.local_addr()?;
        let server_key2 = dir.path().join("server_adbkey2");
        let server2 = std::thread::spawn(move || {
            let (tcp, _) = listener2.accept().unwrap();
            accept_wireless_pair_blocking(tcp, "111111", "adb-phone", &server_key2)
        });
        assert!(pair_wireless_blocking(addr2, "999999", &client_key).is_err());
        assert!(server2.join().unwrap().is_err());
        Ok(())
    }

    #[test]
    fn interoperates_with_official_google_adb_pair_binary() -> Result<()> {
        let adb_bin = Path::new("/opt/homebrew/bin/adb");
        if !adb_bin.exists() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let server_key = dir.path().join("adbd_server_key");
        let adb_home = dir.path().join("adb_home");
        fs::create_dir_all(&adb_home)?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;

        let server = std::thread::spawn(move || -> Result<String> {
            let (tcp, _) = listener.accept()?;
            accept_wireless_pair_blocking(tcp, "739204", "adb-interop-guid", &server_key)
        });
        let output = std::process::Command::new(adb_bin)
            .env("HOME", &adb_home)
            .env("ADB_VENDOR_KEYS", &adb_home)
            .args(["pair", &addr.to_string(), "739204"])
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("Successfully paired"),
            "official adb pair failed: stdout={stdout} stderr={stderr}"
        );
        let pubkey = server.join().unwrap()?;
        assert!(pubkey.contains(' ') && pubkey.len() > 512);
        Ok(())
    }
}
