use super::*;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
type Fleet = Arc<FleetOrchestrator>;
type Reply = Result<Json<Value>, (StatusCode, Json<Value>)>;
fn reply(result: Result<Value>) -> Reply {
    result.map(Json).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":format!("{e:#}")})),
        )
    })
}

#[derive(Deserialize)]
struct PairInput {
    pair_addr: String,
    code: String,
    #[serde(default)]
    connect_addr: Option<String>,
}

#[derive(Deserialize)]
struct ConnectInput {
    addr: String,
}

#[derive(Deserialize)]
struct HostAppEntry {
    package: String,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Deserialize)]
struct HostAppsInput {
    apps: Vec<HostAppEntry>,
}

pub fn router(fleet: Fleet) -> Router {
    Router::new()
        .route(
            "/healthz",
            get(async |State(f): State<Fleet>| {
                Json(json!({
                    "ok": true,
                    "api": "/v1",
                    "transport": if f.adb().is_direct_mode() { "native-tcp" } else { "hybrid" },
                }))
            }),
        )
        .route(
            "/v1/devices",
            get(async |State(f): State<Fleet>| reply(f.devices().await.map(|d| json!(d)))),
        )
        .route(
            "/v1/apps",
            get(async |State(f): State<Fleet>| {
                reply(f.apps(None).await.map(|apps| json!({"apps": apps})))
            }),
        )
        .route(
            "/v1/pair",
            post(async |State(f): State<Fleet>, Json(req): Json<PairInput>| {
                reply(
                    f.pair_wireless(&req.pair_addr, &req.code, req.connect_addr.as_deref())
                        .await,
                )
            }),
        )
        .route(
            "/v1/connect",
            post(
                async |State(f): State<Fleet>, Json(req): Json<ConnectInput>| {
                    reply(f.connect_device(&req.addr).await)
                },
            ),
        )
        .route(
            "/v1/host-apps",
            post(
                async |State(f): State<Fleet>, Json(req): Json<HostAppsInput>| {
                    let entries: Vec<_> = req
                        .apps
                        .into_iter()
                        .map(|a| (a.package, a.label.filter(|s| !s.trim().is_empty())))
                        .collect();
                    let count = entries.len();
                    f.set_host_apps(entries);
                    Json(json!({"ok": true, "count": count}))
                },
            ),
        )
        .route(
            "/v1/lanes",
            get(async |State(f): State<Fleet>| Json(f.list())).post(
                async |State(f): State<Fleet>, Json(spec): Json<LaneSpec>| {
                    reply(f.spawn(spec).await.map(|l| l.snapshot()))
                },
            ),
        )
        .route(
            "/v1/fleet/dispatch",
            post(async |State(f): State<Fleet>, Json(m): Json<Manifest>| {
                reply(f.dispatch(m, false).await)
            }),
        )
        .route(
            "/v1/fleet/browse",
            post(
                async |State(f): State<Fleet>, Json(req): Json<BrowseRequest>| {
                    reply(f.browse(req).await)
                },
            ),
        )
        .route(
            "/v1/lanes/{id}/stop",
            post(async |State(f): State<Fleet>, Path(id): Path<LaneId>| {
                reply(mcp::call(&f, "stop_lane", json!({"id":id})).await)
            }),
        )
        .route("/v1/lanes/{id}/{action}", post(action))
        .route(
            "/v1/stop",
            post(async |State(f): State<Fleet>| {
                f.shutdown().await;
                Json(json!({"ok":true}))
            }),
        )
        .with_state(fleet)
}

async fn action(
    State(f): State<Fleet>,
    Path((id, action)): Path<(LaneId, String)>,
    Json(mut args): Json<Value>,
) -> Reply {
    let tool = match action.as_str() {
        "app" => "lane_start_app",
        "instruct" => "instruct_lane",
        "resize" => "lane_resize",
        _ => {
            return Err((
                StatusCode::NOT_FOUND,
                Json(json!({"error":"unknown action"})),
            ));
        }
    };
    let Some(obj) = args.as_object_mut() else {
        return reply(Err(anyhow!("expected JSON object")));
    };
    obj.insert("id".into(), json!(id));
    reply(mcp::call(&f, tool, args).await)
}
