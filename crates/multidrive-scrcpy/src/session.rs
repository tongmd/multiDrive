use crate::{AdbClient, ControlWriterActor, ScrcpyStreamParser};
use anyhow::{Context, Result, ensure};
use dashmap::DashSet;
use std::{
    net::Ipv4Addr,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::{io::AsyncReadExt, net::TcpStream, process::Child, sync::Mutex, time::timeout};

static RESERVED: LazyLock<DashSet<u32>> = LazyLock::new(DashSet::new);

struct Reservation(u32);
impl Drop for Reservation {
    fn drop(&mut self) {
        RESERVED.remove(&self.0);
    }
}
struct Resources {
    _lease: tokio::sync::watch::Receiver<()>,
    adb: AdbClient,
    serial: String,
    scid: Reservation,
    port: Option<u16>,
    child: Option<Child>,
    pid: Option<u32>,
    direct: bool,
}
impl Resources {
    async fn cleanup(mut self) -> Result<()> {
        let mut kill = Ok(());
        if self.direct {
            if let Some(pid) = self.pid {
                let stop = format!(
                    r#"if tr '\000' '\n' < /proc/{pid}/cmdline | grep -qxF 'scid={:08x}'; then kill {pid}; fi"#,
                    self.scid.0
                );
                kill = self
                    .adb
                    .run(Some(&self.serial), &["shell", &stop])
                    .await
                    .map(|_| ());
            }
            if let Some(port) = self.port {
                let _ = self.adb.remove_direct_forward(&self.serial, port).await;
            }
            return kill;
        }
        if let Some(mut child) = self.child.take() {
            if let Some(pid) = self.pid
                && matches!(child.try_wait(), Ok(None))
            {
                // A stale PID alone is never authority to terminate a process.
                let stop = format!(
                    r#"if tr '\000' '\n' < /proc/{pid}/cmdline | grep -qxF 'scid={:08x}'; then kill {pid}; fi"#,
                    self.scid.0
                );
                kill = self
                    .adb
                    .run(Some(&self.serial), &["shell", &stop])
                    .await
                    .map(|_| ());
            }
            let _ = child.kill().await;
        }
        if let Some(port) = self.port {
            self.adb
                .run(
                    Some(&self.serial),
                    &["forward", "--remove", &format!("tcp:{port}")],
                )
                .await?;
        }
        kill
    }
}

/// Owns only one device serial, ephemeral forward and matching server process.
pub struct ScrcpyLaneGuard(Option<Resources>);
impl ScrcpyLaneGuard {
    pub(crate) fn reserve(adb: AdbClient, serial: String) -> Self {
        let scid = loop {
            let id = rand::random_range(1..=0x7fff_ffff);
            if RESERVED.insert(id) {
                break Reservation(id);
            }
        };
        Self(Some(Resources {
            _lease: adb.guards.subscribe(),
            adb,
            serial,
            scid,
            port: None,
            child: None,
            pid: None,
            direct: false,
        }))
    }
    pub fn scid(&self) -> u32 {
        self.0.as_ref().unwrap().scid.0
    }
    pub(crate) fn pid(&mut self, pid: u32) {
        self.0.as_mut().unwrap().pid = Some(pid);
    }
    pub(crate) fn forwarded(&mut self, port: u16) {
        self.0.as_mut().unwrap().port = Some(port);
    }
    pub(crate) fn started(&mut self, child: Child) {
        self.0.as_mut().unwrap().child = Some(child);
    }
    pub(crate) fn mark_direct(&mut self) {
        self.0.as_mut().unwrap().direct = true;
    }
    pub async fn shutdown(mut self) -> Result<()> {
        tokio::spawn(self.0.take().unwrap().cleanup()).await?
    }
}
impl Drop for ScrcpyLaneGuard {
    fn drop(&mut self) {
        if let Some(r) = self.0.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(r.cleanup());
        }
    }
}

pub struct ScrcpySession {
    pub name: String,
    pub codec: [u8; 4],
    pub video: ScrcpyStreamParser,
    pub audio: Option<ScrcpyStreamParser>,
    pub control: ControlWriterActor,
    pub display_id: Option<u32>,
    pub guard: Option<ScrcpyLaneGuard>,
}
impl ScrcpySession {
    pub async fn connect(port: u16, audio: bool) -> Result<Self> {
        Self::open(port, audio, Arc::default()).await
    }
    pub(crate) async fn open(
        port: u16,
        audio: bool,
        clipboard_gate: Arc<Mutex<()>>,
    ) -> Result<Self> {
        timeout(Duration::from_secs(10), async {
            let addr = (Ipv4Addr::LOCALHOST, port);
            let mut video = TcpStream::connect(addr).await?;
            ensure!(video.read_u8().await? == 0, "missing dummy byte");
            // The server accepts all three sockets before sending the name.
            let audio = if audio {
                Some(TcpStream::connect(addr).await?)
            } else {
                None
            };
            let socket = TcpStream::connect(addr).await?;
            socket.set_nodelay(true)?;
            let mut name = [0; 64];
            video.read_exact(&mut name).await?;
            let name = std::str::from_utf8(&name)?
                .trim_end_matches('\0')
                .to_string();
            let mut codec = [0; 4];
            video.read_exact(&mut codec).await?;
            ensure!(
                matches!(&codec, b"h264" | b"h265"),
                "unexpected video codec {codec:?}"
            );
            let video_codec = codec;
            let audio = if let Some(mut stream) = audio {
                stream.read_exact(&mut codec).await?;
                match &codec {
                    b"opus" => Some(ScrcpyStreamParser::new(stream)),
                    [0, 0, 0, 0] => None,
                    _ => anyhow::bail!("expected Opus, got {codec:?}"),
                }
            } else {
                None
            };
            let (reader, writer) = socket.into_split();
            let mut control = ControlWriterActor::spawn(writer, 256);
            control.attach(reader, clipboard_gate);
            Ok(Self {
                name,
                codec: video_codec,
                video: ScrcpyStreamParser::new(video),
                audio,
                control,
                display_id: None,
                guard: None,
            })
        })
        .await
        .context("scrcpy handshake timed out")?
    }
    pub async fn shutdown(&mut self) -> Result<()> {
        if let Some(guard) = self.guard.take() {
            guard.shutdown().await?;
        }
        Ok(())
    }
}
