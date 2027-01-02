# multiDrive

Run several Android tasks on one phone, or spread them across a fleet. Each **lane** gets its own Android VirtualDisplay, scrcpy server, H.264 stream, WebRTC connection to ChatGPT Skydive, and ordered input queue. The host sends encoded video directly to RTP without decoding or re-encoding it.

同一台手机可以同时运行多个虚拟屏幕。每个屏幕独立接收任务和触控指令，同一设备上的应用数据和剪贴板仍可能共享。

## Quick start

Install current stable Rust, a C toolchain, and Android platform tools. Enable USB debugging and authorize the computer on an Android device you control. Real sessions require an account with access to Skydive and a device that supports virtual displays and enough simultaneous H.264 encoders.

```sh
cargo install --locked --path crates/multidrive-cli
multidrive devices --displays
multidrive apps
multidrive doctor --prefetch
multidrive auth login
multidrive auth status
```

Try the layout without starting any sessions. With an explicit serial, this works offline.

```sh
multidrive run --device R5CT1234 --virtual-screens 2 \
  --vd-size 1080x2400/420 --app settings --task 'Find the Android version' --dry-run
```

With one authorized device, omit the serial. Put `task` last so a prompt can contain commas.

```sh
multidrive run --once --max-duration 180 \
  --lane 'vd=1080x2400/420,app=settings,task=Find the battery level' \
  --lane 'vd=720x1280/320,app=浏览器,task=打开 example.org 并读取标题'
```

Use `--device SERIAL` as a shared default or add `device=SERIAL` to individual lanes. `--once` finishes each lane after the peer sends `computer.stop`. Otherwise a lane stays open until its time limit, a failure, or Ctrl-C. Durations are in seconds. Add `--audio` for device output or `--mic` for microphone capture. The default sends silent Opus packets every 20 ms.

## How lanes work

```mermaid
flowchart LR
    Clients["CLI / HTTP / MCP"] --> Fleet["Fleet orchestrator"]
    Fleet --> Gate["Per-device ADB permits"]
    Gate --> A["Phone A / vd0"]
    Gate --> B["Phone A / vd1"]
    Gate --> C["Phone B / vd0"]
    subgraph Lane["Inside each lane"]
        Display["VirtualDisplay"] --> Encoder["MediaCodec H.264"]
        Encoder --> RTP["Annex-B to RTP"]
        RTP --> Peer["Skydive WebRTC"]
        Peer --> Ledger["Ordered commands and replay ledger"]
        Ledger --> Map["Viewport snapshot"]
        Map --> Writer["One bounded control writer"]
        Writer --> Display
    end
    A --> Display
```

A lane ID combines the ADB serial with a slot, for example `R5CT1234#vd0` or `127.0.0.1:16384#vd2`. The slot is stable within the plan. Android assigns the actual display number at startup. To target the main physical display, explicitly request `slot=display0`.

- **Startup.** Each lane reserves a random 31-bit scrcpy ID and a separate ephemeral ADB forward. Two setup permits per phone limit concurrent ADB work. A shared push operation installs the verified server once per device in the fleet process.
- **Video.** The media reader publishes the latest frame and parameter sets through a watch channel. IDR frames carry SPS/PPS. RTCP picture requests trigger debounced encoder resets. A broken Android stream gets four reconnect attempts while the WebRTC peer and command ledger stay alive.
- **Input.** Each gesture pins one viewport snapshot. The writer batches up to 32 queued messages per flush, with 256 queue slots per socket. App launches and resizes travel over that lane's control socket. UI text lookup requires a matching display in the UIAutomator window dump.
- **Lifecycle.** The registry uses DashMap. Viewport and telemetry readers use ArcSwap. Telemetry includes frame, command and reconnect counts plus the latest 128 command results. Stopping a lane removes its own forward and checks the server ID before terminating its process.

**Isolation limits.** Displays on one phone share Android resources, including the clipboard and app state. Some apps allow only one active instance. A leading `+` in an app name requests a force restart, which can affect siblings. Unicode paste is serialized per phone until scrcpy acknowledges it. This acknowledgement cannot prove the destination app consumed the text. Prefer separate devices for mutually untrusted accounts.

## Fleet manifests

Save this as `fleet.json`, replace the serials, then run `multidrive fleet fleet.json --json`. The CLI starts the batch in parallel, waits for each stop or timeout and prints a per-lane summary. A lane failure gives a nonzero exit code.

```json
{
  "lanes": [
    {"device":"R5CT1234","vd":"1080x2400/420","app":"wechat","task":"Find unread messages","max_duration":180},
    {"device":"R5CT1234","vd":"720x1280","app":"设置","task":"Read battery level","max_duration":120},
    {"device":"127.0.0.1:16384","slot":"vd0","vd":{"width":800,"height":1280,"dpi":320,"destroy_content":true,"system_decorations":false,"ime_policy":"local"},"app":"chrome","task":"Open example.org","max_duration":90}
  ]
}
```

Omit `vd` for device defaults. Unnamed virtual slots are assigned in order per device, skipping explicit slots. The default destroys virtual display content at teardown, hides system decorations and keeps the keyboard local. App names accept package IDs or aliases such as `wechat` / `微信`, `alipay` / `支付宝`, `taobao` / `淘宝` and `camera` / `相机`.

## HTTP control

Start `multidrive serve --bind 127.0.0.1:8890`. Keep the unauthenticated control plane on a trusted interface. The following shell commands use curl and jq. The health response supplies the API prefix. Encode the lane separator as `%23` in URLs.

```sh
host=http://127.0.0.1:8890
api="$host$(curl -fsS "$host/healthz" | jq -r .api)"
curl -fsS "$api/devices"
curl -fsS "$api/apps"
curl -fsS "$api/lanes" --json '{"device":"R5CT1234","slot":"vd0","vd":"720x1280/320"}'
curl -fsS "$api/lanes"
lane="$api/lanes/R5CT1234%23vd0"
curl -fsS "$lane/app" --json '{"app":"settings"}'
curl -fsS "$lane/resize" --json '{"width":800,"height":1280}'
curl -fsS "$lane/instruct" --json '{"text":"Read the available storage"}'
curl -fsS -X POST "$lane/stop"
curl -fsS "$api/fleet/dispatch" --json @fleet.json
curl -fsS "$api/fleet/browse" --json '{"topic":"Quiet coding cafes","targets":[{"app":"小红书","angle":"Outlets and seating"},{"app":"大众点评","angle":"Recent negative reviews"}]}'
curl -fsS -X POST "$api/stop"
```

HTTP and MCP dispatch return after startup. Inspect `failed` and each entry in `lanes`. Use `"once":true` in a lane specification for automatic shutdown on a stop command. The fleet-wide stop endpoint also shuts down the HTTP listener.

## MCP and agent setup

Run `multidrive mcp config --client codex` for TOML or choose `claude` or `cursor` for JSON. Add the printed configuration to the client. It runs `multidrive mcp` over stdio. After initialization, send one JSON-RPC request per line and wait for the lane ID before targeting it.

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"spawn_virtual_lane","arguments":{"device":"R5CT1234","vd":"720x1280","app":"设置"}}}
```

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"instruct_lane","arguments":{"id":"R5CT1234#vd0","text":"Find battery usage"}}}
```

Use `tools/list` for argument schemas. Other tools are `list_devices`, `list_apps`, `browse_apps`, `dispatch_fleet`, `list_lanes`, `lane_tap`, `lane_swipe`, `lane_start_app`, `lane_resize` and `stop_lane`. Print the embedded skill with `multidrive skill` or install it under the local Codex skills directory with `--install`.

## Connections and credentials

- Pair with `multidrive pair HOST:PAIR_PORT --connect HOST:ADB_PORT` or over HTTP via `POST /v1/pair` and `POST /v1/connect`. Wireless pairing (SPAKE2 over TLS 1.3) and TCP/TLS ADB sessions run directly in pure Rust using a persistent RSA keypair (`~/.multidrive/adbkey` or `MULTIDRIVE_ADB_KEY`), so embedded Android builds drive local `127.0.0.1` wireless debugging with zero external `adb` executable. `multidrive connect` accepts an address or the presets `mumu`, `ldplayer`, `nox` and `bluestacks`.
- `doctor --device SERIAL --fix` fetches, verifies and pushes the server. The cache lives under `~/.multidrive/bin`. Set `MULTIDRIVE_SCRCPY_SERVER` for a local copy with the same pinned SHA-256. Set `ADB` for a custom executable.
- Browser login uses PKCE. Use `auth login --manual` to paste the complete callback URL on a headless host. Alternatively, `auth login --import-codex [PATH]` copies credentials from a file or the default Codex home. A shared refresh token may rotate, requiring a fresh login in the other client.
- Credentials are stored in `~/.multidrive/auth.json` with owner-only permissions on Unix. Use `--auth-file` or `MULTIDRIVE_AUTH_FILE` to change the path. `--force` replaces an existing login. `auth logout` removes the local copy. When `"provider":"agy"` credentials are supplied (for example by Ulemii's Antigravity OAuth connection), `fleet/browse` drives parallel Android virtual displays directly through Antigravity multimodal vision and ordered scrcpy controls with automatic OAuth token refresh.
- Signaling defaults to `https://chatgpt.com/realtime/sd`. Only use a trusted `--endpoint` or `MULTIDRIVE_ENDPOINT` because it receives your bearer token. The HTTP client honors `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY`. WebRTC needs its own network connectivity. Use `--model sd-fast`, `--model sd-ultrafast` or `--model auto` to omit model selection.

## Concurrency verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The tests use synthetic credentials, local sockets and locally generated baseline H.264 samples. No phone, live account or media library is required. On systems with a low file descriptor limit, raise it before running the suite.

| Test | What it checks |
| --- | --- |
| Four simulated phones × eight displays | 32 concurrent TCP servers and WebRTC answerers receive H.264 and silent Opus. The peers issue 224 unique commands plus 160 retries. The test checks cached results and exact socket bytes for launches, touch paths, Unicode paste and resize across two video resolutions. |
| Writer saturation | 64 producers submit 20,000 unique commands twice. One test checks ordering and backpressure. Another stalls the reader until every unique ID is pending. |
| Lifecycle and control | Concurrent HTTP and MCP calls share a live registry. A fake ADB verifies a single push under contention, targeted process cleanup and continued sibling control. |

**Delivery semantics.** Each lane remembers up to 65,536 unique DataChannel command IDs in memory, including failures. Retries share the original result. At capacity, new IDs fail so accepted IDs remain protected. A socket flush confirms host delivery to the transport. Device crashes, ambiguous disconnects and process restarts fall outside this guarantee. The runtime avoids replaying uncertain writes.

[Apache License 2.0](LICENSE)
