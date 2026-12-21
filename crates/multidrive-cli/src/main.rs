mod run;
use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand, ValueEnum};
use multidrive_core::{AuthStore, Credentials};
use multidrive_fleet::{FleetOrchestrator, Manifest, mcp, router};
use multidrive_scrcpy::AdbClient;
use multidrive_skydive::{ENDPOINT, LaneConfig, validate_model};
use serde_json::{Value, json};
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::{fs, net::TcpListener};

#[derive(Parser)]
#[command(
    name = "multidrive",
    about = "multiDrive runs parallel Android display lanes over WebRTC"
)]
struct Cli {
    #[arg(long, global = true, env = "MULTIDRIVE_AUTH_FILE")]
    auth_file: Option<PathBuf>,
    #[arg(long,global=true,env="MULTIDRIVE_ENDPOINT",default_value=ENDPOINT)]
    endpoint: String,
    /// Model slug or "auto" to let the service select.
    #[arg(long, global = true, default_value = "sd-fast")]
    model: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Manage the local ChatGPT login.
    Auth {
        #[command(subcommand)]
        action: Auth,
    },
    /// List authorized ADB devices.
    Devices {
        #[arg(long)]
        displays: bool,
        #[arg(long)]
        json: bool,
    },
    /// List launchable apps installed across authorized Android phones.
    Apps {
        #[arg(long)]
        device: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Connect an ADB address or an emulator preset.
    Connect { target: String },
    /// Pair using Android wireless debugging.
    Pair {
        endpoint: String,
        #[arg(long)]
        code: Option<String>,
        #[arg(long)]
        connect: Option<String>,
    },
    /// Inspect device readiness. --fix caches and pushes the verified server.
    Doctor {
        #[arg(long)]
        device: Option<String>,
        #[arg(long)]
        prefetch: bool,
        #[arg(long)]
        fix: bool,
        #[arg(long)]
        json: bool,
    },
    /// Start one or more isolated display lanes.
    Run(run::Run),
    /// Run a JSON manifest through completion.
    Fleet {
        manifest: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Run the HTTP control plane on a trusted interface.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8890")]
        bind: SocketAddr,
    },
    /// Run the stdio MCP server or print client configuration.
    Mcp {
        #[command(subcommand)]
        action: Option<Mcp>,
    },
    /// Print the embedded agent skill or install under CODEX_HOME.
    Skill {
        #[arg(long)]
        install: bool,
    },
}

#[derive(Subcommand)]
enum Auth {
    Login {
        #[arg(long,num_args=0..=1,value_name="PATH",conflicts_with="manual")]
        import_codex: Option<Option<PathBuf>>,
        #[arg(long)]
        manual: bool,
        #[arg(long)]
        force: bool,
    },
    Status,
    Logout,
}
#[derive(Subcommand)]
enum Mcp {
    Config {
        #[arg(long, value_enum)]
        client: Client,
    },
}
#[derive(Clone, ValueEnum)]
enum Client {
    Codex,
    Claude,
    Cursor,
}

fn status(credentials: &Credentials) -> Value {
    json!({"signed_in":true,"account":credentials.account_id,"email":credentials.email,"plan":credentials.plan,"expires":credentials.exp,"needs_refresh":credentials.needs_refresh()})
}

async fn auth(store: AuthStore, action: Auth) -> Result<()> {
    let report = match action {
        Auth::Login {
            import_codex,
            manual,
            force,
        } => {
            ensure!(
                force || !store.path().try_exists()?,
                "credentials already exist, use --force to replace them"
            );
            let creds = if let Some(path) = import_codex {
                store.import_codex(path).await?;
                store.credentials().await?
            } else {
                store.login(manual).await?
            };
            status(&creds)
        }
        Auth::Status if store.path().try_exists()? => status(&store.load().await?),
        Auth::Status => json!({"signed_in":false}),
        Auth::Logout => {
            store.logout().await?;
            json!({"signed_in":false})
        }
    };
    println!("{report}");
    Ok(())
}

async fn doctor(
    adb: &AdbClient,
    store: &AuthStore,
    device: Option<String>,
    prefetch: bool,
    fix: bool,
    machine: bool,
) -> Result<()> {
    let file = if prefetch || fix {
        Some(adb.prefetch().await?)
    } else {
        None
    };
    let mut report = json!({"server":file,"auth":store.load().await.map(|c|status(&c)).unwrap_or(json!({"signed_in":false}))});
    let mut results = vec![];
    let mut good = false;
    match adb.devices().await {
        Err(e) => report["adb_error"] = json!(e.to_string()),
        Ok(serials) => {
            for serial in serials
                .into_iter()
                .filter(|id| device.as_ref().is_none_or(|d| d == id))
            {
                let (size, density, displays) = tokio::join!(
                    adb.size(&serial),
                    adb.density(&serial),
                    adb.displays(&serial)
                );
                let mut row = json!({"device":serial,"size":size.ok(),"density":density.ok(),"displays":displays.ok()});
                if fix {
                    adb.push(&serial).await?;
                    row["pushed"] = json!(true)
                }
                results.push(row);
            }
            good = !results.is_empty()
                && results
                    .iter()
                    .all(|r| !r["size"].is_null() && !r["density"].is_null());
        }
    }
    report["devices"] = json!(results);
    report["device_ready"] = json!(good);
    print_json(&report, machine)?;
    ensure!(good, "no ready device found, check ADB and USB debugging");
    Ok(())
}

fn print_json(value: &Value, compact: bool) -> Result<()> {
    if compact {
        println!("{value}")
    } else {
        println!("{}", serde_json::to_string_pretty(value)?)
    }
    Ok(())
}

const SKILL: &str = r#"---
name: multidrive
description: Run authorized Android tasks in isolated virtual display lanes through multiDrive.
---

Check 'multidrive auth status' and 'multidrive devices --displays' before starting.
Use list_devices and spawn_virtual_lane with a device serial, vd size and task.
Record the returned id and use it for every lane action. Never infer a display ID.
Use instruct_lane for follow-ups and list_lanes for telemetry. Use lane_tap and
lane_swipe only with coordinates from the current video viewport.
Use lane_start_app for package launches. Avoid force restart on shared phones.
Stop only the lanes you created with stop_lane. Ask before purchases, sending
messages, deleting data, or interacting with another person's account.
"#;

async fn skill(install: bool) -> Result<()> {
    if !install {
        print!("{SKILL}");
        return Ok(());
    }
    let root = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".codex")))
        .context("set CODEX_HOME")?;
    let dir = root.join("skills/multidrive");
    fs::create_dir_all(&dir).await?;
    let file = dir.join("SKILL.md");
    fs::write(&file, SKILL).await?;
    println!("{}", file.display());
    Ok(())
}

async fn batch(fleet: &Arc<FleetOrchestrator>, manifest: Manifest, compact: bool) -> Result<()> {
    let summary = fleet.dispatch(manifest, true).await?;
    print_json(&summary, compact)?;
    ensure!(summary["failed"] == 0, "fleet had failed lanes");
    Ok(())
}

async fn runtime(command: Command, adb: AdbClient, fleet: Arc<FleetOrchestrator>) -> Result<()> {
    match command {
        Command::Run(options) => {
            let manifest = options.expand(&adb).await?;
            if options.dry_run {
                let lanes = manifest
                    .normalize()?
                    .into_iter()
                    .map(|(id, spec)| json!({"id":id,"spec":spec}))
                    .collect::<Vec<_>>();
                print_json(&json!({"lanes":lanes}), options.json)
            } else {
                batch(&fleet, manifest, options.json).await
            }
        }
        Command::Fleet { manifest, json } => {
            let mut manifest: Manifest = serde_json::from_slice(&fs::read(manifest).await?)?;
            for spec in &mut manifest.lanes {
                spec.once = true
            }
            batch(&fleet, manifest, json).await
        }
        Command::Mcp { action: None } => mcp::serve(fleet).await,
        Command::Serve { bind } => {
            let listener = TcpListener::bind(bind).await?;
            eprintln!("Listening on {}", listener.local_addr()?);
            let shutdown = fleet.shutdown_token();
            axum::serve(listener, router(fleet))
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await?;
            Ok(())
        }
        _ => unreachable!(),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let store = AuthStore::new(cli.auth_file)?;
    let adb = AdbClient::default();
    match cli.command {
        Command::Auth { action } => auth(store, action).await?,
        Command::Skill { install } => skill(install).await?,
        Command::Mcp {
            action: Some(Mcp::Config { client }),
        } => match client {
            Client::Codex => {
                println!("[mcp_servers.multidrive]\ncommand = \"multidrive\"\nargs = [\"mcp\"]")
            }
            Client::Claude | Client::Cursor => print_json(
                &json!({"mcpServers":{"multidrive":{"command":"multidrive","args":["mcp"]}}}),
                false,
            )?,
        },
        Command::Connect { target } => println!("{}", adb.connect(&target).await?),
        Command::Pair {
            endpoint,
            code,
            connect,
        } => {
            let code = if let Some(code) = code {
                code
            } else {
                eprintln!("Enter wireless pairing code");
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                line
            };
            println!("{}", adb.pair(&endpoint, code.trim()).await?);
            if let Some(target) = connect {
                println!("{}", adb.connect(&target).await?)
            }
        }
        Command::Devices { displays, json } => {
            let mut rows = vec![];
            for serial in adb.devices().await? {
                let mut row = json!({"device":serial});
                if displays {
                    row["displays"] = json!(adb.displays(&serial).await?)
                }
                if !json {
                    println!(
                        "{serial} {}",
                        row.get("displays")
                            .map(Value::to_string)
                            .unwrap_or_default()
                    )
                }
                rows.push(row);
            }
            if json {
                print_json(&json!(rows), true)?
            }
        }
        Command::Apps { device, json } => {
            let serials = match device {
                Some(serial) => vec![serial],
                None => adb.devices().await?,
            };
            let mut merged =
                std::collections::BTreeMap::<String, multidrive_core::InstalledApp>::new();
            for serial in serials {
                for (pkg, label) in adb.installed_apps(&serial).await? {
                    let info = multidrive_core::AppCatalog::describe(&pkg, label.as_deref());
                    let entry = merged.entry(info.package.clone()).or_insert(info);
                    if !entry.devices.contains(&serial) {
                        entry.devices.push(serial.clone());
                    }
                }
            }
            let apps: Vec<_> = merged.into_values().collect();
            if json {
                print_json(&json!({"apps": apps}), true)?;
            } else {
                for app in &apps {
                    println!(
                        "{:<36} {:<16} [{}]",
                        app.package,
                        app.label_zh,
                        app.devices.join(",")
                    );
                }
            }
        }
        Command::Doctor {
            device,
            prefetch,
            fix,
            json,
        } => doctor(&adb, &store, device, prefetch, fix, json).await?,
        command => {
            let model = (cli.model != "auto").then_some(cli.model);
            if let Some(name) = &model {
                validate_model(name)?
            }
            let fleet = FleetOrchestrator::new(
                store,
                LaneConfig {
                    endpoint: cli.endpoint,
                    model,
                    ..Default::default()
                },
            );
            let result = tokio::select! {
                res=runtime(command,adb,fleet.clone())=>res,
                signal=tokio::signal::ctrl_c()=>signal.map_err(Into::into)
            };
            fleet.shutdown().await;
            result?;
        }
    }
    Ok(())
}
