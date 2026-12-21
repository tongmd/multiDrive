//! One ordered command stream and one zero-transcode WebRTC session per lane.
mod actions;
mod media;
mod peer;

pub use actions::{ActionCommand, CommandAck, SkydiveEvent, Update};
pub use media::VideoSnapshot;
pub use peer::{ENDPOINT, validate_model, validate_sdp};

use actions::{Request, instruction, submit};
use anyhow::{Result, ensure};
use arc_swap::ArcSwap;
use bytes::Bytes;
use media::{Bridge, VideoFeed, dimensions};
use multidrive_core::{IdempotencyLedger, ViewportCell, ViewportGeometry};
use multidrive_scrcpy::ScrcpySession;
use peer::Peer;
use serde::Serialize;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, sleep, sleep_until},
};
use tokio_util::sync::{CancellationToken, DropGuard};
use webrtc::data_channel::RTCDataChannel;

#[derive(Clone)]
pub struct LaneConfig {
    pub endpoint: String,
    pub model: Option<String>,
    pub access_token: String,
    pub account_id: String,
    pub serial: String,
    pub brand: Option<String>,
    pub virtual_display: bool,
    pub display_size: Option<(u16, u16)>,
    pub wire_size: Option<(u16, u16)>,
    pub initial_app: Option<String>,
    pub task: Option<String>,
    pub once: bool,
    pub max_duration: Option<Duration>,
}

impl Default for LaneConfig {
    fn default() -> Self {
        Self {
            endpoint: ENDPOINT.into(),
            model: Some("sd-fast".into()),
            access_token: String::new(),
            account_id: String::new(),
            serial: String::new(),
            brand: None,
            virtual_display: true,
            display_size: None,
            wire_size: None,
            initial_app: None,
            task: None,
            once: false,
            max_duration: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LaneTelemetry {
    pub session_id: String,
    pub frames: u64,
    pub commands: u64,
    pub reconnects: u64,
    pub actions: Arc<Vec<CommandAck>>,
    pub viewport: Arc<ViewportGeometry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Arc<Vec<serde_json::Value>>,
}

#[derive(Clone)]
struct Stats(Arc<ArcSwap<LaneTelemetry>>);
impl Stats {
    fn update(&self, apply: impl Fn(&mut LaneTelemetry)) {
        self.0.rcu(|current| {
            let mut next = (**current).clone();
            apply(&mut next);
            Arc::new(next)
        });
    }

    fn record(&self, ack: &CommandAck) {
        self.update(|snapshot| {
            snapshot.commands += 1;
            let actions = Arc::make_mut(&mut snapshot.actions);
            if actions.len() == 128 {
                actions.remove(0);
            }
            actions.push(ack.clone());
        });
    }

    fn note(&self, summary: Option<&str>, items: &[serde_json::Value]) {
        let text = summary.map(str::trim).filter(|s| !s.is_empty());
        if text.is_none() && items.is_empty() {
            return;
        }
        self.update(|snapshot| {
            if let Some(s) = text {
                snapshot.summary = Some(s.chars().take(1200).collect());
            }
            if !items.is_empty() {
                let target = Arc::make_mut(&mut snapshot.items);
                for item in items {
                    if item.is_object() && target.len() < 16 {
                        target.push(item.clone());
                    }
                }
            }
        });
    }
}

#[derive(Clone)]
pub struct LaneRunner {
    dc: Arc<RTCDataChannel>,
    tx: mpsc::Sender<Request>,
    stats: Stats,
    video: watch::Receiver<VideoSnapshot>,
    cancel: CancellationToken,
    _guard: Arc<DropGuard>,
    done: watch::Receiver<Option<Result<(), String>>>,
}

impl LaneRunner {
    /// The connector is also used after a dropped Android transport. It should
    /// acquire and release the phone's startup permit inside the returned future.
    pub async fn start<F, Fut>(source: F, mut config: LaneConfig) -> Result<Self>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ScrcpySession>> + Send + 'static,
    {
        if let Some(model) = &config.model {
            validate_model(model)?;
        }
        let mut session = source().await?;
        let (w, h) = dimensions(&mut session).await?;
        let (dw, dh) = config.display_size.unwrap_or((w, h));
        let viewport = Arc::new(ViewportCell::new(dw, dh));
        viewport.update_video(w, h);
        if let Some((x, y)) = config.wire_size {
            viewport.set_wire(x, y);
        }
        let (events, inbox) = mpsc::channel(128);
        let peer = Peer::connect(&config, events).await?;
        config.access_token.clear();
        let stats = Stats(Arc::new(ArcSwap::from_pointee(LaneTelemetry {
            session_id: peer.session_id.clone(),
            frames: 0,
            commands: 0,
            reconnects: 0,
            actions: Arc::default(),
            viewport: viewport.load(),
            summary: None,
            items: Arc::default(),
        })));
        let initial = config.initial_app.take();
        let task = config.task.take();
        let (tx, rx) = mpsc::channel(256);
        let (complete, done) = watch::channel(None);
        let cancel = CancellationToken::new();
        let feed = VideoFeed::default();
        let runner = Self {
            dc: peer.dc.clone(),
            tx: tx.clone(),
            stats: stats.clone(),
            video: feed.latest.subscribe(),
            cancel: cancel.clone(),
            _guard: Arc::new(cancel.clone().drop_guard()),
            done,
        };
        tokio::spawn(async move {
            let mut session = Some(session);
            let (devices, device) = watch::channel(None);
            let bridge = Bridge {
                peer: &peer,
                devices,
                feed,
                viewport: viewport.clone(),
                stats: stats.clone(),
            };
            let deadline = async {
                if let Some(limit) = config.max_duration {
                    sleep(limit).await
                } else {
                    std::future::pending::<()>().await
                }
            };
            let outcome = tokio::select! {
                result=bridge.run(&mut session,source)=>result,
                result=actions::worker(rx,device,viewport,&config)=>result,
                result=command_loop(&peer,inbox,tx,stats,config.once)=>result,
                _=cancel.cancelled()=>Ok(()),
                _=deadline=>Ok(()),
            };
            drop(bridge);
            let (close, shutdown) = tokio::join!(peer.close(), media::shutdown(&mut session));
            complete.send_replace(Some(
                outcome
                    .and(close)
                    .and(shutdown)
                    .map_err(|e| format!("{e:#}")),
            ));
        });
        if let Some(app) = initial {
            runner.app(&app).await?;
        }
        if let Some(text) = task {
            runner.instruct(&text).await?;
        }
        Ok(runner)
    }

    pub fn telemetry(&self) -> Arc<LaneTelemetry> {
        self.stats.0.load_full()
    }
    pub fn video(&self) -> watch::Receiver<VideoSnapshot> {
        self.video.clone()
    }

    pub async fn instruct(&self, text: &str) -> Result<()> {
        ensure!(!text.trim().is_empty(), "empty instruction");
        self.dc.send_text(instruction(text)).await?;
        Ok(())
    }

    pub async fn app(&self, app: &str) -> Result<()> {
        submit(&self.tx, json!({"type":"computer.launch_app","app":app})).await
    }
    pub async fn tap(&self, x: u16, y: u16) -> Result<()> {
        submit(&self.tx, json!({"type":"computer.click","x":x,"y":y})).await
    }
    pub async fn swipe(&self, x: u16, y: u16, x2: u16, y2: u16, duration_ms: u64) -> Result<()> {
        submit(
            &self.tx,
            json!({"type":"computer.drag","x":x,"y":y,"x2":x2,"y2":y2,"duration_ms":duration_ms}),
        )
        .await
    }
    pub async fn resize(&self, width: u16, height: u16) -> Result<()> {
        submit(
            &self.tx,
            json!({"type":"computer.resize","width":width,"height":height}),
        )
        .await
    }
    pub async fn stop(&self) -> Result<()> {
        self.cancel.cancel();
        self.wait().await
    }
    pub async fn wait(&self) -> Result<()> {
        let mut rx = self.done.clone();
        let result = rx.wait_for(Option::is_some).await?.clone();
        result
            .expect("supervisor finished")
            .map_err(anyhow::Error::msg)
    }
}

async fn command_loop(
    peer: &Peer,
    mut inbox: mpsc::Receiver<Bytes>,
    tx: mpsc::Sender<Request>,
    stats: Stats,
    once: bool,
) -> Result<()> {
    let ledger = IdempotencyLedger::new(65_536);
    let mut stop_at = None;
    loop {
        let drain = async {
            if let Some(when) = stop_at {
                sleep_until(when).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let raw = tokio::select! {
            _=drain=>return Ok(()),
            _=peer.disconnected.cancelled()=>None,
            message=inbox.recv()=>message,
        };
        let Some(raw) = raw else {
            ensure!(stop_at.is_some(), "Skydive data channel disconnected");
            return Ok(());
        };
        let Ok(event) = serde_json::from_slice::<SkydiveEvent>(&raw) else {
            continue;
        };
        stats.note(
            event.summary.as_deref().or(event.text.as_deref()),
            &event.items,
        );
        let mut results = Vec::new();
        let mut stop = false;
        for update in event.ready() {
            let id = update.command_id;
            let command_id = id.clone();
            let queue = tx.clone();
            let stats = stats.clone();
            let (ack, stopping) = ledger
                .execute(&id, move || async move {
                    let end = update.command["type"] == "computer.stop";
                    let success = submit(&queue, update.command).await.is_ok();
                    let ack = CommandAck::new(command_id, success);
                    stats.record(&ack);
                    (ack, end && success)
                })
                .await
                .unwrap_or_else(|_| (CommandAck::new(id, false), false));
            stop |= stopping;
            results.push(ack);
        }
        if !results.is_empty() {
            peer.dc
                .send_text(actions::acknowledgement(&results))
                .await?;
        }
        // Leave the channel up briefly for retransmissions of the final batch.
        if once && stop && stop_at.is_none() {
            stop_at = Some(Instant::now() + Duration::from_millis(250));
        }
    }
}
