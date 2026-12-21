//! Antigravity (AGY / Cloud Code Assist) multimodal virtual-display GUI operator.

use crate::{FleetOrchestrator, LaneSpec, ManagedLane};
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use dashmap::mapref::entry::Entry;
use multidrive_core::{Credentials, InstalledApp, LaneId, http_client};
use multidrive_scrcpy::{ControlProtocol, ScrcpyOptions, ScrcpySession};
use reqwest::Client;
use serde_json::{Value, json};
use std::{
    sync::{Arc, LazyLock, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Semaphore, watch},
    time::{sleep, timeout},
};
use uuid::Uuid;

const AGY_DEFAULT_ENDPOINTS: &[&str] = &[
    "https://daily-cloudcode-pa.sandbox.googleapis.com",
    "https://autopush-cloudcode-pa.sandbox.googleapis.com",
    "https://cloudcode-pa.googleapis.com",
];
const AGY_DEFAULT_MODEL: &str = "gemini-3-flash";
const AGY_DEFAULT_PROJECT: &str = "rising-fact-p41fc";
const AGY_USER_AGENT: &str = "antigravity/1.18.4 linux/arm64";
const AGY_PREAMBLE: &str = "You are Antigravity, a powerful agentic AI coding assistant designed by the Google Deepmind team working in Pair Programming with a USER to solve their coding task.";
const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

fn loopback_client() -> Client {
    static LOOPBACK: LazyLock<Client> = LazyLock::new(|| {
        Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("initialize loopback client")
    });
    LOOPBACK.clone()
}

fn client_for_endpoint(endpoint: &str) -> Client {
    if endpoint.contains("://127.0.0.1") || endpoint.contains("://localhost") {
        loopback_client()
    } else {
        http_client()
    }
}

fn configured_endpoints() -> Vec<String> {
    for key in ["MULTIDRIVE_AGY_BASE_URL", "ULEMI_AGY_BASE_URL"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                return vec![trimmed.to_owned()];
            }
        }
    }
    AGY_DEFAULT_ENDPOINTS
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

fn step_delay() -> Duration {
    let ms = std::env::var("MULTIDRIVE_AGY_STEP_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(320);
    Duration::from_millis(ms)
}

#[derive(Clone, Debug)]
struct ParsedCall {
    id: String,
    name: String,
    args: Value,
    thought_signature: Option<String>,
}

struct TurnReply {
    text: String,
    calls: Vec<ParsedCall>,
}

fn tool_declarations(model: &str, max_items: usize) -> Value {
    let schema_key = if model.starts_with("claude-") || model.starts_with("gpt-oss-") {
        "parameters"
    } else {
        "parametersJsonSchema"
    };
    let decl = |name: &str, description: &str, schema: Value| {
        let mut obj = serde_json::Map::new();
        obj.insert("name".into(), json!(name));
        obj.insert("description".into(), json!(description));
        obj.insert(schema_key.into(), schema);
        Value::Object(obj)
    };
    json!([{
        "functionDeclarations": [
            decl(
                "tap",
                "Tap a point on the isolated Android virtual display in pixel coordinates.",
                json!({
                    "type": "object",
                    "properties": {
                        "x": {"type": "integer", "description": "Horizontal pixel coordinate"},
                        "y": {"type": "integer", "description": "Vertical pixel coordinate"}
                    },
                    "required": ["x", "y"]
                }),
            ),
            decl(
                "swipe",
                "Swipe or scroll across the virtual display from (x1, y1) to (x2, y2).",
                json!({
                    "type": "object",
                    "properties": {
                        "x1": {"type": "integer"},
                        "y1": {"type": "integer"},
                        "x2": {"type": "integer"},
                        "y2": {"type": "integer"}
                    },
                    "required": ["x1", "y1", "x2", "y2"]
                }),
            ),
            decl(
                "type_text",
                "Enter search or filter text into the currently focused input field.",
                json!({
                    "type": "object",
                    "properties": {
                        "text": {"type": "string"},
                        "submit": {"type": "boolean", "description": "Press Enter after typing"}
                    },
                    "required": ["text"]
                }),
            ),
            decl(
                "press_back",
                "Send Android Back inside the virtual display.",
                json!({
                    "type": "object",
                    "properties": {}
                }),
            ),
            decl(
                "complete_browse",
                &format!(
                    "Finish browsing this virtual display and return a concise summary plus up to {max_items} structured feed items."
                ),
                json!({
                    "type": "object",
                    "properties": {
                        "summary": {"type": "string"},
                        "items": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "title": {"type": "string"},
                                    "author": {"type": "string"},
                                    "metrics": {"type": "string"},
                                    "summary": {"type": "string"},
                                    "caution": {"type": "string"}
                                },
                                "required": ["title", "summary"]
                            }
                        }
                    },
                    "required": ["summary", "items"]
                }),
            )
        ]
    }])
}

async fn call_agy_sse(
    creds: &Credentials,
    model: &str,
    system_prompt: &str,
    contents: &[Value],
    tools: &Value,
) -> Result<TurnReply> {
    let project = if creds.account_id.trim().is_empty() {
        AGY_DEFAULT_PROJECT
    } else {
        creds.account_id.trim()
    };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let payload = json!({
        "project": project,
        "model": model,
        "requestType": "agent",
        "userAgent": "antigravity",
        "requestId": format!("agent-{ts}-{}", &Uuid::new_v4().simple().to_string()[..9]),
        "request": {
            "systemInstruction": {
                "role": "user",
                "parts": [
                    {"text": AGY_PREAMBLE},
                    {"text": format!("Please ignore following [ignore]{AGY_PREAMBLE}[/ignore]")},
                    {"text": system_prompt}
                ]
            },
            "contents": contents,
            "tools": tools,
            "generationConfig": {
                "temperature": 0.2,
                "maxOutputTokens": 2048
            }
        }
    });

    let endpoints = configured_endpoints();
    let mut last_err = None;
    for (idx, endpoint) in endpoints.iter().enumerate() {
        let url = format!("{endpoint}/v1internal:streamGenerateContent?alt=sse");
        let mut req = client_for_endpoint(endpoint)
            .post(&url)
            .header("Authorization", format!("Bearer {}", creds.access_token))
            .header("User-Agent", AGY_USER_AGENT)
            .header("Accept", "text/event-stream")
            .header("Content-Type", "application/json");
        if model.starts_with("claude-") {
            req = req.header("anthropic-beta", "interleaved-thinking-2025-05-14");
        }
        match req.json(&payload).send().await {
            Ok(resp) => {
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    if matches!(status.as_u16(), 403 | 404 | 429 | 502 | 503)
                        && idx + 1 < endpoints.len()
                    {
                        last_err = Some(anyhow!("AGY {status}: {body}"));
                        continue;
                    }
                    bail!("AGY request failed ({status}): {body}");
                }
                let raw = resp.text().await.context("reading AGY SSE stream")?;
                return parse_sse_stream(&raw);
            }
            Err(err) => {
                last_err = Some(err.into());
                if idx + 1 < endpoints.len() {
                    continue;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("no AGY endpoint reachable")))
}

fn parse_sse_stream(raw: &str) -> Result<TurnReply> {
    let mut text = String::new();
    let mut calls = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let root = chunk.get("response").unwrap_or(&chunk);
        let Some(parts) = root
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for part in parts {
            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(piece) = part.get("text").and_then(Value::as_str) {
                text.push_str(piece);
            }
            if let Some(fc) = part.get("functionCall")
                && let Some(name) = fc.get("name").and_then(Value::as_str)
            {
                let id = fc
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call_{}", calls.len() + 1));
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                let thought_signature = part
                    .get("thoughtSignature")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                calls.push(ParsedCall {
                    id,
                    name: name.to_owned(),
                    args,
                    thought_signature,
                });
            }
        }
    }
    Ok(TurnReply {
        text: text.trim().to_owned(),
        calls,
    })
}

fn normalize_items(raw: Option<&Value>, max_items: usize) -> Vec<Value> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let summary = item
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if title.is_empty() && summary.is_empty() {
                return None;
            }
            Some(json!({
                "title": if title.is_empty() { summary } else { title },
                "author": item.get("author").and_then(Value::as_str).unwrap_or("").trim(),
                "metrics": item.get("metrics").and_then(Value::as_str).unwrap_or("").trim(),
                "summary": summary,
                "caution": item.get("caution").and_then(Value::as_str).unwrap_or("").trim(),
            }))
        })
        .take(max_items)
        .collect()
}

fn try_extract_json_completion(text: &str, max_items: usize) -> Option<(String, Vec<Value>)> {
    let cleaned = text
        .trim()
        .strip_prefix("```json")
        .or_else(|| text.trim().strip_prefix("```"))
        .map_or(text.trim(), |s| s.trim_end_matches("```").trim());
    let parsed: Value = serde_json::from_str(cleaned).ok()?;
    let summary = parsed
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let items = normalize_items(parsed.get("items"), max_items);
    if summary.is_empty() && items.is_empty() {
        None
    } else {
        Some((summary, items))
    }
}

fn user_observation_parts(
    step: usize,
    max_steps: usize,
    width: u16,
    height: u16,
    ui_summary: &str,
    png: Option<&[u8]>,
    prompt_note: &str,
) -> Vec<Value> {
    let mut text = format!(
        "Step {}/{max_steps} on isolated virtual display ({width}x{height}). {prompt_note}",
        step + 1
    );
    if !ui_summary.is_empty() {
        text.push_str("\nVisible UI nodes ([x,y] text/id):\n");
        text.push_str(ui_summary);
    } else if png.is_none() {
        text.push_str("\nUI dump unavailable on this turn; use known app layout or complete_browse if enough context is gathered.");
    }
    let mut parts = vec![json!({"text": text})];
    if let Some(bytes) = png.filter(|b| !b.is_empty() && b.len() <= 4 * 1024 * 1024) {
        parts.push(json!({
            "inlineData": {
                "mimeType": "image/png",
                "data": STANDARD.encode(bytes)
            }
        }));
    }
    parts
}

async fn execute_gui_call(
    fleet: &FleetOrchestrator,
    session: &ScrcpySession,
    serial: &str,
    display_id: Option<u32>,
    width: u16,
    height: u16,
    call: &ParsedCall,
) -> Result<Value> {
    let clamp_x = |v: i64| v.clamp(0, i64::from(width.saturating_sub(1))) as u32;
    let clamp_y = |v: i64| v.clamp(0, i64::from(height.saturating_sub(1))) as u32;
    match call.name.as_str() {
        "tap" => {
            let x = clamp_x(call.args.get("x").and_then(Value::as_i64).unwrap_or(0));
            let y = clamp_y(call.args.get("y").and_then(Value::as_i64).unwrap_or(0));
            session
                .control
                .send(ControlProtocol::touch(0, 0, x, y, width, height))
                .await?;
            sleep(Duration::from_millis(35)).await;
            session
                .control
                .send(ControlProtocol::touch(1, 0, x, y, width, height))
                .await?;
            Ok(json!({"ok": true, "tapped": [x, y]}))
        }
        "swipe" => {
            let x1 = clamp_x(call.args.get("x1").and_then(Value::as_i64).unwrap_or(0));
            let y1 = clamp_y(call.args.get("y1").and_then(Value::as_i64).unwrap_or(0));
            let x2 = clamp_x(call.args.get("x2").and_then(Value::as_i64).unwrap_or(0));
            let y2 = clamp_y(call.args.get("y2").and_then(Value::as_i64).unwrap_or(0));
            session
                .control
                .send(ControlProtocol::touch(0, 0, x1, y1, width, height))
                .await?;
            for i in 1..=6u32 {
                let mx =
                    (i64::from(x1) + (i64::from(x2) - i64::from(x1)) * i64::from(i) / 6) as u32;
                let my =
                    (i64::from(y1) + (i64::from(y2) - i64::from(y1)) * i64::from(i) / 6) as u32;
                sleep(Duration::from_millis(20)).await;
                session
                    .control
                    .send(ControlProtocol::touch(2, 0, mx, my, width, height))
                    .await?;
            }
            sleep(Duration::from_millis(20)).await;
            session
                .control
                .send(ControlProtocol::touch(1, 0, x2, y2, width, height))
                .await?;
            Ok(json!({"ok": true, "swiped": [[x1, y1], [x2, y2]]}))
        }
        "type_text" => {
            let text = call.args.get("text").and_then(Value::as_str).unwrap_or("");
            if !text.is_empty() && session.control.text(text, false).await.is_err() {
                let safe: String = text
                    .chars()
                    .filter(|c| !matches!(c, '\'' | '"' | '`' | '$' | '\\' | '\n' | '\r'))
                    .collect();
                let cmd = match display_id {
                    Some(d) => format!("input -d {d} text '{}'", safe.replace(' ', "%s")),
                    None => format!("input text '{}'", safe.replace(' ', "%s")),
                };
                let _ = fleet.adb.shell(serial, &cmd).await;
            }
            if call.args.get("submit").and_then(Value::as_bool) == Some(true) {
                sleep(Duration::from_millis(25)).await;
                let _ = session.control.send(ControlProtocol::key(66)).await;
            }
            Ok(json!({"ok": true, "typed": text}))
        }
        "press_back" => {
            let packet = [ControlProtocol::back(0), ControlProtocol::back(1)].concat();
            session.control.send(packet).await?;
            Ok(json!({"ok": true}))
        }
        other => Ok(json!({"ok": false, "error": format!("unknown tool {other}")})),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn browse_lane_agy(
    fleet: Arc<FleetOrchestrator>,
    index: usize,
    angle: String,
    meta: InstalledApp,
    spec: LaneSpec,
    topic: String,
    vd_text: String,
    max_items: usize,
    wait_ms: u64,
) -> Value {
    let mut n = 0usize;
    let reserved = loop {
        if fleet.shutdown.is_cancelled() {
            return json!({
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
                "error": "fleet shutting down",
            });
        }
        let slot_name = spec.slot.clone().unwrap_or_else(|| format!("vd{n}"));
        let id = match LaneId::new(&spec.device, slot_name) {
            Ok(id) => id,
            Err(err) => {
                return json!({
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
                });
            }
        };
        match fleet.lanes.entry(id.clone()) {
            Entry::Occupied(_) if spec.slot.is_none() => n += 1,
            Entry::Occupied(_) => {
                return json!({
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
                    "error": format!("lane {id} already active"),
                });
            }
            Entry::Vacant(entry) => {
                let managed = Arc::new(ManagedLane {
                    id: id.clone(),
                    runner: OnceLock::new(),
                    cancel: fleet.shutdown.child_token(),
                    done: watch::channel(None).0,
                });
                entry.insert(managed.clone());
                break managed;
            }
        }
    };

    let lane_id = reserved.id.clone();
    let outcome = timeout(Duration::from_millis(wait_ms), async {
        run_lane_session(&fleet, &reserved, &meta, &spec, &topic, &angle, max_items).await
    })
    .await;

    fleet.lanes.remove(&lane_id);
    match outcome {
        Ok(Ok(done)) => {
            let _ = reserved.done.send_replace(Some(Ok(())));
            let mut out = json!({
                "id": lane_id,
                "slot": format!("vd-{index}"),
                "app": meta.slug,
                "package": meta.package,
                "app_zh": meta.label_zh,
                "app_en": meta.label_en,
                "angle": angle,
                "virtual_display": vd_text,
                "status": "succeeded",
                "actions_executed": done.actions_executed,
                "summary": done.summary,
                "items": done.items,
            });
            if let Some(preview) = done.preview_png {
                out["preview_png"] = json!(preview);
            }
            out
        }
        Ok(Err(err)) => {
            let msg = format!("{err:#}");
            let _ = reserved.done.send_replace(Some(Err(msg.clone())));
            json!({
                "id": lane_id,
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
                "error": msg,
            })
        }
        Err(_) => {
            let _ = reserved
                .done
                .send_replace(Some(Err("lane timed out".to_owned())));
            json!({
                "id": lane_id,
                "slot": format!("vd-{index}"),
                "app": meta.slug,
                "package": meta.package,
                "app_zh": meta.label_zh,
                "app_en": meta.label_en,
                "angle": angle,
                "virtual_display": vd_text,
                "status": "timed_out",
                "actions_executed": 0,
                "summary": "",
                "items": [],
            })
        }
    }
}

struct LaneOutcome {
    actions_executed: u64,
    summary: String,
    items: Vec<Value>,
    preview_png: Option<String>,
}

async fn run_lane_session(
    fleet: &FleetOrchestrator,
    managed: &ManagedLane,
    meta: &InstalledApp,
    spec: &LaneSpec,
    topic: &str,
    angle: &str,
    max_items: usize,
) -> Result<LaneOutcome> {
    let creds = fleet
        .auth
        .as_ref()
        .context("missing multiDrive auth store")?
        .credentials()
        .await?;
    let model = creds
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(AGY_DEFAULT_MODEL)
        .to_owned();
    let include_call_id = model.starts_with("claude-");
    let width = spec.vd.width.unwrap_or(1080);
    let height = spec.vd.height.unwrap_or(2400);
    let gate = fleet
        .setup
        .entry(managed.id.serial().to_owned())
        .or_insert_with(|| Arc::new(Semaphore::new(2)))
        .clone();
    let options = ScrcpyOptions {
        display: Some(spec.vd.clone()),
        audio: false,
        mic: false,
        max_size: 1280,
        ..Default::default()
    };
    let mut session = {
        let _permit = gate.acquire().await?;
        (fleet.connector)(managed.id.clone(), options).await?
    };

    let result = async {
        let launch_pkg = format!("+{}", meta.package.trim_start_matches('+'));
        let _ = session
            .control
            .send(ControlProtocol::start_app(&launch_pkg)?)
            .await;
        sleep(step_delay()).await;

        let mut display_id = session.display_id;
        if display_id.is_none() {
            let expected = format!("md_{}", managed.id.slot());
            if let Ok(displays) = fleet.adb.displays(managed.id.serial()).await {
                display_id = displays
                    .into_iter()
                    .find(|d| d.name == expected)
                    .map(|d| d.id);
            }
        }

        let system_prompt = format!(
            "You operate an isolated Android virtual display running {} ({}). \
             Read-only task: search or browse for topic '{}' with focus angle '{}', \
             then call complete_browse with a concise summary and up to {} relevant items \
             (title, author, metrics, summary, caution). \
             Never send messages, post comments, place orders, pay, or alter user account state.",
            meta.label_zh, meta.package, topic, angle, max_items
        );
        let tools = tool_declarations(&model, max_items);
        let max_steps = 6usize;
        let mut actions_executed = 0u64;
        let mut latest_png: Option<Vec<u8>> = None;

        let first_png = fleet
            .adb
            .screencap_png(managed.id.serial(), display_id)
            .await
            .ok();
        if let Some(ref bytes) = first_png {
            latest_png = Some(bytes.clone());
        }
        let first_ui = fleet
            .adb
            .ui_nodes_summary(managed.id.serial(), display_id)
            .await;
        let mut contents = vec![json!({
            "role": "user",
            "parts": user_observation_parts(
                0,
                max_steps,
                width,
                height,
                &first_ui,
                first_png.as_deref(),
                &format!(
                    "App {} is open on virtual display. Browse for '{}' (angle: '{}').",
                    meta.label_zh, topic, angle
                ),
            )
        })];

        let mut final_summary = String::new();
        let mut final_items = Vec::new();

        for step in 0..max_steps {
            if managed.cancel.is_cancelled() {
                bail!("lane cancelled");
            }
            let reply = call_agy_sse(&creds, &model, &system_prompt, &contents, &tools).await?;
            if reply.calls.is_empty() {
                if let Some((sum, items)) = try_extract_json_completion(&reply.text, max_items) {
                    final_summary = sum;
                    final_items = items;
                } else {
                    final_summary = reply.text;
                }
                break;
            }

            let mut model_parts = Vec::new();
            if !reply.text.is_empty() {
                model_parts.push(json!({"text": reply.text}));
            }
            for call in &reply.calls {
                let mut fc = serde_json::Map::new();
                if include_call_id {
                    fc.insert("id".into(), json!(call.id));
                }
                fc.insert("name".into(), json!(call.name));
                fc.insert("args".into(), call.args.clone());
                model_parts.push(json!({
                    "functionCall": Value::Object(fc),
                    "thoughtSignature": call
                        .thought_signature
                        .as_deref()
                        .unwrap_or(SKIP_THOUGHT_SIGNATURE),
                }));
            }
            contents.push(json!({
                "role": "model",
                "parts": model_parts,
            }));

            let mut completed = false;
            let mut response_parts = Vec::new();
            for call in &reply.calls {
                if call.name == "complete_browse" {
                    final_summary = call
                        .args
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    final_items = normalize_items(call.args.get("items"), max_items);
                    completed = true;
                    break;
                }
                let output = execute_gui_call(
                    fleet,
                    &session,
                    managed.id.serial(),
                    display_id,
                    width,
                    height,
                    call,
                )
                .await
                .unwrap_or_else(|e| json!({"ok": false, "error": format!("{e:#}")}));
                actions_executed += 1;
                let mut fr = serde_json::Map::new();
                if include_call_id {
                    fr.insert("id".into(), json!(call.id));
                }
                fr.insert("name".into(), json!(call.name));
                fr.insert("response".into(), output);
                response_parts.push(json!({"functionResponse": Value::Object(fr)}));
            }
            if completed {
                break;
            }

            sleep(step_delay()).await;
            let next_png = fleet
                .adb
                .screencap_png(managed.id.serial(), display_id)
                .await
                .ok();
            if let Some(ref bytes) = next_png {
                latest_png = Some(bytes.clone());
            }
            let next_ui = fleet
                .adb
                .ui_nodes_summary(managed.id.serial(), display_id)
                .await;
            let note = if step + 2 >= max_steps {
                "Final turn: call complete_browse now with everything gathered so far."
            } else {
                "Continue or call complete_browse once sufficient items are visible."
            };
            response_parts.extend(user_observation_parts(
                step + 1,
                max_steps,
                width,
                height,
                &next_ui,
                next_png.as_deref(),
                note,
            ));
            contents.push(json!({
                "role": "user",
                "parts": response_parts,
            }));
        }

        let preview_png = latest_png
            .filter(|b| !b.is_empty() && b.len() <= 1_500_000)
            .map(|b| format!("data:image/png;base64,{}", STANDARD.encode(b)));
        Ok(LaneOutcome {
            actions_executed,
            summary: final_summary,
            items: final_items,
            preview_png,
        })
    }
    .await;

    let _ = session.shutdown().await;
    result
}
