use crate::{ScrcpyLaneGuard, ScrcpySession};
use anyhow::{Context, Result, ensure};
use dashmap::DashMap;
use multidrive_core::{LaneId, VirtualDisplaySpec, aligned_edge, http_client};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap, ffi::OsString, path::PathBuf, process::Stdio, sync::Arc, time::Duration,
};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{Mutex, OnceCell},
    time::{sleep, timeout},
};

const SERVER_URL: &str =
    "https://github.com/Genymobile/scrcpy/releases/download/v5.1/scrcpy-server-v5.1";
const DIGEST: &str = "7adb82c9634e015df3b34d7eef44a2a0fde4cd2a5d302a886e438e47f15c1739";
const JAR: &str = "/data/local/tmp/scrcpy-server";

fn verify(bytes: &[u8]) -> Result<()> {
    ensure!(
        format!("{:x}", Sha256::digest(bytes)) == DIGEST,
        "scrcpy server checksum mismatch"
    );
    Ok(())
}
async fn fetch() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("MULTIDRIVE_SCRCPY_SERVER") {
        verify(&fs::read(&path).await?)?;
        return Ok(path.into());
    }
    let dir =
        PathBuf::from(std::env::var_os("HOME").context("missing HOME")?).join(".multidrive/bin");
    let file = dir.join("scrcpy-server-v5.1");
    if let Ok(bytes) = fs::read(&file).await
        && verify(&bytes).is_ok()
    {
        return Ok(file);
    }
    let mut response = http_client()
        .get(SERVER_URL)
        .timeout(Duration::from_secs(90))
        .send()
        .await?
        .error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 8 * 1024 * 1024,
            "oversized server download"
        );
        bytes.extend_from_slice(&chunk);
    }
    verify(&bytes)?;
    fs::create_dir_all(&dir).await?;
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(&file)?;
        Ok(file)
    })
    .await?
}

#[derive(Clone, Debug)]
pub struct ScrcpyOptions {
    pub display: Option<VirtualDisplaySpec>,
    pub audio: bool,
    pub mic: bool,
    pub max_size: u16,
    pub bit_rate: u32,
    pub fps: u16,
}
impl Default for ScrcpyOptions {
    fn default() -> Self {
        Self {
            display: Some(VirtualDisplaySpec::default()),
            audio: false,
            mic: false,
            max_size: 1600,
            bit_rate: 4_000_000,
            fps: 30,
        }
    }
}
impl ScrcpyOptions {
    pub fn command(&self, lane: &LaneId, scid: u32) -> Result<String> {
        ensure!(scid <= 0x7fff_ffff, "scid out of range");
        let size = aligned_edge(self.max_size);
        let mut cmd = format!(
            "CLASSPATH={JAR} app_process / com.genymobile.scrcpy.Server 5.1 \
             tunnel_forward=true audio={} control=true video_codec=h264 max_size={size} \
             video_bit_rate={} max_fps={} send_device_meta=true send_frame_meta=true \
             send_dummy_byte=true clipboard_autosync=false cleanup=false log_level=warn scid={scid:08x}",
            self.audio, self.bit_rate, self.fps
        );
        if self.audio {
            cmd.push_str(" audio_codec=opus audio_source=");
            cmd.push_str(if self.mic { "mic" } else { "output" });
        }
        if let Some(id) = lane.display_id() {
            ensure!(
                self.display.is_none(),
                "cannot create a virtual display on a physical lane"
            );
            cmd.push_str(&format!(" display_id={id}"));
        } else {
            let spec = self
                .display
                .as_ref()
                .context("missing virtual display specification")?;
            spec.validate()?;
            // Dynamic resize requires a flex display even at the default size.
            cmd.push_str(&format!(
                " new_display={spec} vd_name=md_{} vd_destroy_content={} \
                 vd_system_decorations={} display_ime_policy={} flex_display=true",
                lane.slot(),
                spec.destroy_content,
                spec.system_decorations,
                spec.ime_policy
            ));
        }
        Ok(cmd)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
}
fn parse_displays(raw: &str) -> Vec<DisplayInfo> {
    let mut displays = BTreeMap::new();
    for line in raw.lines() {
        if let Some((_, info)) = line.split_once("DisplayInfo{")
            && let Some((_, tail)) = info.split_once("displayId ")
            && let Some(id) = tail
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|v| v.parse::<u32>().ok())
            && let Some(name) = info.split('"').nth(1)
        {
            displays.insert(id, name.to_owned());
        }
    }
    displays
        .into_iter()
        .map(|(id, name)| DisplayInfo { id, name })
        .collect()
}

pub fn parse_app_inventory(raw: &str) -> Vec<(String, Option<String>)> {
    let mut apps = BTreeMap::<String, Option<String>>::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('[') || trimmed.starts_with("List of") {
            continue;
        }
        if let Some(pkg) = trimmed.strip_prefix("package:") {
            let pkg = pkg.rsplit_once('=').map_or(pkg, |(_, rhs)| rhs).trim();
            if multidrive_core::AppCatalog::validate_package(pkg).is_ok() {
                apps.entry(pkg.to_owned()).or_insert(None);
            }
            continue;
        }
        if let Some((pkg, _activity)) = trimmed.split_once('/')
            && !pkg.contains(char::is_whitespace)
            && multidrive_core::AppCatalog::validate_package(pkg).is_ok()
        {
            apps.entry(pkg.to_owned()).or_insert(None);
            continue;
        }
        let bullet = trimmed
            .strip_prefix("* ")
            .or_else(|| trimmed.strip_prefix("- "));
        if let Some(body) = bullet
            && let Some((head, pkg)) = body.rsplit_once(char::is_whitespace)
        {
            let pkg = pkg.trim();
            let label = head.trim();
            if multidrive_core::AppCatalog::validate_package(pkg).is_ok() {
                let entry = apps.entry(pkg.to_owned()).or_insert(None);
                if !label.is_empty() {
                    *entry = Some(label.to_owned());
                }
            }
        }
    }
    apps.into_iter().collect()
}
fn xml_position(xml: &str, id: u32, text: &str) -> Result<(u32, u32)> {
    ensure!(!text.is_empty(), "missing search string");
    let doc = roxmltree::Document::parse(xml)?;
    let display = doc
        .descendants()
        .find(|n| {
            n.has_tag_name("display") && n.attribute("id").and_then(|v| v.parse().ok()) == Some(id)
        })
        .context("target display absent in UI dump")?;
    for node in display.descendants().filter(|n| n.has_tag_name("node")) {
        if node.attribute("text") != Some(text) && node.attribute("content-desc") != Some(text) {
            continue;
        }
        let Some(bounds) = node.attribute("bounds") else {
            continue;
        };
        let parts: Vec<_> = bounds
            .split(['[', ']', ','])
            .filter(|s| !s.is_empty())
            .map(str::parse::<u32>)
            .collect::<Result<_, _>>()?;
        if let [x, y, u, v] = parts[..]
            && x < u
            && y < v
        {
            return Ok((x + (u - x) / 2, y + (v - y) / 2));
        }
    }
    anyhow::bail!("no visible match in display {id}")
}
#[derive(Default)]
struct Device {
    pushed: OnceCell<()>,
    clipboard: Arc<Mutex<()>>,
    ui: Mutex<()>,
}
#[derive(Clone)]
pub struct AdbClient {
    binary: OsString,
    hosts: Arc<DashMap<String, Arc<Device>>>,
    cache: Arc<OnceCell<PathBuf>>,
    pub(crate) guards: tokio::sync::watch::Sender<()>,
}
impl Default for AdbClient {
    fn default() -> Self {
        Self::new(std::env::var_os("ADB").unwrap_or_else(|| "adb".into()))
    }
}
impl AdbClient {
    pub fn new(binary: impl Into<OsString>) -> Self {
        Self {
            binary: binary.into(),
            hosts: Default::default(),
            cache: Default::default(),
            guards: tokio::sync::watch::channel(()).0,
        }
    }
    /// Await guard cleanup, including tasks detached by cancellation during boot.
    pub async fn wait_for_cleanup(&self) {
        self.guards.closed().await;
    }
    fn host(&self, serial: &str) -> Arc<Device> {
        self.hosts.entry(serial.to_string()).or_default().clone()
    }
    fn command(&self, serial: Option<&str>) -> Command {
        let mut c = Command::new(&self.binary);
        c.kill_on_drop(true).stdin(Stdio::null());
        if let Some(s) = serial {
            c.args(["-s", s]);
        }
        c
    }
    pub(crate) async fn run(&self, serial: Option<&str>, args: &[&str]) -> Result<String> {
        let output = timeout(
            Duration::from_secs(30),
            self.command(serial).args(args).output(),
        )
        .await
        .context("ADB command timed out")?
        .context("execute adb")?;
        ensure!(
            output.status.success(),
            "ADB failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
    pub async fn devices(&self) -> Result<Vec<String>> {
        Ok(self
            .run(None, &["devices"])
            .await?
            .lines()
            .filter_map(|s| {
                let mut fields = s.split_whitespace();
                let id = fields.next()?;
                (fields.next()? == "device").then(|| id.to_string())
            })
            .collect())
    }
    pub async fn displays(&self, serial: &str) -> Result<Vec<DisplayInfo>> {
        Ok(parse_displays(
            &self
                .run(Some(serial), &["shell", "dumpsys", "display"])
                .await?,
        ))
    }
    pub async fn size(&self, serial: &str) -> Result<(u32, u32)> {
        let raw = self.run(Some(serial), &["shell", "wm", "size"]).await?;
        let (w, h) = raw
            .split_whitespace()
            .rev()
            .find_map(|s| s.split_once('x'))
            .context("invalid wm size")?;
        Ok((w.parse()?, h.parse()?))
    }
    pub async fn density(&self, serial: &str) -> Result<u32> {
        Ok(self
            .run(Some(serial), &["shell", "wm", "density"])
            .await?
            .split_whitespace()
            .next_back()
            .context("missing density")?
            .parse()?)
    }
    pub async fn brand(&self, serial: &str) -> Result<String> {
        self.run(Some(serial), &["shell", "getprop", "ro.product.brand"])
            .await
    }
    pub async fn installed_apps(&self, serial: &str) -> Result<Vec<(String, Option<String>)>> {
        if self.host(serial).pushed.initialized()
            && let Ok(raw) = self
                .run(
                    Some(serial),
                    &[
                        "shell",
                        &format!(
                            "CLASSPATH={JAR} app_process / com.genymobile.scrcpy.Server 5.1 list_apps=true 2>/dev/null"
                        ),
                    ],
                )
                .await
        {
            let parsed = parse_app_inventory(&raw);
            if !parsed.is_empty() {
                return Ok(parsed);
            }
        }
        let raw = self
            .run(
                Some(serial),
                &[
                    "shell",
                    "cmd package query-activities --brief -a android.intent.action.MAIN -c android.intent.category.LAUNCHER 2>/dev/null; pm list packages -3 2>/dev/null",
                ],
            )
            .await?;
        Ok(parse_app_inventory(&raw))
    }
    pub async fn connect(&self, target: &str) -> Result<String> {
        let addr = match target {
            "mumu" => "127.0.0.1:16384",
            "ldplayer" | "bluestacks" => "127.0.0.1:5555",
            "nox" => "127.0.0.1:62001",
            other => other,
        };
        let response = self.run(None, &["connect", addr]).await?;
        ensure!(response.contains("connected to "), "{response}");
        Ok(response)
    }
    pub async fn pair(&self, target: &str, code: &str) -> Result<String> {
        ensure!(
            !code.is_empty() && code.bytes().all(|v| v.is_ascii_digit()),
            "invalid pairing code"
        );
        let mut child = self
            .command(None)
            .args(["pair", target])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{code}\n").as_bytes())
            .await?;
        let output = timeout(Duration::from_secs(60), child.wait_with_output()).await??;
        let result = String::from_utf8_lossy(&output.stdout);
        ensure!(
            output.status.success() && result.contains("Successfully paired"),
            "ADB pairing failed"
        );
        Ok(result.trim().into())
    }
    pub async fn dump_ui(&self, serial: &str) -> Result<String> {
        let device = self.host(serial);
        let _ui = device.ui.lock().await;
        let path = format!("/data/local/tmp/md-{}.xml", uuid::Uuid::new_v4());
        let dump = format!(
            "trap 'rm -f {path}' EXIT; uiautomator dump --windows {path} >/dev/null && cat {path}"
        );
        self.run(Some(serial), &["shell", &dump]).await
    }
    pub async fn find_text(&self, serial: &str, display_id: u32, text: &str) -> Result<(u32, u32)> {
        xml_position(&self.dump_ui(serial).await?, display_id, text)
    }
    pub async fn prefetch(&self) -> Result<PathBuf> {
        self.cache.get_or_try_init(fetch).await.cloned()
    }
    pub async fn push(&self, serial: &str) -> Result<()> {
        self.host(serial)
            .pushed
            .get_or_try_init(|| async {
                let path = self.prefetch().await?;
                self.run(
                    Some(serial),
                    &["push", path.to_str().context("invalid server path")?, JAR],
                )
                .await?;
                Ok::<(), anyhow::Error>(())
            })
            .await?;
        Ok(())
    }

    async fn launch_server(
        &self,
        serial: &str,
        mut guard: ScrcpyLaneGuard,
        command: String,
    ) -> Result<(ScrcpyLaneGuard, u16)> {
        let scid = guard.scid();
        let port = self
            .run(
                Some(serial),
                &[
                    "forward",
                    "tcp:0",
                    &format!("localabstract:scrcpy_{scid:08x}"),
                ],
            )
            .await?
            .parse::<u16>()?;
        ensure!(port > 0, "invalid ADB port");
        guard.forwarded(port);
        // Both exec and env keep the shell PID. Record it for targeted cleanup.
        let cmd = format!("echo $$; exec env {command}");
        let mut child = self
            .command(Some(serial))
            .args(["shell", &cmd])
            .stdout(Stdio::piped())
            .spawn()?;
        let mut output = BufReader::new(child.stdout.take().unwrap());
        guard.started(child);
        let mut pid = String::new();
        timeout(Duration::from_secs(5), output.read_line(&mut pid)).await??;
        let pid = pid.trim().parse::<u32>()?;
        ensure!(pid > 1, "invalid server process ID");
        guard.pid(pid);
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut output, &mut tokio::io::sink()).await;
        });
        Ok((guard, port))
    }

    pub async fn start(&self, lane: &LaneId, options: &ScrcpyOptions) -> Result<ScrcpySession> {
        let serial = lane.serial();
        let guard = ScrcpyLaneGuard::reserve(self.clone(), serial.to_string());
        let command = options.command(lane, guard.scid())?;
        self.push(serial).await?;
        // Finish acquiring the PID and exact forwarded port even if the
        // caller cancels mid-command. The returned guard then owns both.
        let adb = self.clone();
        let target = serial.to_string();
        let (guard, port) =
            tokio::spawn(async move { adb.launch_server(&target, guard, command).await }).await??;
        let device = self.host(serial);
        let mut session = timeout(Duration::from_secs(15), async {
            loop {
                match ScrcpySession::open(port, options.audio, device.clipboard.clone()).await {
                    Ok(s) => return Ok(s),
                    Err(error) if error.downcast_ref::<std::io::Error>().is_some() => {
                        sleep(Duration::from_millis(80)).await
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .context("scrcpy server did not start")??;
        session.guard = Some(guard);
        session.display_id = lane.display_id();
        if session.display_id.is_none() {
            let name = format!("md_{}", lane.slot());
            for _ in 0..4 {
                let displays = self.displays(serial).await.unwrap_or_default();
                let mut matches = displays.iter().filter(|d| d.name == name);
                if let Some(info) = matches.next()
                    && matches.next().is_none()
                {
                    session.display_id = Some(info.id);
                    break;
                }
                sleep(Duration::from_millis(80)).await;
            }
        }
        Ok(session)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shell_arguments() -> Result<()> {
        let mut options = ScrcpyOptions {
            display: Some("1080x2400/420".parse()?),
            audio: true,
            max_size: 1001,
            ..Default::default()
        };
        let vd: LaneId = "usb#vd7".parse()?;
        let command = options.command(&vd, 17)?;
        let defaults = ScrcpyOptions::default().command(&vd, 0x7fff_ffff)?;
        assert!(defaults.contains("new_display= vd_name=md_vd7"));
        assert!(defaults.contains("scid=7fffffff"));
        assert!(!defaults.contains("audio_codec"));
        assert!(options.command(&vd, 0x8000_0000).is_err());
        for arg in [
            "5.1",
            "audio_codec=opus",
            "audio_source=output",
            "vd_name=md_vd7",
            "scid=00000011",
            "max_size=1008",
            "new_display=1080x2400/420",
            "display_ime_policy=local",
            "flex_display=true",
        ] {
            assert!(command.split_whitespace().any(|word| word == arg), "{arg}");
        }
        let physical: LaneId = "usb#display0".parse()?;
        assert!(options.command(&physical, 17).is_err());
        options.display = None;
        assert!(options.command(&vd, 17).is_err());
        let command = options.command(&physical, 17)?;
        assert!(!command.contains("new_display"));
        assert!(command.contains("display_id=0"));
        assert!(verify(b"corrupted").is_err());
        Ok(())
    }
    #[test]
    fn search_never_falls_back_to_other_displays() -> Result<()> {
        let dump = r#"<displays>
        <display id="0"><node text="设置" bounds="[0,0][100,200]"/></display>
        <display id="8"><window><node content-desc="设置" bounds="[9,6][15,22]"/></window></display>
        </displays>"#;
        assert_eq!(xml_position(dump, 0, "设置")?, (50, 100));
        assert_eq!(xml_position(dump, 8, "设置")?, (12, 14));
        assert!(xml_position(dump, 2, "设置").is_err());
        let parsed = parse_displays(
            r#"
            mBaseDisplayInfo=DisplayInfo{"Internal", displayId 0, displayGroupId 0}
            mBaseDisplayInfo=DisplayInfo{"md_vd2", displayId 3, displayGroupId 1}
            mOverrideDisplayInfo=DisplayInfo{"md_vd2", displayId 3, displayGroupId 1}
            "#,
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[1],
            DisplayInfo {
                id: 3,
                name: "md_vd2".into()
            }
        );
        let apps = parse_app_inventory(
            r#"
            [server] INFO: List of apps:
             * 小红书                       com.xingin.xhs
             - 航旅纵横 Pro                 com.umetrip.android.msky.app
            package:cn.samsclub.app
            com.dianping.v1/.NovaMainActivity
            "#,
        );
        assert_eq!(
            apps,
            vec![
                ("cn.samsclub.app".into(), None),
                ("com.dianping.v1".into(), None),
                (
                    "com.umetrip.android.msky.app".into(),
                    Some("航旅纵横 Pro".into())
                ),
                ("com.xingin.xhs".into(), Some("小红书".into())),
            ]
        );
        Ok(())
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_push_and_lane_scoped_teardown() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use tokio::{net::TcpListener, task::JoinSet};
        let tmp = tempfile::tempdir()?;
        let script = tmp.path().join("adb-mock");
        let log = tmp.path().join("adb-mock.log");
        let first = TcpListener::bind("127.0.0.1:0").await?;
        let second = TcpListener::bind("127.0.0.1:0").await?;
        let pa = first.local_addr()?.port();
        let pb = second.local_addr()?.port();
        fs::write(&script,format!(r#"#!/bin/sh
echo "$@" >> "$0.log"
case "$3 $4" in
    'push '*) ;;
    'forward tcp:0') if mkdir "$0.used" 2>/dev/null; then echo {pa}; else echo {pb}; fi;;
    'forward --remove') ;;
    'shell echo $$;'*) echo $$; exec sleep 60;;
    'shell dumpsys') echo 'DisplayInfo{{"md_vd0", displayId 8, displayGroupId 0}}'; echo 'DisplayInfo{{"md_vd1", displayId 9, displayGroupId 0}}';;
    'shell if '*) ;;
    *) exit 1;;
esac
"#)).await?;
        fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).await?;
        let adb = AdbClient::new(script);
        adb.cache.set(tmp.path().join("server.jar"))?;
        let mut pushes = JoinSet::new();
        for _ in 0..16 {
            let client = adb.clone();
            pushes.spawn(async move { client.push("phone").await });
        }
        for result in pushes.join_all().await {
            result?;
        }
        assert_eq!(fs::read_to_string(&log).await?.lines().count(), 1);

        async fn server(listener: TcpListener) -> Result<tokio::net::TcpStream> {
            let (mut video, _) = listener.accept().await?;
            video.write_all(&[0; 65]).await?;
            video.write_all(b"h264").await?;
            Ok(listener.accept().await?.0)
        }
        let a = tokio::spawn(server(first));
        let b = tokio::spawn(server(second));
        let opts = ScrcpyOptions::default();
        let mut left = adb.start(&"phone#vd0".parse()?, &opts).await?;
        let mut right = adb.start(&"phone#vd1".parse()?, &opts).await?;
        let _left_socket = a.await??;
        let mut right_socket = b.await??;
        assert_eq!((left.display_id, right.display_id), (Some(8), Some(9)));
        let left_id = left.guard.as_ref().unwrap().scid();
        let right_id = right.guard.as_ref().unwrap().scid();
        assert_ne!(left_id, right_id);
        left.shutdown().await?;
        let record = fs::read_to_string(&log).await?;
        assert!(record.contains(&format!("--remove tcp:{pa}")));
        assert!(!record.contains(&format!("--remove tcp:{pb}")));
        assert!(record.contains(&format!("grep -qxF 'scid={left_id:08x}'")));
        assert!(!record.contains(&format!("grep -qxF 'scid={right_id:08x}'")));
        right.control.send(vec![7]).await?;
        assert_eq!(
            tokio::io::AsyncReadExt::read_u8(&mut right_socket).await?,
            7
        );
        right.shutdown().await?;
        let record = fs::read_to_string(&log).await?;
        assert!(record.contains(&format!("--remove tcp:{pb}")));
        assert_eq!(record.matches("--remove").count(), 2);
        Ok(())
    }
}
