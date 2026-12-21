use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use bytes::BufMut;
use multidrive_fleet::FleetOrchestrator;
use multidrive_scrcpy::ScrcpySession;
use multidrive_skydive::LaneConfig;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use webrtc::{
    api::{APIBuilder, media_engine::MediaEngine, setting_engine::SettingEngine},
    data_channel::RTCDataChannel,
    peer_connection::{RTCPeerConnection, sdp::session_description::RTCSessionDescription},
    rtp_transceiver::rtp_codec::RTPCodecType,
};

pub struct Remote {
    pub pc: Arc<RTCPeerConnection>,
    pub dc: Arc<RTCDataChannel>,
    pub messages: mpsc::Receiver<Value>,
    pub media: Arc<AtomicU8>,
}
impl Remote {
    pub async fn receive(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(12), self.messages.recv())
            .await
            .expect("no message")
            .expect("data channel closed")
    }
    pub async fn send(&self, batch: &Value) {
        self.dc.send_text(batch.to_string()).await.unwrap();
    }
    pub async fn wait_media(&self, mask: u8) {
        let start = std::time::Instant::now();
        while self.media.load(Ordering::Relaxed) & mask != mask {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "expected {mask}, observed {:?}",
                self.media
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

async fn negotiate(
    State(sender): State<mpsc::Sender<Remote>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    assert_eq!(headers["authorization"], "Bearer local");
    assert_eq!(headers["chatgpt-account-id"], "test");
    assert_eq!(headers["x-skydive-preview"], "1");
    assert_eq!(headers["user-agent"], "Skydive/1.0 (macOS) SkydiveEvents/1");
    assert_eq!(headers["oai-client-version"], "26.1212.21740");
    assert_eq!(
        body["session"],
        json!({"type":"skydive","model":"sd-fast","computer":{"platform":"macos","reasoning_effort":"low","drawing":{"supported":[]},"previews":[],"timing":{"client_action_freshness":1}}})
    );
    assert_eq!(body["transport"]["type"], "webrtc");
    let mut media = MediaEngine::default();
    media.register_default_codecs().unwrap();
    let mut settings = SettingEngine::default();
    settings.set_include_loopback_candidate(true);
    settings.set_ip_filter(Box::new(|ip| ip.is_ipv4() && ip.is_loopback()));
    let api = APIBuilder::new()
        .with_media_engine(media)
        .with_setting_engine(settings)
        .build();
    let pc = Arc::new(api.new_peer_connection(Default::default()).await.unwrap());
    let flags = Arc::new(AtomicU8::new(0));
    let observed = flags.clone();
    pc.on_track(Box::new(move |track, _, _| {
        let observed = observed.clone();
        Box::pin(async move {
            // Return promptly so the shared callback can accept the other track.
            tokio::spawn(async move {
                while let Ok((packet, _)) = track.read_rtp().await {
                    let p = &packet.payload[..];
                    let flag = match track.kind() {
                        RTPCodecType::Audio => {
                            assert_eq!(p, [0xf8, 0xff, 0xfe]);
                            1
                        }
                        RTPCodecType::Video => match p[0] & 31 {
                            24 if p.len() > 8 && p[3] & 31 == 7 => {
                                let offset = 5 + u16::from_be_bytes([p[1], p[2]]) as usize;
                                assert_eq!(p[offset] & 31, 8);
                                if p[3..].starts_with(&SMALL[4..18]) {
                                    2
                                } else if p[3..].starts_with(&LARGE[4..18]) {
                                    16
                                } else {
                                    panic!("unrecognized SPS")
                                }
                            }
                            5 if packet.header.marker => 4,
                            28 if p[1] & 31 == 5 && packet.header.marker => 32,
                            1 => 8,
                            _ => 0,
                        },
                        _ => 0,
                    };
                    observed.fetch_or(flag, Ordering::Relaxed);
                }
            });
        })
    }));
    let weak = Arc::downgrade(&pc);
    pc.on_data_channel(Box::new(move |dc| {
        let sender = sender.clone();
        let pc = weak.upgrade().unwrap();
        let media = flags.clone();
        Box::pin(async move {
            assert_eq!(dc.label(), "skydive_v1");
            assert!(dc.ordered());
            let (tx, messages) = mpsc::channel(32);
            dc.on_message(Box::new(move |m| {
                let tx = tx.clone();
                Box::pin(async move {
                    tx.send(serde_json::from_slice(&m.data).unwrap())
                        .await
                        .unwrap();
                })
            }));
            sender
                .send(Remote {
                    pc,
                    dc,
                    messages,
                    media,
                })
                .await
                .unwrap();
        })
    }));
    let offer =
        RTCSessionDescription::offer(body["transport"]["sdp"].as_str().unwrap().into()).unwrap();
    pc.set_remote_description(offer).await.unwrap();
    let answer = pc.create_answer(None).await.unwrap();
    let mut done = pc.gathering_complete_promise().await;
    pc.set_local_description(answer).await.unwrap();
    done.recv().await;
    let sdp = pc.local_description().await.unwrap().sdp;
    // Hold the answerer through ICE and SCTP setup.
    let keep = pc.clone();
    tokio::spawn(async move {
        while keep.connection_state()
            != webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState::Closed
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    (
        StatusCode::CREATED,
        Json(json!({"session":{"id":uuid::Uuid::new_v4().to_string()},"transport":{"sdp":sdp}})),
    )
}

// Original two-frame baseline black test patterns. NAL types SPS, PPS, IDR and P.
const SMALL: &[u8] = include_bytes!("640x480.h264");
const LARGE: &[u8] = include_bytes!("960x640.h264");
fn frames(large: bool, pts: u64) -> Vec<u8> {
    let video = if large { LARGE } else { SMALL };
    let offsets: Vec<_> = video
        .windows(4)
        .enumerate()
        .filter_map(|(i, b)| (b == [0, 0, 0, 1]).then_some(i))
        .collect();
    let mut buf = vec![];
    let (w, h) = if large { (960, 640) } else { (640, 480) };
    buf.put_u64(1 << 63 | w);
    buf.put_u32(h);
    for (flags, nal) in [
        (1 << 62, &video[..offsets[2]]),
        (1 << 61 | pts, &video[offsets[2]..offsets[3]]),
        (pts + 33_333, &video[offsets[3]..]),
    ] {
        buf.put_u64(flags);
        buf.put_u32(nal.len() as u32);
        buf.extend(nal);
    }
    buf
}
async fn mock(listener: TcpListener) -> Vec<Vec<u8>> {
    let mut video = listener.accept().await.unwrap().0;
    video.write_u8(0).await.unwrap();
    let mut control = listener.accept().await.unwrap().0;
    video.write_all(&[0; 64]).await.unwrap();
    video.write_all(b"h264").await.unwrap();
    let (tx, mut resize) = mpsc::channel(2);
    let stream = tokio::spawn(async move {
        let mut large = false;
        for frame in 0.. {
            if resize.try_recv().is_ok() {
                large = true
            }
            let data = frames(large, frame * 100_000);
            let last = data.len() - 24;
            if video.write_all(&data[..last]).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(33)).await;
            if video.write_all(&data[last..]).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(66)).await;
        }
    });
    let mut packets = vec![];
    while let Ok(tag) = control.read_u8().await {
        let mut packet = vec![tag];
        match tag {
            2 => read(&mut control, &mut packet, 31).await,
            9 => {
                read(&mut control, &mut packet, 13).await;
                let n = u32::from_be_bytes(packet[10..14].try_into().unwrap());
                read(&mut control, &mut packet, n as usize).await;
                control.write_u8(1).await.unwrap();
                control.write_all(&packet[1..9]).await.unwrap();
            }
            16 => {
                let n = control.read_u8().await.unwrap();
                packet.push(n);
                read(&mut control, &mut packet, n.into()).await;
            }
            17 => {}
            21 => {
                read(&mut control, &mut packet, 4).await;
                tx.send(()).await.unwrap();
            }
            _ => panic!("unexpected control packet {tag}"),
        }
        packets.push(packet);
    }
    stream.abort();
    packets
}
async fn read(socket: &mut TcpStream, packet: &mut Vec<u8>, n: usize) {
    let start = packet.len();
    packet.resize(start + n, 0);
    socket.read_exact(&mut packet[start..]).await.unwrap();
}

pub struct Harness {
    pub fleet: Arc<FleetOrchestrator>,
    pub remotes: mpsc::Receiver<Remote>,
    pub packets: Vec<tokio::task::JoinHandle<Vec<Vec<u8>>>>,
    pub server: tokio::task::JoinHandle<()>,
}
pub async fn setup(count: usize) -> Harness {
    setup_with_adb(count, multidrive_scrcpy::AdbClient::default()).await
}

pub async fn setup_with_adb(count: usize, adb: multidrive_scrcpy::AdbClient) -> Harness {
    let addr = "127.0.0.1:0";
    let listener = TcpListener::bind(addr).await.unwrap();
    let endpoint = format!("http://{}/realtime/sd", listener.local_addr().unwrap());
    let (tx, remotes) = mpsc::channel(count);
    let app = axum::Router::new()
        .route("/realtime/sd", post(negotiate))
        .with_state(tx);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut ports = vec![];
    let mut packets = vec![];
    for _ in 0..count {
        let listener = TcpListener::bind(addr).await.unwrap();
        ports.push(listener.local_addr().unwrap().port());
        packets.push(tokio::spawn(mock(listener)));
    }
    let config = LaneConfig {
        endpoint,
        model: Some("sd-fast".into()),
        access_token: "local".into(),
        account_id: "test".into(),
        wire_size: Some((320, 160)),
        ..Default::default()
    };
    let fleet = FleetOrchestrator::with_adb_and_connector(adb, config, move |id, options| {
        let phone = id.serial()[1..].parse::<usize>().unwrap();
        let slot = id.slot()[2..].parse::<usize>().unwrap();
        let port = ports[phone * 8 + slot];
        async move { ScrcpySession::connect(port, options.audio).await }
    });
    Harness {
        fleet,
        remotes,
        packets,
        server,
    }
}
