mod support;
use bytes::BufMut;
use multidrive_fleet::{mcp, router};
use serde_json::{Value, json};
use std::{collections::HashSet, time::Duration};
use support::{Remote, setup};
use tokio::time::timeout;

fn batch(seq: u32, commands: Vec<Value>) -> Value {
    let mut updates =
        vec![json!({"op":"delta","command_id":"preview","command":{"type":"computer.home"}})];
    for (i, command) in commands.into_iter().enumerate() {
        updates.push(json!({"op":if i==1{""}else{"ready"},"command_id":format!("{seq}-{i}"),"command":command}));
    }
    json!({"type":"computer.commands","batch_seq":seq,"updates":updates})
}
async fn check(remote: &mut Remote, batch: &Value) -> Value {
    let reply = remote.receive().await;
    assert_eq!(reply["type"], "computer.command.results");
    assert!(reply.get("batch_seq").is_none());
    assert!(reply["event_id"].is_string());
    let results = reply["results"].as_array().unwrap();
    assert_eq!(
        results.len() + 1,
        batch["updates"].as_array().unwrap().len()
    );
    for (ack, update) in results
        .iter()
        .zip(batch["updates"].as_array().unwrap().iter().skip(1))
    {
        assert_eq!(ack["command_id"], update["command_id"]);
        assert_eq!(ack["status"], "succeeded", "{reply}");
        assert!(ack.get("timestamp_ms").is_none());
        assert!(ack["timestamp"].is_f64() && ack["timestamp"].as_f64().unwrap() > 1.7e12);
    }
    reply["results"].clone()
}
async fn drive(mut remote: Remote) -> usize {
    let prompt = remote.receive().await;
    assert_eq!(prompt["type"], "input.text.append");
    assert_eq!(prompt["source"], "typed");
    assert!(prompt["event_id"].as_str().unwrap().starts_with("event_"));
    uuid::Uuid::parse_str(prompt["submission_id"].as_str().unwrap()).unwrap();
    let n: usize = prompt["text"].as_str().unwrap().parse().unwrap();
    remote.wait_media(1 | 2 | 4 | 8).await;
    let first = batch(
        1,
        vec![
            json!({"type":"computer.launch_app","app":format!("org.test.lane{n}")}),
            json!({"type":"computer.click","x":10+n,"y":40+n}),
            json!({"type":"computer.scroll","x":100+n,"y":120,"delta_y":80}),
            json!({"type":"computer.text","text":format!("你好{n}")}),
            json!({"type":"computer.resize","width":960+n,"height":640+n}),
        ],
    );
    remote.send(&first).await;
    remote.send(&first).await;
    let results = check(&mut remote, &first).await;
    assert_eq!(results, check(&mut remote, &first).await);
    remote.wait_media(16 | 32).await;
    let last = batch(
        2,
        vec![
            json!({"type":"computer.click","x":50+n,"y":20+n}),
            json!({"type":"computer.stop"}),
        ],
    );
    remote.send(&last).await;
    check(&mut remote, &last).await;
    remote.pc.close().await.unwrap();
    n
}

fn touch(action: u8, x: usize, y: usize, large: bool) -> Vec<u8> {
    let mut bytes = vec![2, action];
    bytes.put_i64(-2);
    bytes.put_u32((x * if large { 3 } else { 2 }) as u32);
    bytes.put_u32((y * if large { 4 } else { 3 }) as u32);
    bytes.put_u16(if large { 960 } else { 640 });
    bytes.put_u16(if large { 640 } else { 480 });
    bytes.put_u16(if action == 1 { 0 } else { 65535 });
    bytes.put_u64(0);
    bytes
}

fn verify(n: usize, mut packets: Vec<Vec<u8>>) {
    assert!(packets.contains(&vec![17]));
    packets.retain(|p| p != &[17]);
    let app = format!("org.test.lane{n}");
    let mut launch = vec![16, app.len() as u8];
    launch.extend(app.as_bytes());
    let mut expected = vec![
        launch,
        touch(0, 10 + n, 40 + n, false),
        touch(1, 10 + n, 40 + n, false),
        touch(0, 100 + n, 120, false),
    ];
    for i in 1..=8 {
        expected.push(touch(2, 100 + n, 120 - i * 10, false))
    }
    expected.push(touch(1, 100 + n, 40, false));
    let mut paste = vec![9];
    paste.put_i64(1);
    paste.put_u8(1);
    let text = format!("你好{n}");
    paste.put_u32(text.len() as u32);
    paste.extend(text.as_bytes());
    expected.push(paste);
    let mut resize = vec![21];
    resize.put_u16((960 + n) as u16);
    resize.put_u16((640 + n) as u16);
    expected.push(resize);
    expected.push(touch(0, 50 + n, 20 + n, true));
    expected.push(touch(1, 50 + n, 20 + n, true));
    assert_eq!(packets, expected, "lane {n}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn parallel_virtual_displays() {
    timeout(Duration::from_secs(90), exercise_displays())
        .await
        .unwrap()
}

async fn exercise_displays() {
    let mut h = setup(32).await;
    let lanes: Vec<_> = (0..32)
        .map(|n| {
            json!({
                "device":format!("P{}",n/8),
                "task":n.to_string(),
                "once":true,
                "vd":"640x480/240"
            })
        })
        .collect();
    let summary = h
        .fleet
        .dispatch(
            serde_json::from_value(json!({"lanes":lanes})).unwrap(),
            false,
        )
        .await
        .unwrap();
    assert_eq!(summary["failed"], 0, "{summary}");
    let live = h.fleet.list();
    assert_eq!(live.len(), 32);
    let handles: Vec<_> = live
        .iter()
        .map(|l| {
            h.fleet
                .lane(&serde_json::from_value(l["id"].clone()).unwrap())
                .unwrap()
        })
        .collect();
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..32 {
        tasks.spawn(drive(h.remotes.recv().await.unwrap()));
    }
    let mut completed = HashSet::new();
    while let Some(n) = tasks.join_next().await {
        assert!(completed.insert(n.unwrap()));
    }
    assert_eq!(completed.len(), 32);
    for handle in handles {
        handle.wait().await.unwrap();
        let stats = handle.runner().unwrap().telemetry();
        assert_eq!(stats.commands, 7);
        assert_eq!(stats.reconnects, 0);
    }
    assert!(h.fleet.list().is_empty());
    for (n, packets) in h.packets.into_iter().enumerate() {
        verify(n, packets.await.unwrap())
    }
    h.server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_and_mcp_share_lanes() {
    timeout(Duration::from_secs(60), exercise_control_planes())
        .await
        .unwrap()
}

async fn exercise_control_planes() {
    let mut h = setup(2).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = router(h.fleet.clone());
    let api = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let request = |id, method: &str, params: Value| json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    let call = |id, name: &str, arguments: Value| {
        request(id, "tools/call", json!({"name":name,"arguments":arguments}))
    };
    let (dispatch, tools, spawn) = tokio::join!(
        client
            .post(format!("{base}/v1/fleet/dispatch"))
            .json(&json!({"lanes":[{"device":"P0","slot":"vd0"}]}))
            .send(),
        mcp::handle(&h.fleet, request(1, "tools/list", json!({}))),
        mcp::handle(
            &h.fleet,
            call(2, "spawn_virtual_lane", json!({"device":"P0","slot":"vd1"}))
        )
    );
    assert_eq!(
        dispatch.unwrap().json::<Value>().await.unwrap()["failed"],
        0
    );
    assert_eq!(
        tools.unwrap()["result"]["tools"].as_array().unwrap().len(),
        12
    );
    assert!(spawn.unwrap()["result"].get("isError").is_none());
    let mut peers = vec![];
    for _ in 0..2 {
        peers.push(h.remotes.recv().await.unwrap());
    }
    let (response, mcp_list) = tokio::join!(
        client.get(format!("{base}/v1/lanes")).send(),
        mcp::handle(&h.fleet, call(3, "list_lanes", json!({})))
    );
    assert_eq!(
        response.unwrap().json::<Vec<Value>>().await.unwrap().len(),
        2
    );
    assert!(mcp_list.unwrap().to_string().contains("P0#vd1"));
    client
        .post(format!("{base}/v1/lanes/P0%23vd0/stop"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(h.fleet.list().len(), 1);
    let app = mcp::handle(
        &h.fleet,
        call(4, "lane_start_app", json!({"id":"P0#vd1","app":"微信"})),
    )
    .await
    .unwrap();
    assert!(app["result"].get("isError").is_none());
    client
        .post(format!("{base}/v1/lanes/P0%23vd1/instruct"))
        .json(&json!({"text":"hello"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    h.fleet.shutdown().await;
    for (i, task) in h.packets.into_iter().enumerate() {
        let actual: Vec<_> = task
            .await
            .unwrap()
            .into_iter()
            .filter(|p| p[0] != 17)
            .collect();
        if i == 0 {
            assert!(actual.is_empty())
        } else {
            assert_eq!(actual, [b"\x10\x0ecom.tencent.mm".to_vec()])
        }
    }
    for peer in peers {
        peer.pc.close().await.unwrap()
    }
    api.abort();
    h.server.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signed_in_apps_discovery_and_multi_app_parallel_browse() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("md-apps-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let script = dir.join("adb-apps");
    tokio::fs::write(
        &script,
        r#"#!/bin/sh
if [ "$1" = "devices" ]; then
  printf "List of devices attached\nP0\tdevice\nP1\tdevice\n"
  exit 0
fi
if [ "$1" = "-s" ] && [ "$3" = "shell" ]; then
  if [ "$2" = "P0" ]; then
    printf " * 小红书  com.xingin.xhs\n * 大众点评  com.dianping.v1\n"
  else
    printf " * 私享会员社  com.custom.memberclub\npackage:com.xingin.xhs\n"
  fi
  exit 0
fi
exit 1
"#,
    )
    .await
    .unwrap();
    tokio::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .await
        .unwrap();
    let mut h = support::setup_with_adb(16, multidrive_scrcpy::AdbClient::new(script)).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = router(h.fleet.clone());
    let api = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let discovered: Value = client
        .get(format!("{base}/v1/apps"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let list = discovered["apps"].as_array().unwrap();
    assert_eq!(list.len(), 3, "{discovered}");
    assert!(
        list.iter().any(|a| {
            a["package"] == "com.custom.memberclub"
                && a["label_zh"] == "私享会员社"
                && a["devices"] == json!(["P1"])
        }),
        "{discovered}"
    );

    let browse_fut = tokio::spawn({
        let client = client.clone();
        let base = base.clone();
        async move {
            client
                .post(format!("{base}/v1/fleet/browse"))
                .json(&json!({
                    "request_id": "req-multi-app",
                    "topic": "徐汇安静办公点与会员福利",
                    "targets": [
                        {"app": "小红书", "angle": "插座与实测评价"},
                        {"app": "com.dianping.v1", "angle": "近期差评避坑"},
                        {"app": "私享会员社", "angle": "本周会员权益"}
                    ],
                    "virtual_display": "640x480/240",
                    "wait_ms": 15000
                }))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    });

    for _ in 0..3 {
        let mut remote = h.remotes.recv().await.unwrap();
        let prompt = remote.receive().await;
        let text = prompt["text"].as_str().unwrap().to_owned();
        remote
            .send(&json!({
                "type": "computer.summary",
                "summary": format!("已完成: {text}"),
                "items": [{
                    "title": "实测记录",
                    "author": "本地用户",
                    "metrics": "128 赞",
                    "summary": "座位宽敞，电源充足",
                    "caution": "周末下午需要排队"
                }]
            }))
            .await;
        let stop = batch(1, vec![json!({"type": "computer.stop"})]);
        remote.send(&stop).await;
        check(&mut remote, &stop).await;
        remote.pc.close().await.unwrap();
    }

    let report = browse_fut.await.unwrap();
    assert_eq!(report["virtual_screens"], 3, "{report}");
    let lanes = report["lanes"].as_array().unwrap();
    assert_eq!(lanes[0]["package"], "com.xingin.xhs");
    assert_eq!(lanes[1]["package"], "com.dianping.v1");
    assert_eq!(lanes[2]["package"], "com.custom.memberclub");
    assert_eq!(lanes[2]["app_zh"], "私享会员社");
    assert!(
        lanes
            .iter()
            .all(|l| l["status"] == "succeeded" && l["items"].as_array().unwrap().len() == 1)
    );
    assert!(h.fleet.list().is_empty());

    h.fleet.shutdown().await;
    api.abort();
    h.server.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
}
