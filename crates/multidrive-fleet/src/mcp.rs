//! Newline-delimited JSON-RPC. Only the writer task owns stdout.
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn tools() -> Value {
    let mut result = Vec::new();
    let mut add = |name: &str, description: &str, params: &[(&str, &str)]| {
        let mut properties = json!({});
        let mut required = Vec::new();
        for &(key, kind) in params {
            let field = key.trim_end_matches('?');
            if field == key {
                required.push(field)
            }
            properties[field] = match kind {
                "array" => {
                    json!({"type":"array","items":{"type":"object","properties":{"device":{"type":"string"},"vd":{"type":"string"},"task":{"type":"string"},"app":{"type":"string"}},"required":["device"]}})
                }
                "strings" => json!({"type":"array","items":{"type":"string"}}),
                "targets" => {
                    json!({"type":"array","items":{"type":"object","properties":{"app":{"type":"string"},"angle":{"type":"string"},"device":{"type":"string"}},"required":["app","angle"]}})
                }
                "integer" => json!({"type":"integer","minimum":0,"maximum":65535}),
                _ => json!({"type":kind}),
            };
        }
        result.push(json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}))
    };
    let id = ("id", "string");
    let x = ("x", "integer");
    let y = ("y", "integer");
    add("list_devices", "List online ADB serials", &[]);
    add(
        "list_apps",
        "List installed and signed-in launchable apps discovered across connected Android phones",
        &[("device?", "string")],
    );
    add(
        "browse_apps",
        "Fan out isolated Android virtual displays across one or multiple signed-in phone apps in parallel and return structured findings",
        &[
            ("topic", "string"),
            ("app?", "string"),
            ("angles?", "strings"),
            ("targets?", "targets"),
            ("device?", "string"),
            ("virtual_display?", "string"),
            ("wait_ms?", "integer"),
        ],
    );
    add(
        "spawn_virtual_lane",
        "Create an isolated display. vd accepts WxH/dpi, slot accepts vdN.",
        &[
            ("device", "string"),
            ("slot?", "string"),
            ("vd?", "string"),
            ("app?", "string"),
            ("task?", "string"),
            ("once?", "boolean"),
        ],
    );
    add(
        "dispatch_fleet",
        "Start an array of lane specifications in parallel",
        &[("lanes", "array")],
    );
    add("list_lanes", "Read active lane IDs and telemetry", &[]);
    add(
        "instruct_lane",
        "Submit a text instruction to serial#slot",
        &[id, ("text", "string")],
    );
    add("lane_tap", "Tap at x,y in video coordinates", &[id, x, y]);
    add(
        "lane_swipe",
        "Swipe from x,y to x2,y2",
        &[
            id,
            x,
            y,
            ("x2", "integer"),
            ("y2", "integer"),
            ("duration_ms?", "integer"),
        ],
    );
    add(
        "lane_start_app",
        "Launch a package or app alias in this lane",
        &[id, ("app", "string")],
    );
    add(
        "lane_resize",
        "Resize a virtual display",
        &[id, ("width", "integer"), ("height", "integer")],
    );
    add(
        "stop_lane",
        "Stop one lane and release its resources",
        &[id],
    );
    json!({"tools":result})
}

pub(super) async fn call(f: &Arc<FleetOrchestrator>, name: &str, args: Value) -> Result<Value> {
    match name {
        "list_devices" => Ok(json!(f.devices().await?)),
        "list_apps" => {
            let device = args.get("device").and_then(Value::as_str);
            Ok(json!({"apps": f.apps(device).await?}))
        }
        "browse_apps" => f.browse(serde_json::from_value(args)?).await,
        "list_lanes" => Ok(json!(f.list())),
        "dispatch_fleet" => f.dispatch(serde_json::from_value(args)?, false).await,
        "spawn_virtual_lane" => {
            let spec: LaneSpec = serde_json::from_value(args)?;
            ensure!(
                spec.slot.as_ref().is_none_or(|s| s.starts_with("vd")),
                "virtual slot required"
            );
            Ok(f.spawn(spec).await?.snapshot())
        }
        _ => {
            let string = |key: &str| {
                args[key]
                    .as_str()
                    .with_context(|| format!("expected string {key}"))
            };
            let number = |key: &str| {
                serde_json::from_value::<u16>(args[key].clone())
                    .with_context(|| format!("expected u16 {key}"))
            };
            let lane = f.lane(&string("id")?.parse()?)?;
            match name {
                "instruct_lane" => lane.runner()?.instruct(string("text")?).await?,
                "lane_start_app" => lane.runner()?.app(string("app")?).await?,
                "lane_resize" => {
                    lane.runner()?
                        .resize(number("width")?, number("height")?)
                        .await?
                }
                "lane_tap" => lane.runner()?.tap(number("x")?, number("y")?).await?,
                "lane_swipe" => {
                    lane.runner()?
                        .swipe(
                            number("x")?,
                            number("y")?,
                            number("x2")?,
                            number("y2")?,
                            args.get("duration_ms")
                                .map(|_| number("duration_ms"))
                                .transpose()?
                                .unwrap_or(300)
                                .into(),
                        )
                        .await?
                }
                "stop_lane" => lane.stop().await?,
                _ => anyhow::bail!("unknown tool"),
            }
            Ok(json!({"ok":true}))
        }
    }
}

pub async fn handle(f: &Arc<FleetOrchestrator>, request: Value) -> Option<Value> {
    let id = &request["id"];
    let error = |code, message: &str| {
        Some(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}))
    };
    if request["jsonrpc"] != "2.0" || !request["method"].is_string() {
        return error(-32600, "Invalid Request");
    }
    request.get("id")?;
    let result = match request["method"].as_str()? {
        "initialize" => {
            json!({"protocolVersion":"2024-11-05","serverInfo":{"name":"multidrive","version":env!("CARGO_PKG_VERSION")},"capabilities":{"tools":{}}})
        }
        "ping" => json!({}),
        "tools/list" => tools(),
        "tools/call" => {
            let params = &request["params"];
            let Some(name) = params["name"].as_str() else {
                return error(-32602, "Missing tool name");
            };
            match call(f, name, params["arguments"].clone()).await {
                Ok(v) => json!({"content":[{"type":"text","text":v.to_string()}]}),
                Err(e) => {
                    json!({"isError":true,"content":[{"type":"text","text":format!("{e:#}")}]})
                }
            }
        }
        _ => return error(-32601, "Method not found"),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

pub async fn serve(f: Arc<FleetOrchestrator>) -> Result<()> {
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    let mut output = tokio::io::stdout();
    let mut jobs = tokio::task::JoinSet::new();
    let mut eof = false;
    while !eof || !jobs.is_empty() {
        tokio::select! {
            line=input.next_line(),if !eof&&jobs.len()<64=>{
                if let Some(line)=line?{
                    let fleet=f.clone();
                    jobs.spawn(async move{
                        match serde_json::from_str(&line){
                            Ok(request)=>handle(&fleet,request).await,
                            Err(_)=>Some(json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}})),
                        }
                    });
                }else{eof=true;}
            }
            Some(result)=jobs.join_next(),if !jobs.is_empty()=>{
                if let Some(response)=result?{
                    output.write_all(format!("{response}\n").as_bytes()).await?;
                    output.flush().await?;
                }
            }
        }
    }
    Ok(())
}
