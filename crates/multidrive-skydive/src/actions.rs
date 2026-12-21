use anyhow::{Context, Result, bail, ensure};
use multidrive_core::{AppCatalog, ViewportCell, ViewportGeometry};
use multidrive_scrcpy::{AdbClient, ControlProtocol as Packet, ControlWriterActor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::sleep,
};
use uuid::Uuid;

use crate::LaneConfig;

#[derive(Serialize, Deserialize, Debug)]
pub struct SkydiveEvent {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub batch_seq: Option<u64>,
    #[serde(default, deserialize_with = "parse_updates")]
    pub updates: Vec<Update>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub items: Vec<Value>,
}

// A malformed streaming preview must never discard a valid ready sibling.
fn parse_updates<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Update>, D::Error> {
    let raw = Vec::<Value>::deserialize(d)?;
    Ok(raw
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect())
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Update {
    #[serde(default)]
    pub op: String,
    #[serde(default)]
    pub command_id: String,
    #[serde(default)]
    pub command: Value,
}

impl SkydiveEvent {
    pub fn ready(self) -> impl Iterator<Item = Update> {
        let commands = self.kind == "computer.commands";
        self.updates.into_iter().filter(move |u| {
            commands && matches!(u.op.as_str(), "" | "ready") && !u.command_id.is_empty()
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ActionCommand {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub params: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandAck {
    pub command_id: String,
    pub status: String,
    pub timestamp: f64,
}

impl CommandAck {
    pub(crate) fn new(command_id: String, success: bool) -> Self {
        Self {
            command_id,
            status: if success { "succeeded" } else { "failed" }.into(),
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64()
                * 1000.,
        }
    }
}

pub(crate) fn acknowledgement(results: &[CommandAck]) -> String {
    json!({"type":"computer.command.results","event_id":Uuid::new_v4(),"results":results})
        .to_string()
}

pub(crate) fn instruction(text: &str) -> String {
    json!({"type":"input.text.append","event_id":format!("event_{}",Uuid::new_v4().simple()),"submission_id":Uuid::new_v4(),"text":text,"source":"typed"}).to_string()
}

fn keycode(key: &str) -> Result<u32> {
    let name = key.to_ascii_lowercase();
    Ok(match name.trim_start_matches("keycode_") {
        "back" | "esc" | "escape" => 4,
        "home" => 3,
        "app_switch" | "recents" => 187,
        "enter" | "return" => 66,
        "del" | "backspace" => 67,
        "delete" => 112,
        "tab" => 61,
        "space" => 62,
        "arrowup" | "up" => 19,
        "arrowdown" | "down" => 20,
        "arrowleft" | "left" => 21,
        "arrowright" | "right" => 22,
        "volume_up" => 24,
        "volume_down" => 25,
        "power" => 26,
        s if s.len() == 1 && s.as_bytes()[0].is_ascii_lowercase() => {
            29 + (s.as_bytes()[0] - b'a') as u32
        }
        s if s.len() == 1 && s.as_bytes()[0].is_ascii_digit() => {
            7 + (s.as_bytes()[0] - b'0') as u32
        }
        other => other.parse().context("unknown Android key")?,
    })
}

#[derive(Clone)]
pub(crate) struct Device {
    pub writer: ControlWriterActor,
    pub display_id: Option<u32>,
}

pub(crate) struct Request {
    command: ActionCommand,
    done: oneshot::Sender<Result<()>>,
}

pub(crate) async fn submit(tx: &mpsc::Sender<Request>, input: Value) -> Result<()> {
    let (done, wait) = oneshot::channel();
    let command = serde_json::from_value(input)?;
    tx.send(Request { command, done })
        .await
        .map_err(|_| anyhow::anyhow!("lane stopped"))?;
    wait.await?
}

type Point = (f64, f64);

fn point(value: &Value) -> Option<Point> {
    Some((
        value.get("x").or_else(|| value.get(0))?.as_f64()?,
        value.get("y").or_else(|| value.get(1))?.as_f64()?,
    ))
}

impl ActionCommand {
    fn string(&self, names: &[&str]) -> Result<&str> {
        names
            .iter()
            .find_map(|k| self.params.get(*k)?.as_str())
            .context("missing command argument")
    }

    fn number(&self, names: &[&str]) -> Option<f64> {
        names.iter().find_map(|k| self.params.get(*k)?.as_f64())
    }

    fn target(&self) -> Option<Point> {
        self.number(&["x", "x1", "start_x"])
            .zip(self.number(&["y", "y1", "start_y"]))
            .or_else(|| {
                ["position", "coordinate", "point", "start", "from", "center"]
                    .iter()
                    .find_map(|k| point(self.params.get(*k)?))
            })
    }

    fn duration(&self, default_ms: u64) -> Duration {
        let ms = self
            .number(&["duration_ms", "ms"])
            .or_else(|| self.number(&["duration", "seconds"]).map(|s| s * 1000.0));
        Duration::from_millis((ms.unwrap_or(default_ms as f64) as u64).min(60_000))
    }
}

// One worker per lane serializes whole gestures, including inter-packet delays.
// The writer actor beneath it independently owns the socket and handles flushes.
pub(crate) async fn worker(
    mut requests: mpsc::Receiver<Request>,
    mut devices: watch::Receiver<Option<Device>>,
    viewport: Arc<ViewportCell>,
    config: &LaneConfig,
) -> Result<()> {
    let mut last = None;
    while let Some(Request { command, done }) = requests.recv().await {
        let device = devices
            .wait_for(Option::is_some)
            .await?
            .clone()
            .context("device disconnected")?;
        let status = Gesture {
            device,
            viewport: &viewport,
            config,
            geometry: viewport.load(),
        }
        .execute(command, &mut last)
        .await;
        let _ = done.send(status);
    }
    Ok(())
}

struct Gesture<'a> {
    device: Device,
    viewport: &'a ViewportCell,
    config: &'a LaneConfig,
    geometry: Arc<ViewportGeometry>,
}

impl Gesture<'_> {
    fn packet(&self, action: u8, finger: u8, (x, y): Point) -> Vec<u8> {
        let g = &self.geometry;
        let (x, y) = g.map(x, y);
        Packet::touch(action, finger, x, y, g.video_width, g.video_height)
    }

    async fn touch(&self, action: u8, p: Point) -> Result<()> {
        self.device.writer.send(self.packet(action, 0, p)).await
    }

    async fn tap(&self, p: Point, hold: Duration) -> Result<()> {
        self.touch(0, p).await?;
        if !hold.is_zero() {
            sleep(hold).await;
        }
        self.touch(1, p).await
    }

    async fn path(&self, points: &[Point], duration: Duration) -> Result<()> {
        ensure!(points.len() >= 2, "drag requires a path");
        self.touch(0, points[0]).await?;
        for &p in &points[1..] {
            sleep(duration / (points.len() - 1) as u32).await;
            self.touch(2, p).await?;
        }
        self.touch(1, points[points.len() - 1]).await
    }

    async fn pinch(&self, (x, y): Point, scale: f64, duration: Duration) -> Result<()> {
        ensure!(scale > 0., "invalid scale");
        let radius = (self.geometry.wire_width as f64 * 0.2) / scale.max(1.);
        for i in 0..=9 {
            let dx = radius * (1. + (scale - 1.) * f64::from(i.min(8)) / 8.);
            let action = match i {
                0 => 0,
                9 => 1,
                _ => 2,
            };
            let mut pair = self.packet(action, 0, (x - dx, y));
            pair.extend(self.packet(action, 1, (x + dx, y)));
            self.device.writer.send(pair).await?;
            if i < 8 {
                sleep(duration / 8).await;
            }
        }
        Ok(())
    }

    async fn execute(&self, cmd: ActionCommand, last: &mut Option<Point>) -> Result<()> {
        let mut action = cmd
            .kind
            .strip_prefix("computer.")
            .context("expected computer command")?;
        if action == "gesture" {
            action = cmd.string(&["gesture", "name", "action"])?;
        }
        let cursor = cmd.target().or(*last);
        let pos = || cursor.context("missing position");
        let center = (
            self.geometry.wire_width as f64 / 2.,
            self.geometry.wire_height as f64 / 2.,
        );
        let writer = &self.device.writer;
        match action {
            "move" | "release" => {
                let p = pos()?;
                self.touch(if action == "move" { 2 } else { 1 }, p).await?;
                *last = Some(p);
            }
            "click" | "tap" | "long_press" => {
                let p = pos()?;
                self.tap(
                    p,
                    cmd.duration(if action == "long_press" { 600 } else { 0 }),
                )
                .await?;
                *last = Some(p);
            }
            "drag" | "swipe" | "scroll" | "fling" => {
                let mut points = Vec::new();
                if let Some(path) = cmd.params.get("path").and_then(Value::as_array) {
                    for entry in path {
                        points.push(point(entry).context("invalid path coordinate")?);
                    }
                } else {
                    let scroll = matches!(action, "scroll" | "fling");
                    let (x, y) = if scroll {
                        cmd.target().unwrap_or(center)
                    } else {
                        pos()?
                    };
                    let end = if scroll {
                        let mut dx = cmd
                            .number(&["delta_x", "dx", "scroll_x", "velocity_x"])
                            .unwrap_or_default();
                        let mut dy = cmd
                            .number(&["delta_y", "dy", "scroll_y", "velocity_y", "amount"])
                            .unwrap_or_default();
                        if let Some(direction) = cmd.params.get("direction").and_then(Value::as_str)
                        {
                            let distance = cmd
                                .number(&["amount", "distance"])
                                .unwrap_or(center.1 * 0.8);
                            (dx, dy) = match direction {
                                "up" => (0., -distance),
                                "down" => (0., distance),
                                "left" => (-distance, 0.),
                                "right" => (distance, 0.),
                                _ => bail!("unknown scroll direction"),
                            };
                        }
                        ensure!(dx != 0. || dy != 0., "scroll requires a non-zero distance");
                        (x - dx, y - dy)
                    } else {
                        cmd.number(&["x2", "end_x", "to_x"])
                            .zip(cmd.number(&["y2", "end_y", "to_y"]))
                            .or_else(|| {
                                ["to", "end"]
                                    .iter()
                                    .find_map(|key| point(cmd.params.get(*key)?))
                            })
                            .context("missing endpoint")?
                    };
                    for i in 0..=8 {
                        let t = f64::from(i) / 8.;
                        points.push((x + (end.0 - x) * t, y + (end.1 - y) * t));
                    }
                }
                self.path(
                    &points,
                    cmd.duration(if action == "fling" { 60 } else { 160 }),
                )
                .await?;
                *last = points.last().copied();
            }
            "pinch" => {
                self.pinch(
                    cmd.target().unwrap_or(center),
                    cmd.number(&["scale", "factor"]).context("missing scale")?,
                    cmd.duration(220),
                )
                .await?
            }
            "sleep" | "wait" => sleep(cmd.duration(500)).await,
            "stop" => {}
            "notifications" => writer.send(Packet::notifications()).await?,
            "press" | "key" | "back" | "home" | "recents" => {
                let code = if matches!(action, "press" | "key") {
                    if let Some(n) = cmd.params.get("keycode").and_then(Value::as_u64) {
                        u32::try_from(n)?
                    } else {
                        keycode(cmd.string(&["key", "keycode", "name"])?)?
                    }
                } else {
                    keycode(action)?
                };
                writer.send(Packet::key(code)).await?;
            }
            "text" | "type" => writer.text(cmd.string(&["text", "value"])?, false).await?,
            "launch_app" | "open_app" => {
                let name = AppCatalog::resolve(
                    cmd.string(&["app", "package", "name", "package_name", "app_name"])?,
                    self.config.brand.as_deref(),
                )?;
                writer.send(Packet::start_app(&name)?).await?;
            }
            "resize" | "resize_display" => {
                ensure!(
                    self.config.virtual_display,
                    "only virtual displays can be resized"
                );
                let size = |k: &str| -> Result<u16> {
                    Ok(u16::try_from(
                        cmd.params
                            .get(k)
                            .and_then(Value::as_u64)
                            .context("missing size")?,
                    )?)
                };
                let (w, h) = (size("width")?, size("height")?);
                ensure!(w > 0 && h > 0, "display dimensions must be positive");
                writer.send(Packet::resize(w, h)).await?;
                self.viewport.resize(w, h);
            }
            "tap_text" | "click_text" => {
                let display = self.device.display_id.context("display not discovered")?;
                ensure!(
                    !self.config.virtual_display || display != 0,
                    "virtual display cannot target display 0"
                );
                let (x, y) = AdbClient::default()
                    .find_text(
                        &self.config.serial,
                        display,
                        cmd.string(&["text", "label"])?,
                    )
                    .await?;
                let g = &self.geometry;
                let (x, y) = g.display_to_video(x, y);
                let mut bytes = Packet::touch(0, 0, x, y, g.video_width, g.video_height);
                bytes.extend(Packet::touch(1, 0, x, y, g.video_width, g.video_height));
                writer.send(bytes).await?;
            }
            _ => bail!("unsupported action {action}"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_are_never_executed() {
        let event:SkydiveEvent=serde_json::from_value(json!({"type":"computer.commands","batch_seq":1,"updates":[
            {"op":"begin","command_id":null},{"op":"begin","command_id":"a"},{"op":"delta","command":"partial"},{"op":"cancelled","command_id":"a"},{"op":"cancel","command_id":"a"},
            {"op":"ready","command_id":"b","command":{"type":"computer.stop"}},{"command_id":"c","command":{"type":"computer.wait"}}
        ]})).unwrap();
        assert_eq!(
            event.ready().map(|u| u.command_id).collect::<Vec<_>>(),
            ["b", "c"]
        );
    }

    #[test]
    fn envelopes() {
        let ack: Value =
            serde_json::from_str(&acknowledgement(&[CommandAck::new("123".into(), true)])).unwrap();
        assert!(ack.get("batch_seq").is_none());
        assert_eq!(ack["results"][0]["status"], "succeeded");
        assert!(ack["results"][0]["timestamp"].is_f64());
        let sent: Value = serde_json::from_str(&instruction("测试")).unwrap();
        assert_eq!(sent["text"], "测试");
        assert!(sent["event_id"].as_str().unwrap().starts_with("event_"));
    }

    #[test]
    fn positions_and_keys() {
        let cmd: ActionCommand =
            serde_json::from_value(json!({"type":"computer.click","position":[8,9]})).unwrap();
        assert_eq!(cmd.target(), Some((8., 9.)));
        assert_eq!(keycode("KEYCODE_ENTER").unwrap(), 66);
        assert!(keycode("unknown").is_err());
    }

    #[tokio::test]
    async fn gestures_use_a_single_geometry_and_distinct_fingers() {
        use tokio::io::AsyncReadExt;
        let (socket, mut peer) = tokio::io::duplex(2048);
        let config = LaneConfig::default();
        let viewport = ViewportCell::new(1080, 1920);
        viewport.set_wire(540, 960);
        let gesture = Gesture {
            device: Device {
                writer: ControlWriterActor::spawn(socket, 2),
                display_id: None,
            },
            viewport: &viewport,
            config: &config,
            geometry: viewport.load(),
        };
        viewport.update_video(720, 1280);
        let mut cursor = None;
        for action in [
            json!({"type":"computer.move","x":10,"y":40}),
            json!({"type":"computer.long_press","duration_ms":0}),
            json!({"type":"computer.release"}),
            json!({"type":"computer.pinch","center":[270,480],"scale":2,"duration_ms":0}),
        ] {
            gesture
                .execute(serde_json::from_value(action).unwrap(), &mut cursor)
                .await
                .unwrap();
        }
        let mut packet = [0; 32];
        for code in [2, 0, 1, 1] {
            peer.read_exact(&mut packet).await.unwrap();
            assert_eq!(packet[..], Packet::touch(code, 0, 20, 80, 1080, 1920));
        }
        for code in [0, 2, 2, 2, 2, 2, 2, 2, 2, 1] {
            for finger in 0..2 {
                peer.read_exact(&mut packet).await.unwrap();
                assert_eq!(packet[1], code);
                assert_eq!(
                    i64::from_be_bytes(packet[2..10].try_into().unwrap()),
                    -2 - finger
                );
                let x = u32::from_be_bytes(packet[10..14].try_into().unwrap());
                assert_eq!(x < 540, finger == 0);
            }
        }
    }

    #[tokio::test]
    async fn worker_waits_for_connection_and_rejects_unsafe_inputs() {
        use tokio::io::AsyncReadExt;
        let (socket, mut peer) = tokio::io::duplex(2048);
        let (tx, rx) = mpsc::channel(2);
        let (devices, device) = watch::channel(None);
        let viewport = Arc::new(ViewportCell::new(400, 800));
        let worker = tokio::spawn(async move {
            worker(rx, device, viewport, &LaneConfig::default())
                .await
                .unwrap();
        });
        let first = tokio::spawn({
            let tx = tx.clone();
            async move { submit(&tx, json!({"type":"computer.open_app","name":"+微信"})).await }
        });
        tokio::task::yield_now().await;
        assert!(!first.is_finished());
        devices.send_replace(Some(Device {
            writer: ControlWriterActor::spawn(socket, 8),
            display_id: Some(0),
        }));
        first.await.unwrap().unwrap();
        for fail in [
            json!({"type":"computer.click_text","text":"hey"}),
            json!({"type":"computer.resize","width":0,"height":5}),
            json!({"type":"computer.unknown"}),
            json!({"type":"computer.scroll"}),
            json!({"type":"computer.press","key":"bad key"}),
            json!({"type":"computer.open_app","app":"invalid*"}),
        ] {
            assert!(submit(&tx, fail).await.is_err());
        }
        for ok in [
            json!({"type":"computer.gesture","name":"back"}),
            json!({"type":"computer.home"}),
            json!({"type":"computer.recents"}),
            json!({"type":"computer.notifications"}),
            json!({"type":"computer.type","text":"abc"}),
            json!({"type":"computer.key","key":"enter"}),
            json!({"type":"computer.resize_display","width":800,"height":400}),
            json!({"type":"computer.sleep","ms":0}),
            json!({"type":"computer.stop"}),
        ] {
            submit(&tx, ok).await.unwrap();
        }
        drop(tx);
        drop(devices);
        worker.await.unwrap();
        let mut bytes = vec![];
        peer.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(
            bytes,
            [
                Packet::start_app("+com.tencent.mm").unwrap(),
                Packet::key(4),
                Packet::key(3),
                Packet::key(187),
                Packet::notifications(),
                Packet::ascii("abc").unwrap(),
                Packet::key(66),
                Packet::resize(800, 400)
            ]
            .concat()
        );
    }
}
