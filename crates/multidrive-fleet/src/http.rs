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

pub fn router(fleet: Fleet) -> Router {
    Router::new()
        .route(
            "/healthz",
            get(async || Json(json!({"ok":true,"api":"/v1"}))),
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
