use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    env,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};
use uuid::Uuid;

const CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CALLBACK: &str = "http://localhost:1455/auth/callback";
const TOKEN: &str = "https://auth.openai.com/oauth/token";
const AUTH: &str = "https://api.openai.com/auth";
const AGY_TOKEN: &str = "https://oauth2.googleapis.com/token";
pub const AGY_DEFAULT_PROJECT: &str = "rising-fact-p41fc";

/// Cheap handle to the process-wide HTTP/2 connection pool. Reqwest's
/// system proxy support honors HTTPS_PROXY, HTTP_PROXY and NO_PROXY.
pub fn http_client() -> Client {
    static HTTP: LazyLock<Client> = LazyLock::new(|| {
        Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(90))
            // GitHub release assets redirect to a CDN. OAuth POST bodies must
            // never follow redirects, including redirects preserving the method.
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().iter().any(|u| {
                    matches!(
                        u.host_str(),
                        Some("auth.openai.com" | "oauth2.googleapis.com")
                    )
                }) || attempt.previous().len() >= 10
                {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .expect("initialize Rustls client")
    });
    HTTP.clone()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub access_token: String,
    pub account_id: String,
    pub refresh_token: Option<String>,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub exp: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Decode metadata for routing and expiry. Only the remote server can
/// authenticate a token. Never use these unverified fields for authorization.
fn claims(token: &str) -> Value {
    token
        .split('.')
        .nth(1)
        .and_then(|s| URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn string(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(String::from)
}

impl Credentials {
    fn from_tokens(tokens: &Value, old: Option<&Self>) -> Result<Self> {
        let access_token = string(&tokens["access_token"]).context("missing OAuth access token")?;
        let access = claims(&access_token);
        let id = claims(tokens["id_token"].as_str().unwrap_or_default());
        let auth_field =
            |name: &str| string(&access[AUTH][name]).or_else(|| string(&id[AUTH][name]));
        let account_id = auth_field("chatgpt_account_id")
            .or_else(|| string(&tokens["account_id"]))
            .or_else(|| old.map(|t| t.account_id.clone()))
            .context("missing ChatGPT account ID")?;
        ensure!(
            old.is_none_or(|t| t.account_id == account_id),
            "account changed during refresh"
        );
        let email = string(&id["email"])
            .or_else(|| string(&access["email"]))
            .or_else(|| string(&access["https://api.openai.com/profile"]["email"]))
            .or_else(|| old.and_then(|t| t.email.clone()));
        let plan = auth_field("chatgpt_plan_type").or_else(|| old.and_then(|t| t.plan.clone()));
        let exp = access["exp"]
            .as_u64()
            .or_else(|| {
                tokens["expires_in"]
                    .as_u64()
                    .map(|s| now().saturating_add(s))
            })
            .or_else(|| id["exp"].as_u64());
        let refresh_token =
            string(&tokens["refresh_token"]).or_else(|| old.and_then(|t| t.refresh_token.clone()));
        Ok(Self {
            access_token,
            account_id,
            refresh_token,
            email,
            plan,
            exp,
            provider: old.and_then(|t| t.provider.clone()),
            model: old.and_then(|t| t.model.clone()),
            client_id: old.and_then(|t| t.client_id.clone()),
            client_secret: old.and_then(|t| t.client_secret.clone()),
        })
    }

    fn from_agy_refresh(tokens: &Value, old: &Self) -> Result<Self> {
        let access_token =
            string(&tokens["access_token"]).context("missing refreshed Antigravity token")?;
        let exp = tokens["expires_in"]
            .as_u64()
            .map(|s| now().saturating_add(s))
            .or_else(|| string(&tokens["expiry"]).and_then(|s| s.parse::<u64>().ok()))
            .or(old.exp);
        let refresh_token = string(&tokens["refresh_token"]).or_else(|| old.refresh_token.clone());
        let account_id = if old.account_id.trim().is_empty() {
            AGY_DEFAULT_PROJECT.to_owned()
        } else {
            old.account_id.clone()
        };
        Ok(Self {
            access_token,
            account_id,
            refresh_token,
            email: old.email.clone(),
            plan: old.plan.clone().or_else(|| Some("Antigravity".to_owned())),
            exp,
            provider: Some("agy".to_owned()),
            model: old.model.clone(),
            client_id: old.client_id.clone(),
            client_secret: old.client_secret.clone(),
        })
    }

    pub fn is_agy(&self) -> bool {
        self.provider.as_deref() == Some("agy")
    }

    pub fn needs_refresh(&self) -> bool {
        self.exp.is_some_and(|n| n <= now() + 60)
    }
}

#[derive(Debug, Clone)]
pub struct AuthStore {
    path: PathBuf,
}
impl AuthStore {
    pub fn new(path: Option<PathBuf>) -> Result<Self> {
        let path = path
            .or_else(|| env::var_os("MULTIDRIVE_AUTH_FILE").map(PathBuf::from))
            .or_else(|| std::env::home_dir().map(|p| p.join(".multidrive/auth.json")))
            .context("set MULTIDRIVE_AUTH_FILE")?;
        ensure!(path.file_name().is_some(), "expected auth file");
        Ok(Self { path })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    // A separate lock file remains stable when an atomic rename replaces the
    // token file. Refresh is serialized across concurrent processes as well.
    async fn lock(&self) -> Result<(tokio::sync::MutexGuard<'static, ()>, std::fs::File)> {
        // Don't consume a blocking worker per lane while waiting on a file lock.
        static WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let writer = WRITER.lock().await;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || -> Result<_> {
            std::fs::create_dir_all(path.parent().context("missing parent")?)?;
            let mut lock = path.into_os_string();
            lock.push(".lock");
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(lock)?;
            file.lock()?;
            Ok((writer, file))
        })
        .await?
    }

    async fn save(&self, credentials: &Credentials) -> Result<()> {
        let data = serde_json::to_vec(credentials)?;
        let temp = self
            .path
            .with_file_name(format!(".auth-{}.tmp", Uuid::new_v4()));
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.create_new(true).write(true).open(&temp).await?;
        let result = async {
            file.write_all(&data).await?;
            file.sync_all().await?;
            drop(file);
            fs::rename(&temp, &self.path).await
        }
        .await;
        if result.is_err() {
            let _ = fs::remove_file(temp).await;
        }
        Ok(result?)
    }

    pub async fn load(&self) -> Result<Credentials> {
        let bytes = fs::read(&self.path)
            .await
            .context("cannot read credentials, run multidrive auth login")?;
        let mut credentials: Credentials =
            serde_json::from_slice(&bytes).context("invalid auth file")?;
        if credentials.is_agy() && credentials.account_id.trim().is_empty() {
            credentials.account_id = AGY_DEFAULT_PROJECT.to_owned();
        }
        ensure!(
            !credentials.account_id.is_empty() && !credentials.access_token.is_empty(),
            "incomplete auth file"
        );
        Ok(credentials)
    }

    pub async fn logout(&self) -> Result<()> {
        let _guard = self.lock().await?;
        match fs::remove_file(&self.path).await {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            other => Ok(other?),
        }
    }

    pub async fn import_codex(&self, path: Option<PathBuf>) -> Result<Credentials> {
        let source = path
            .or_else(|| env::var_os("CODEX_HOME").map(|p| PathBuf::from(p).join("auth.json")))
            .or_else(|| std::env::home_dir().map(|p| p.join(".codex/auth.json")))
            .context("specify Codex auth path")?;
        let data: Value =
            serde_json::from_slice(&fs::read(&source).await.context("reading Codex auth file")?)?;
        if let Ok(target) = fs::canonicalize(&self.path).await {
            ensure!(
                target != fs::canonicalize(&source).await?,
                "use a separate multiDrive auth file"
            );
        }
        let credentials = Credentials::from_tokens(data.get("tokens").unwrap_or(&data), None)?;
        let _guard = self.lock().await?;
        self.save(&credentials).await?;
        Ok(credentials)
    }

    pub async fn credentials(&self) -> Result<Credentials> {
        let current = self.load().await?;
        if !current.needs_refresh() {
            return Ok(current);
        }
        if current.is_agy() {
            let token_url =
                env::var("MULTIDRIVE_AGY_TOKEN_URL").unwrap_or_else(|_| AGY_TOKEN.to_owned());
            return self.refresh_at(&token_url, http_client()).await;
        }
        self.refresh_at(TOKEN, http_client()).await
    }

    async fn refresh_at(&self, url: &str, client: Client) -> Result<Credentials> {
        let _guard = self.lock().await?;
        let old = self.load().await?;
        if !old.needs_refresh() {
            return Ok(old);
        }
        let token = old
            .refresh_token
            .as_deref()
            .context("expired token, run multidrive auth login")?;
        let credentials = if old.is_agy() {
            let client_id = old
                .client_id
                .clone()
                .or_else(|| env::var("MULTIDRIVE_AGY_CLIENT_ID").ok())
                .or_else(|| option_env!("ULEMI_AGY_CLIENT_ID").map(str::to_owned))
                .filter(|s| !s.trim().is_empty())
                .context("missing Antigravity OAuth client_id for token refresh")?;
            let client_secret = old
                .client_secret
                .clone()
                .or_else(|| env::var("MULTIDRIVE_AGY_CLIENT_SECRET").ok())
                .or_else(|| option_env!("ULEMI_AGY_CLIENT_SECRET").map(str::to_owned))
                .filter(|s| !s.trim().is_empty());
            let mut params = vec![
                ("grant_type", "refresh_token"),
                ("client_id", client_id.as_str()),
                ("refresh_token", token),
            ];
            if let Some(secret) = client_secret.as_deref() {
                params.push(("client_secret", secret));
            }
            let response = client
                .post(url)
                .form(&params)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            Credentials::from_agy_refresh(&response, &old)?
        } else {
            let response = client
                .post(url)
                .form(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", CLIENT),
                    ("refresh_token", token),
                ])
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            Credentials::from_tokens(&response, Some(&old))?
        };
        self.save(&credentials).await?;
        Ok(credentials)
    }

    pub async fn login(&self, manual: bool) -> Result<Credentials> {
        let flow = Authorization::new();
        let url = flow.url()?;
        let code = if manual {
            eprintln!("Open {url}\nPaste the complete callback URL and press Enter");
            let mut line = String::new();
            BufReader::new(tokio::io::stdin())
                .read_line(&mut line)
                .await?;
            flow.code(line.trim())?
        } else {
            let listener = TcpListener::bind("127.0.0.1:1455")
                .await
                .context("cannot bind callback listener, try --manual")?;
            eprintln!("Open {url}");
            let command = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            let _ = tokio::process::Command::new(command)
                .arg(url.as_str())
                .status()
                .await;
            timeout(Duration::from_secs(300), flow.listen(listener))
                .await
                .context("login timed out")??
        };
        let response = http_client()
            .post(TOKEN)
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", CLIENT),
                ("code", &code),
                ("redirect_uri", CALLBACK),
                ("code_verifier", &flow.verifier),
            ])
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        let credentials = Credentials::from_tokens(&response, None)?;
        let _guard = self.lock().await?;
        self.save(&credentials).await?;
        Ok(credentials)
    }
}

struct Authorization {
    state: String,
    verifier: String,
}
impl Authorization {
    fn new() -> Self {
        let random = || URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        Self {
            state: random(),
            verifier: random(),
        }
    }
    fn url(&self) -> Result<Url> {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(self.verifier.as_bytes()));
        let mut url = Url::parse("https://auth.openai.com/oauth/authorize")?;
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", CLIENT),
            ("redirect_uri", CALLBACK),
            ("scope", "openid profile email offline_access"),
            ("state", &self.state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
        ]);
        Ok(url)
    }
    fn code(&self, input: &str) -> Result<String> {
        let url = Url::parse(input)?;
        let target = Url::parse(CALLBACK)?;
        ensure!(
            url.origin() == target.origin() && url.path() == target.path(),
            "unexpected callback address"
        );
        let field = |key: &str| {
            url.query_pairs()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
        };
        ensure!(
            field("state").as_deref() == Some(&self.state),
            "login state mismatch"
        );
        field("code")
            .filter(|c| !c.is_empty())
            .context("authorization denied or missing code")
    }
    async fn listen(&self, listener: TcpListener) -> Result<String> {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut line = String::new();
            let mut input = BufReader::new((&mut socket).take(8192));
            let Ok(Ok(_)) = timeout(Duration::from_secs(3), input.read_line(&mut line)).await
            else {
                continue;
            };
            let Some(path) = line
                .strip_prefix("GET ")
                .and_then(|s| s.split_once(' '))
                .map(|(p, _)| p)
            else {
                continue;
            };
            let code = self.code(&format!("http://localhost:1455{path}"));
            let message = if code.is_ok() {
                "200 OK\r\nConnection: close\r\n\r\nReturn to multiDrive to check login."
            } else {
                "400 Bad Request\r\nConnection: close\r\n\r\nInvalid callback."
            };
            let _ = socket
                .write_all(format!("HTTP/1.1 {message}").as_bytes())
                .await;
            if code.is_ok() {
                return code;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pkce_and_callback_binding() {
        let flow = Authorization::new();
        let url = flow.url().unwrap();
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(
            pairs["code_challenge"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(flow.verifier.as_bytes()))
        );
        assert_eq!(pairs["redirect_uri"], CALLBACK);
        assert!(
            flow.code("http://localhost:1455/auth/callback?state=other&code=x")
                .is_err()
        );
        assert!(
            flow.code(&format!(
                "http://other.invalid/auth/callback?state={}&code=x",
                flow.state
            ))
            .is_err()
        );
        assert_eq!(
            flow.code(&format!("{CALLBACK}?state={}&code=a%2Bb", flow.state))
                .unwrap(),
            "a+b"
        );
    }

    #[tokio::test]
    async fn codex_import_and_concurrent_refresh() -> Result<()> {
        let dir = env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&dir).await?;
        let source = dir.join("source");
        let dest = dir.join("auth");
        let store = AuthStore::new(Some(dest.clone()))?;
        let jwt = |data: Value| {
            format!(
                "header.{}.signature",
                URL_SAFE_NO_PAD.encode(data.to_string())
            )
        };
        let fixture=json!({"tokens":{
            "access_token":jwt(json!({"exp":1, (AUTH):{"chatgpt_account_id":"account"}})),
            "id_token":jwt(json!({"email":"test@example.invalid",(AUTH):{"chatgpt_plan_type":"team"}})),
            "refresh_token":"expired"
        }}).to_string();
        fs::write(&source, &fixture).await?;
        let credentials = store.import_codex(Some(source.clone())).await?;
        assert_eq!(credentials.email.as_deref(), Some("test@example.invalid"));
        assert_eq!(credentials.plan.as_deref(), Some("team"));
        assert_eq!(credentials.account_id, "account");
        assert!(credentials.needs_refresh());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&dest).await?.permissions().mode() & 0o777,
                0o600
            );
        }

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut request = BufReader::new(socket);
            let mut length = 0;
            loop {
                let mut header = String::new();
                assert!(request.read_line(&mut header).await.unwrap() > 0);
                if header == "\r\n" {
                    break;
                }
                if let Some(n) = header.to_ascii_lowercase().strip_prefix("content-length: ") {
                    length = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            request.read_exact(&mut body).await.unwrap();
            let form = String::from_utf8(body).unwrap();
            assert!(form.contains("refresh_token=expired"));
            assert!(form.contains(CLIENT));
            let reply = json!({"access_token":"fresh","expires_in":3600,"refresh_token":"rotated"})
                .to_string();
            request
                .get_mut()
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let client = Client::builder().no_proxy().build()?;
        let mut readers = tokio::task::JoinSet::new();
        for _ in 0..64 {
            let (store, url, client) = (store.clone(), url.clone(), client.clone());
            readers.spawn(async move { store.refresh_at(&url, client).await });
        }
        while let Some(c) = readers.join_next().await {
            let c = c??;
            assert_eq!(c.access_token, "fresh");
            assert_eq!(c.refresh_token.as_deref(), Some("rotated"));
            assert_eq!(c.account_id, "account");
        }
        server.await?;
        assert_eq!(store.credentials().await?.plan.as_deref(), Some("team"));
        store.logout().await?;
        store.logout().await?;
        assert!(!dest.exists());
        assert_eq!(fs::read_to_string(source).await?, fixture);
        fs::remove_dir_all(dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn agy_refresh_preserves_project_and_model() -> Result<()> {
        let dir = env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&dir).await?;
        let dest = dir.join("agy-auth.json");
        fs::write(
            &dest,
            json!({
                "provider": "agy",
                "access_token": "stale-agy-token",
                "account_id": "proj-agy-123",
                "refresh_token": "agy-refresh-1",
                "email": "user@example.invalid",
                "plan": "Antigravity",
                "model": "gemini-3-flash",
                "client_id": "test-agy-client",
                "client_secret": "test-agy-secret",
                "exp": 1
            })
            .to_string(),
        )
        .await?;
        let store = AuthStore::new(Some(dest.clone()))?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut request = BufReader::new(socket);
            let mut length = 0;
            loop {
                let mut header = String::new();
                assert!(request.read_line(&mut header).await.unwrap() > 0);
                if header == "\r\n" {
                    break;
                }
                if let Some(n) = header.to_ascii_lowercase().strip_prefix("content-length: ") {
                    length = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            request.read_exact(&mut body).await.unwrap();
            let form = String::from_utf8(body).unwrap();
            assert!(form.contains("refresh_token=agy-refresh-1"));
            assert!(form.contains("client_secret="));
            let reply = json!({"access_token":"fresh-agy","expires_in":3600}).to_string();
            request
                .get_mut()
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let client = Client::builder().no_proxy().build()?;
        let refreshed = store.refresh_at(&url, client).await?;
        server.await?;
        assert!(refreshed.is_agy());
        assert_eq!(refreshed.access_token, "fresh-agy");
        assert_eq!(refreshed.account_id, "proj-agy-123");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("agy-refresh-1"));
        assert_eq!(refreshed.model.as_deref(), Some("gemini-3-flash"));
        assert!(!refreshed.needs_refresh());
        fs::remove_dir_all(dir).await?;
        Ok(())
    }
}
