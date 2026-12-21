//! Concurrent lane lifecycle and control planes.
mod agy;
mod http;
pub mod mcp;
pub use http::router;
use std::{
    future::Future,
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use arc_swap::ArcSwap;
use dashmap::{DashMap, mapref::entry::Entry};
use futures::future::{BoxFuture, join_all};
use multidrive_core::{AppCatalog, AuthStore, InstalledApp, LaneId, VirtualDisplaySpec};
use multidrive_scrcpy::{AdbClient, ScrcpyOptions, ScrcpySession};
use multidrive_skydive::{LaneConfig, LaneRunner};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tokio::sync::{Semaphore, watch};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneSpec {
    #[serde(alias = "serial")]
    pub device: String,
    #[serde(default)]
    pub slot: Option<String>,
    #[serde(default, deserialize_with = "parse_display")]
    pub vd: VirtualDisplaySpec,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub once: bool,
    #[serde(default)]
    pub max_duration: Option<u64>,
    #[serde(default)]
    pub audio: bool,
    #[serde(default)]
    pub mic: bool,
}

impl LaneSpec {
    fn validate(&self) -> Result<()> {
        self.vd.validate()?;
        if let Some(app) = &self.app {
            multidrive_core::AppCatalog::resolve(app, None)?;
        }
        ensure!(
            self.task.as_ref().is_none_or(|s| !s.trim().is_empty()),
            "empty task"
        );
        ensure!(
            self.max_duration != Some(0),
            "max_duration must be positive"
        );
        Ok(())
    }
}

fn parse_display<'de, D: serde::Deserializer<'de>>(d: D) -> Result<VirtualDisplaySpec, D::Error> {
    let value = Value::deserialize(d)?;
    match value {
        Value::String(s) => s.parse().map_err(serde::de::Error::custom),
        other => serde_json::from_value(other).map_err(serde::de::Error::custom),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub lanes: Vec<LaneSpec>,
}

impl Manifest {
    /// Give unnamed slots stable numbers within this batch, per Android device.
    pub fn normalize(mut self) -> Result<Vec<(LaneId, LaneSpec)>> {
        use std::collections::{HashMap, HashSet};
        ensure!(!self.lanes.is_empty(), "empty fleet");
        let mut taken = HashSet::new();
        for spec in &self.lanes {
            spec.validate()?;
            if let Some(slot) = &spec.slot {
                let id = LaneId::new(&spec.device, slot)?;
                ensure!(taken.insert(id.clone()), "duplicate lane {id}");
            }
        }
        let mut next = HashMap::new();
        self.lanes
            .drain(..)
            .map(|mut spec| {
                let id = if let Some(slot) = &spec.slot {
                    LaneId::new(&spec.device, slot)?
                } else {
                    let n = next.entry(spec.device.clone()).or_insert(0usize);
                    loop {
                        let id = LaneId::new(&spec.device, format!("vd{n}"))?;
                        *n += 1;
                        if taken.insert(id.clone()) {
                            break id;
                        }
                    }
                };
                spec.slot = Some(id.slot().into());
                Ok((id, spec))
            })
            .collect()
    }
}

type Connector =
    dyn Fn(LaneId, ScrcpyOptions) -> BoxFuture<'static, Result<ScrcpySession>> + Send + Sync;

pub struct FleetOrchestrator {
    lanes: DashMap<LaneId, Arc<ManagedLane>>,
    setup: DashMap<String, Arc<Semaphore>>,
    adb: AdbClient,
    host_apps: ArcSwap<Vec<(String, Option<String>)>>,
    connector: Arc<Connector>,
    config: LaneConfig,
    auth: Option<AuthStore>,
    shutdown: CancellationToken,
}

pub struct ManagedLane {
    id: LaneId,
    runner: OnceLock<LaneRunner>,
    cancel: CancellationToken,
    done: watch::Sender<Option<Result<(), String>>>,
}
impl ManagedLane {
    pub fn snapshot(&self) -> Value {
        json!({"id":self.id,"telemetry":self.runner.get().map(|r|r.telemetry()),"starting":self.runner.get().is_none()})
    }
    pub fn runner(&self) -> Result<&LaneRunner> {
        self.runner.get().context("lane is starting")
    }
    pub async fn wait(&self) -> Result<()> {
        let mut rx = self.done.subscribe();
        let result = rx.wait_for(Option::is_some).await?.clone();
        result.unwrap().map_err(anyhow::Error::msg)
    }
    pub async fn stop(&self) -> Result<()> {
        self.cancel.cancel();
        self.wait().await
    }
}

impl FleetOrchestrator {
    pub fn new(auth: AuthStore, config: LaneConfig) -> Arc<Self> {
        Self::with_adb(auth, config, AdbClient::default())
    }

    pub fn with_adb(auth: AuthStore, config: LaneConfig, adb: AdbClient) -> Arc<Self> {
        let client = adb.clone();
        Arc::new(Self {
            adb,
            host_apps: ArcSwap::from_pointee(Vec::new()),
            auth: Some(auth),
            config,
            connector: Arc::new(move |id, options| {
                let client = client.clone();
                Box::pin(async move { client.start(&id, &options).await })
            }),
            lanes: DashMap::new(),
            setup: DashMap::new(),
            shutdown: CancellationToken::new(),
        })
    }
    /// Inject a transport, for example an existing set of forwarded sockets.
    pub fn with_connector<F, Fut>(config: LaneConfig, connector: F) -> Arc<Self>
    where
        F: Fn(LaneId, ScrcpyOptions) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ScrcpySession>> + Send + 'static,
    {
        Self::with_adb_and_connector(AdbClient::default(), config, connector)
    }

    pub fn with_adb_and_connector<F, Fut>(
        adb: AdbClient,
        config: LaneConfig,
        connector: F,
    ) -> Arc<Self>
    where
        F: Fn(LaneId, ScrcpyOptions) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ScrcpySession>> + Send + 'static,
    {
        Arc::new(Self {
            adb,
            host_apps: ArcSwap::from_pointee(Vec::new()),
            auth: None,
            config,
            connector: Arc::new(move |id, options| Box::pin(connector(id, options))),
            lanes: DashMap::new(),
            setup: DashMap::new(),
            shutdown: CancellationToken::new(),
        })
    }
    pub fn adb(&self) -> &AdbClient {
        &self.adb
    }
    /// Populate launchable apps discovered directly by the host OS (e.g. Android `PackageManager`).
    pub fn set_host_apps(&self, apps: Vec<(String, Option<String>)>) {
        let filtered: Vec<_> = apps
            .into_iter()
            .filter(|(pkg, _)| AppCatalog::validate_package(pkg).is_ok())
            .collect();
        self.host_apps.store(Arc::new(filtered));
    }
    pub async fn pair_wireless(
        &self,
        pair_addr: &str,
        code: &str,
        connect_addr: Option<&str>,
    ) -> Result<Value> {
        let paired = self.adb.pair(pair_addr, code).await?;
        let mut connected = None;
        if let Some(addr) = connect_addr.map(str::trim).filter(|s| !s.is_empty()) {
            connected = Some(self.adb.connect(addr).await?);
        }
        let devices = self.devices().await.unwrap_or_default();
        Ok(json!({
            "ok": true,
            "paired": paired,
            "connected": connected,
            "devices": devices,
        }))
    }
    pub async fn connect_device(&self, addr: &str) -> Result<Value> {
        let message = self.adb.connect(addr.trim()).await?;
        let devices = self.devices().await.unwrap_or_default();
        Ok(json!({
            "ok": true,
            "connected": message,
            "devices": devices,
        }))
    }
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }
    pub fn list(&self) -> Vec<Value> {
        let mut lanes: Vec<_> = self.lanes.iter().map(|v| v.value().clone()).collect();
        lanes.sort_by_key(|l| l.id.to_string());
        lanes.iter().map(|lane| lane.snapshot()).collect()
    }
    pub async fn devices(&self) -> Result<Vec<String>> {
        self.adb.devices().await
    }

    pub async fn apps(&self, filter_device: Option<&str>) -> Result<Vec<InstalledApp>> {
        let serials: Vec<String> = match filter_device {
            Some(serial) => vec![serial.to_owned()],
            None => self.adb.devices().await.unwrap_or_default(),
        };
        let queries = serials.iter().map(|serial| async move {
            let list = self.adb.installed_apps(serial).await.unwrap_or_default();
            (serial.clone(), list)
        });
        let mut merged = BTreeMap::<String, InstalledApp>::new();
        for (serial, list) in join_all(queries).await {
            for (pkg, label) in list {
                let info = AppCatalog::describe(&pkg, label.as_deref());
                let entry = merged
                    .entry(info.package.clone())
                    .or_insert_with(|| info.clone());
                if label.is_some() && entry.category == "app" {
                    entry.label_zh = info.label_zh;
                    entry.label_en = info.label_en;
                }
                if !entry.devices.contains(&serial) {
                    entry.devices.push(serial.clone());
                }
            }
        }
        let injected = self.host_apps.load();
        if !injected.is_empty() && filter_device.is_none() {
            for (pkg, label) in injected.iter() {
                let info = AppCatalog::describe(pkg, label.as_deref());
                let entry = merged
                    .entry(info.package.clone())
                    .or_insert_with(|| info.clone());
                if label.is_some() && entry.category == "app" {
                    entry.label_zh = info.label_zh;
                    entry.label_en = info.label_en;
                }
                for serial in &serials {
                    if !entry.devices.contains(serial) {
                        entry.devices.push(serial.clone());
                    }
                }
            }
        }
        Ok(merged.into_values().collect())
    }
    pub fn lane(&self, id: &LaneId) -> Result<Arc<ManagedLane>> {
        self.lanes
            .get(id)
            .map(|r| r.clone())
            .with_context(|| format!("unknown lane {id}"))
    }
    pub async fn spawn(self: &Arc<Self>, spec: LaneSpec) -> Result<Arc<ManagedLane>> {
        spec.validate()?;
        let mut n = 0;
        let lane = loop {
            ensure!(!self.shutdown.is_cancelled(), "fleet shutting down");
            let id = LaneId::new(
                &spec.device,
                spec.slot.clone().unwrap_or_else(|| format!("vd{n}")),
            )?;
            match self.lanes.entry(id.clone()) {
                Entry::Occupied(_) => {
                    ensure!(spec.slot.is_none(), "lane {id} already active");
                    n += 1;
                }
                Entry::Vacant(entry) => {
                    let lane = Arc::new(ManagedLane {
                        id,
                        runner: OnceLock::new(),
                        cancel: self.shutdown.child_token(),
                        done: watch::channel(None).0,
                    });
                    entry.insert(lane.clone());
                    break lane;
                }
            }
        };
        // The supervisor owns cleanup even if a caller disconnects mid-boot.
        let (tx, rx) = tokio::sync::oneshot::channel();
        let fleet = self.clone();
        let current = lane.clone();
        tokio::spawn(async move {
            let result = async {
                let runner = tokio::select! {
                    result=fleet.launch(&current.id,spec)=>result?,
                    _=current.cancel.cancelled()=>return Ok(())
                };
                let _ = current.runner.set(runner);
                let _ = tx.send(());
                let runner = current.runner()?;
                tokio::select! {
                    result=runner.wait()=>result,
                    _=current.cancel.cancelled()=>runner.stop().await
                }
            }
            .await;
            fleet.lanes.remove(&current.id);
            current
                .done
                .send_replace(Some(result.map_err(|e| format!("{e:#}"))));
        });
        if rx.await.is_err() {
            lane.wait().await?;
            anyhow::bail!("lane cancelled during startup")
        }
        Ok(lane)
    }

    async fn launch(&self, id: &LaneId, spec: LaneSpec) -> Result<LaneRunner> {
        let mut config = self.config.clone();
        let gate = self
            .setup
            .entry(id.serial().to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(2)))
            .clone();
        if let Some(store) = &self.auth {
            let auth = store.credentials().await?;
            config.access_token = auth.access_token;
            config.account_id = auth.account_id;
            let _permit = gate.acquire().await?;
            config.brand = self.adb.brand(id.serial()).await.ok();
        }
        config.serial = id.serial().into();
        config.virtual_display = id.display_id().is_none();
        config.display_size = spec.vd.width.zip(spec.vd.height);
        config.initial_app = spec.app.or_else(|| spec.vd.initial_app.clone());
        config.task = spec.task;
        config.once = spec.once;
        config.max_duration = spec.max_duration.map(Duration::from_secs);
        let options = ScrcpyOptions {
            display: config.virtual_display.then_some(spec.vd),
            audio: spec.audio || spec.mic,
            mic: spec.mic,
            ..Default::default()
        };
        let connect = self.connector.clone();
        let id = id.clone();
        LaneRunner::start(
            move || {
                let (gate, connect, id, options) =
                    (gate.clone(), connect.clone(), id.clone(), options.clone());
                async move {
                    let _permit = gate.acquire().await?;
                    connect(id, options).await
                }
            },
            config,
        )
        .await
    }

    pub async fn dispatch(self: &Arc<Self>, manifest: Manifest, wait: bool) -> Result<Value> {
        let tasks = manifest
            .normalize()?
            .into_iter()
            .map(|(id, spec)| async move {
                match self.spawn(spec).await {
                    Ok(lane) => {
                        let mut value = lane.snapshot();
                        if wait {
                            let result = lane.wait().await;
                            value = lane.snapshot();
                            if let Err(error) = result {
                                value["error"] = json!(error.to_string())
                            }
                        }
                        value
                    }
                    Err(e) => json!({"id":id,"error":format!("{e:#}")}),
                }
            });
        let lanes = join_all(tasks).await;
        let failed = lanes.iter().filter(|l| l.get("error").is_some()).count();
        Ok(json!({"lanes":lanes,"failed":failed}))
    }
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        let lanes: Vec<_> = self.lanes.iter().map(|e| e.clone()).collect();
        join_all(lanes.iter().map(|lane| lane.wait())).await;
        self.adb.wait_for_cleanup().await;
    }

    pub async fn browse(self: &Arc<Self>, req: BrowseRequest) -> Result<Value> {
        let started = Instant::now();
        let topic = req.topic.trim().to_owned();
        ensure!(!topic.is_empty(), "missing browse topic");
        let vd: VirtualDisplaySpec = req
            .virtual_display
            .as_deref()
            .unwrap_or("1080x2400/420")
            .parse()?;
        let wait_ms = req.wait_ms.unwrap_or(45_000).clamp(500, 180_000);
        let max_items = req.max_items_per_lane.unwrap_or(4).clamp(1, 8);
        let raw_targets = req.normalized_targets()?;
        ensure!(
            (1..=16).contains(&raw_targets.len()),
            "expected between 1 and 16 virtual screen targets"
        );

        let installed = self.apps(None).await.unwrap_or_default();
        let online = self.devices().await.unwrap_or_default();
        let mut planned = Vec::with_capacity(raw_targets.len());
        for (index, target) in raw_targets.into_iter().enumerate() {
            let pkg = AppCatalog::resolve_installed(&target.app, None, &installed)?;
            let clean_pkg = pkg.strip_prefix('+').unwrap_or(&pkg).to_owned();
            let meta = installed
                .iter()
                .find(|a| a.package.eq_ignore_ascii_case(&clean_pkg))
                .cloned()
                .unwrap_or_else(|| AppCatalog::describe(&clean_pkg, None));
            let device = if let Some(explicit) = target.device.filter(|s| !s.trim().is_empty()) {
                explicit
            } else if !meta.devices.is_empty() {
                meta.devices[index % meta.devices.len()].clone()
            } else {
                ensure!(!online.is_empty(), "no online Android device available");
                online[index % online.len()].clone()
            };
            let task = format!(
                "Read only inside {} ({}). Topic: {}. Focus angle: {}. Search or browse the signed-in feed and summarize up to {} relevant items with title, author, metrics, summary, and caution. Never send messages, publish posts, purchase, or modify account state.",
                meta.label_zh, meta.package, topic, target.angle, max_items
            );
            let spec = LaneSpec {
                device,
                slot: None,
                vd: vd.clone(),
                app: Some(pkg),
                task: Some(task),
                once: true,
                max_duration: Some((wait_ms / 1000).max(5)),
                audio: false,
                mic: false,
            };
            planned.push((index, target.angle, meta, spec));
        }

        let use_agy = match &self.auth {
            Some(store) => store
                .credentials()
                .await
                .map(|c| c.is_agy())
                .unwrap_or(false),
            None => false,
        };
        let vd_label = vd.to_string();
        if use_agy {
            let tasks = planned.into_iter().map(|(index, angle, meta, spec)| {
                let fleet = self.clone();
                let topic = topic.clone();
                let vd_text = if vd_label.is_empty() {
                    "default".to_owned()
                } else {
                    vd_label.clone()
                };
                async move {
                    agy::browse_lane_agy(
                        fleet, index, angle, meta, spec, topic, vd_text, max_items, wait_ms,
                    )
                    .await
                }
            });
            let lanes = join_all(tasks).await;
            return Ok(json!({
                "request_id": req.request_id,
                "topic": topic,
                "virtual_screens": lanes.len(),
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "lanes": lanes,
            }));
        }
        let tasks = planned.into_iter().map(|(index, angle, meta, spec)| {
            let fleet = self.clone();
            let vd_text = if vd_label.is_empty() {
                "default".to_owned()
            } else {
                vd_label.clone()
            };
            async move {
                match fleet.spawn(spec).await {
                    Ok(lane) => {
                        let wait_res = timeout(Duration::from_millis(wait_ms), lane.wait()).await;
                        let telemetry = lane.runner().ok().map(|r| r.telemetry());
                        if wait_res.is_err() {
                            let _ = lane.stop().await;
                        }
                        let (commands, summary, items) = match telemetry {
                            Some(t) => (
                                t.commands,
                                t.summary.clone().unwrap_or_default(),
                                t.items
                                    .iter()
                                    .take(max_items)
                                    .cloned()
                                    .collect::<Vec<Value>>(),
                            ),
                            None => (0, String::new(), Vec::new()),
                        };
                        let status = match wait_res {
                            Ok(Ok(())) => "succeeded",
                            Ok(Err(_)) if !items.is_empty() || !summary.is_empty() => "succeeded",
                            Err(_) => "timed_out",
                            Ok(Err(_)) => "failed",
                        };
                        json!({
                            "id": lane.id,
                            "slot": format!("vd-{index}"),
                            "app": meta.slug,
                            "package": meta.package,
                            "app_zh": meta.label_zh,
                            "app_en": meta.label_en,
                            "angle": angle,
                            "virtual_display": vd_text,
                            "status": status,
                            "actions_executed": commands,
                            "summary": summary,
                            "items": items,
                        })
                    }
                    Err(err) => json!({
                        "slot": format!("vd-{index}"),
                        "app": meta.slug,
                        "package": meta.package,
                        "app_zh": meta.label_zh,
                        "app_en": meta.label_en,
                        "angle": angle,
                        "virtual_display": vd_text,
                        "status": "failed",
                        "actions_executed": 0,
                        "summary": "",
                        "items": [],
                        "error": format!("{err:#}"),
                    }),
                }
            }
        });
        let lanes = join_all(tasks).await;
        Ok(json!({
            "request_id": req.request_id,
            "topic": topic,
            "virtual_screens": lanes.len(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "lanes": lanes,
        }))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrowseTarget {
    pub app: String,
    pub angle: String,
    #[serde(default)]
    pub device: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BrowseRequest {
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub package: Option<String>,
    pub topic: String,
    #[serde(default)]
    pub angles: Vec<String>,
    #[serde(default)]
    pub targets: Vec<BrowseTarget>,
    #[serde(default)]
    pub device: Option<String>,
    #[serde(default)]
    pub virtual_display: Option<String>,
    #[serde(default)]
    pub max_items_per_lane: Option<usize>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

impl BrowseRequest {
    fn normalized_targets(&self) -> Result<Vec<BrowseTarget>> {
        if !self.targets.is_empty() {
            for t in &self.targets {
                ensure!(
                    !t.app.trim().is_empty() && !t.angle.trim().is_empty(),
                    "target requires non-empty app and angle"
                );
            }
            return Ok(self
                .targets
                .iter()
                .map(|t| BrowseTarget {
                    app: t.app.trim().to_owned(),
                    angle: t.angle.trim().to_owned(),
                    device: t.device.clone().or_else(|| self.device.clone()),
                })
                .collect());
        }
        let app = self
            .package
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(self.app.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("specify app or targets")?;
        let angles = if self.angles.is_empty() {
            vec![self.topic.trim().to_owned()]
        } else {
            self.angles
                .iter()
                .map(|a| a.trim().to_owned())
                .filter(|a| !a.is_empty())
                .collect()
        };
        ensure!(!angles.is_empty(), "expected at least one browsing angle");
        Ok(angles
            .into_iter()
            .map(|angle| BrowseTarget {
                app: app.to_owned(),
                angle,
                device: self.device.clone(),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reserve_explicit_slots() {
        let m: Manifest = serde_json::from_value(json!({"lanes":[
            {"device":"A","vd":"720x1280/320"},
            {"device":"B"},
            {"device":"A","slot":"vd0"}
        ]}))
        .unwrap();
        let ids: Vec<_> = m
            .normalize()
            .unwrap()
            .into_iter()
            .map(|(id, _)| id.to_string())
            .collect();
        assert_eq!(ids, ["A#vd1", "B#vd0", "A#vd0"]);
    }
    #[test]
    fn reject_duplicate_slots() {
        let m: Manifest = serde_json::from_value(
            json!({"lanes":[{"device":"A","slot":"vd0"},{"device":"A","slot":"vd0"}]}),
        )
        .unwrap();
        assert!(m.normalize().is_err());
    }

    #[tokio::test]
    async fn agy_multimodal_virtual_display_browse_executes_controls_and_returns_items()
    -> Result<()> {
        use axum::{Router, extract::State as AxumState, response::IntoResponse, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::{io::AsyncWriteExt, net::TcpListener};

        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        tokio::fs::create_dir_all(&dir).await?;
        let auth_path = dir.join("agy-auth.json");
        tokio::fs::write(
            &auth_path,
            json!({
                "provider": "agy",
                "access_token": "agy-test-token",
                "account_id": "agy-test-proj",
                "model": "gemini-3-flash",
                "exp": 4_102_444_800u64
            })
            .to_string(),
        )
        .await?;
        let auth = AuthStore::new(Some(auth_path))?;

        let turns = Arc::new(AtomicUsize::new(0));
        let turns_clone = turns.clone();
        let agy_app = Router::new()
            .route(
                "/v1internal:streamGenerateContent",
                post(
                    move |AxumState(counter): AxumState<Arc<AtomicUsize>>,
                          axum::Json(body): axum::Json<Value>| async move {
                        let turn = counter.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(body["project"], "agy-test-proj");
                        assert_eq!(body["model"], "gemini-3-flash");
                        let sse = if turn == 0 {
                            let chunk = json!({
                                "response": {
                                    "candidates": [{
                                        "content": {
                                            "role": "model",
                                            "parts": [
                                                {"thought": true, "text": "inspecting virtual screen"},
                                                {
                                                    "functionCall": {
                                                        "name": "tap",
                                                        "args": {"x": 540, "y": 180}
                                                    },
                                                    "thoughtSignature": "sig-turn-0"
                                                }
                                            ]
                                        }
                                    }]
                                }
                            });
                            format!("data: {chunk}\n\n")
                        } else {
                            let model_turn = &body["request"]["contents"][1];
                            assert_eq!(
                                model_turn["parts"][0]["thoughtSignature"],
                                "sig-turn-0"
                            );
                            let chunk = json!({
                                "response": {
                                    "candidates": [{
                                        "content": {
                                            "role": "model",
                                            "parts": [{
                                                "functionCall": {
                                                    "name": "complete_browse",
                                                    "args": {
                                                        "summary": "小红书虚拟屏已刷完露营椅实测",
                                                        "items": [{
                                                            "title": "轻量化月亮椅对比",
                                                            "author": "山野记",
                                                            "metrics": "3.2k 赞",
                                                            "summary": "铝合金支架更稳，收纳仅 900g",
                                                            "caution": "注意泥地防陷脚套"
                                                        }]
                                                    }
                                                }
                                            }]
                                        }
                                    }]
                                }
                            });
                            format!("data: {chunk}\n\n")
                        };
                        ([("content-type", "text/event-stream")], sse).into_response()
                    },
                ),
            )
            .with_state(turns_clone);
        let agy_listener = TcpListener::bind("127.0.0.1:0").await?;
        let agy_base = format!("http://{}", agy_listener.local_addr()?);
        let agy_srv = tokio::spawn(async move {
            let _ = axum::serve(agy_listener, agy_app).await;
        });

        let control_bytes = Arc::new(tokio::sync::Mutex::new(Vec::<u8>::new()));
        let control_sink = control_bytes.clone();
        let adb = AdbClient::with_options("adb-nonexistent".into(), dir.clone(), true);
        let fleet = Arc::new(FleetOrchestrator {
            adb,
            host_apps: ArcSwap::from_pointee(vec![(
                "com.xingin.xhs".to_owned(),
                Some("小红书".to_owned()),
            )]),
            auth: Some(auth),
            config: LaneConfig::default(),
            connector: Arc::new(move |_id, _opts| {
                let sink = control_sink.clone();
                Box::pin(async move {
                    let listener = TcpListener::bind("127.0.0.1:0").await?;
                    let port = listener.local_addr()?.port();
                    tokio::spawn(async move {
                        let (mut video, _) = listener.accept().await.unwrap();
                        let _ = video.write_all(&[0u8]).await;
                        let (mut ctrl, _) = listener.accept().await.unwrap();
                        let _ = video.write_all(&[0u8; 64]).await;
                        let _ = video.write_all(b"h264").await;
                        let mut buf = [0u8; 256];
                        while let Ok(n) = tokio::io::AsyncReadExt::read(&mut ctrl, &mut buf).await {
                            if n == 0 {
                                break;
                            }
                            sink.lock().await.extend_from_slice(&buf[..n]);
                        }
                    });
                    ScrcpySession::connect(port, false).await
                })
            }),
            lanes: DashMap::new(),
            setup: DashMap::new(),
            shutdown: CancellationToken::new(),
        });

        // Scope env overrides for this test.
        unsafe {
            std::env::set_var("MULTIDRIVE_AGY_BASE_URL", &agy_base);
            std::env::set_var("MULTIDRIVE_AGY_STEP_DELAY_MS", "5");
        }
        let res = fleet
            .browse(BrowseRequest {
                request_id: Some("req-agy-1".into()),
                app: Some("小红书".into()),
                topic: "露营椅推荐".into(),
                angles: vec!["真实测评".into()],
                device: Some("127.0.0.1:5555".into()),
                max_items_per_lane: Some(4),
                wait_ms: Some(10_000),
                ..Default::default()
            })
            .await?;
        unsafe {
            std::env::remove_var("MULTIDRIVE_AGY_BASE_URL");
            std::env::remove_var("MULTIDRIVE_AGY_STEP_DELAY_MS");
        }
        agy_srv.abort();

        assert_eq!(turns.load(Ordering::SeqCst), 2);
        assert_eq!(res["virtual_screens"], 1);
        let lane = &res["lanes"][0];
        assert_eq!(lane["status"], "succeeded");
        assert_eq!(lane["package"], "com.xingin.xhs");
        assert_eq!(lane["actions_executed"], 1);
        assert_eq!(lane["summary"], "小红书虚拟屏已刷完露营椅实测");
        assert_eq!(lane["items"][0]["title"], "轻量化月亮椅对比");
        let sent = control_bytes.lock().await;
        assert!(
            sent.starts_with(b"\x10\x0f+com.xingin.xhs"),
            "expected start_app(+com.xingin.xhs) control packet"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }
}
