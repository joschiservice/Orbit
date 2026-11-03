//! `orbit`: command line client for an Orbit (see `orbit --help`).

mod conn;
mod fmt;
mod install;
mod mail;
mod mcp;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use conn::Cli;
use fmt::{bytes, pretty, s, table};
use futures::StreamExt;
use orbit_agent::setup::{self, NodeOptions};
use orbit_core::paths::{Paths, Secrets};
use orbit_core::{
    AdapterConfig, Caller, ConfigEdit, Desired, DeviceId, EditOp, Runtime, ServiceSpec,
    ServiceState,
};
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "orbit",
    version,
    about = "Control your Orbit: nodes, services, logs, intents, assistant"
)]
struct Opt {
    /// ORBIT_HOME directory (default ~/.orbit).
    #[arg(long, global = true, env = "ORBIT_HOME")]
    home: Option<String>,
    /// Target a specific node by name.
    #[arg(long, global = true)]
    node: Option<String>,
    /// Target a node by address (host:port), bypassing the config.
    #[arg(long, global = true)]
    addr: Option<String>,
    /// Print raw JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Clone)]
struct NodeArgs {
    /// QUIC listen address.
    #[arg(long, default_value = "0.0.0.0:7443")]
    listen: String,
    /// Address(es) other devices use to reach this node (default: autodetect).
    #[arg(long)]
    advertise: Vec<String>,
    /// tailscale | static
    #[arg(long, default_value = "tailscale")]
    transport: String,
    /// This node is the anchor (standing tasks, push, event relay).
    #[arg(long)]
    anchor: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Initialize the first node of a new Orbit (creates owner.key).
    Init {
        #[arg(long)]
        name: String,
        #[command(flatten)]
        node: NodeArgs,
    },
    /// Create a join token for a new device (run on the node holding owner.key).
    Enroll {
        name: String,
        /// The device is a client (phone, laptop app), not a node.
        #[arg(long)]
        client: bool,
        /// Token lifetime in seconds.
        #[arg(long, default_value_t = 3600)]
        ttl: u64,
    },
    /// Join an existing Orbit with a token from `orbit enroll` (or `@file`).
    Join {
        token: String,
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        node: NodeArgs,
    },
    /// Revoke a device (by name or device id).
    Revoke { device: String },
    /// List nodes with status and load.
    Nodes,
    /// List services on all nodes.
    #[command(alias = "ls")]
    Services,
    /// Start a service.
    Start { service: String },
    /// Stop a service.
    Stop { service: String },
    /// Restart a service.
    Restart { service: String },
    /// Pull the latest version of a service and recreate it.
    Update { service: String },
    /// Show service logs.
    Logs {
        service: String,
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: u32,
        #[arg(short, long)]
        follow: bool,
    },
    /// Node metrics (all nodes, or --node).
    Metrics {
        /// Keep streaming every 2 s.
        #[arg(short, long)]
        watch: bool,
    },
    /// Add or remove services.
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
    /// Add or remove adapters.
    Adapter {
        #[command(subcommand)]
        cmd: AdapterCmd,
    },
    /// Node-local secrets (secrets.toml).
    Secret {
        #[command(subcommand)]
        cmd: SecretCmd,
    },
    /// List reachable intents.
    Intents {
        /// Include internal intents.
        #[arg(long)]
        all: bool,
    },
    /// Invoke an intent: orbit call paperless.search '{"query":"tax"}'
    Call {
        intent: String,
        #[arg(default_value = "{}")]
        input: String,
    },
    /// Search services, intents and adapter content on all nodes.
    Search {
        query: Vec<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Stream events (glob patterns, default "*").
    Events { patterns: Vec<String> },
    /// Replicated configuration.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Ask the assistant (runs on the anchor).
    Ask { text: Vec<String> },
    /// Standing tasks.
    Tasks {
        #[command(subcommand)]
        cmd: Option<TasksCmd>,
    },
    /// Pending approvals.
    Approvals {
        #[command(subcommand)]
        cmd: Option<ApprovalsCmd>,
    },
    /// Audit log of automated actions.
    Audit {
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Raw RPC: orbit rpc node.info '{}'
    Rpc {
        method: String,
        #[arg(default_value = "{}")]
        params: String,
    },
    /// MCP server over stdio exposing intents as tools.
    Mcp,
    /// Push notifications (APNs) on the anchor.
    Push {
        #[command(subcommand)]
        cmd: PushCmd,
    },
    /// Model tiers (LM Studio keys) used by the assistant.
    Models {
        #[command(subcommand)]
        cmd: Option<ModelsCmd>,
    },
    /// The ambient-mode feed from the anchor (what the fullscreen dashboard shows).
    Ambient,
    /// NASA images for ambient mode.
    Nasa {
        #[command(subcommand)]
        cmd: NasaCmd,
    },
    /// Install orbit-agent as a launchd / systemd service.
    Agent {
        #[command(subcommand)]
        cmd: AgentCmd,
    },
    /// Mail: orbit-mail setup, accounts, search, sync.
    Mail {
        #[command(subcommand)]
        cmd: mail::MailCmd,
    },
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Add (or replace) a service definition.
    Add(Box<ServiceAdd>),
    /// Remove a service definition (does not stop it).
    Rm { name: String },
}

#[derive(Args)]
struct ServiceAdd {
    name: String,
    /// Node the service runs on (default: this node).
    #[arg(long = "on")]
    on: Option<String>,
    #[arg(long)]
    docker: Option<String>,
    #[arg(long)]
    image: Option<String>,
    #[arg(long = "port")]
    ports: Vec<String>,
    #[arg(long = "env")]
    env: Vec<String>,
    #[arg(long = "volume")]
    volumes: Vec<String>,
    #[arg(long)]
    compose: Option<String>,
    #[arg(long)]
    project: Option<String>,
    #[arg(long)]
    main: Option<String>,
    #[arg(long)]
    launchd: Option<String>,
    #[arg(long)]
    plist: Option<String>,
    #[arg(long)]
    systemd: Option<String>,
    #[arg(long)]
    user: bool,
    #[arg(long)]
    command_start: Option<String>,
    #[arg(long)]
    command_stop: Option<String>,
    #[arg(long)]
    command_status: Option<String>,
    #[arg(long)]
    command_logs: Option<String>,
    #[arg(long)]
    command_update: Option<String>,
    #[arg(long)]
    web_ui: Option<String>,
    #[arg(long)]
    adapter: Option<String>,
    #[arg(long)]
    health_url: Option<String>,
    #[arg(long)]
    description: Option<String>,
    /// Register with desired state "stopped" (default: running, so the node starts it).
    #[arg(long)]
    stopped: bool,
}

#[derive(Subcommand)]
enum AdapterCmd {
    /// Add an adapter: orbit adapter add nasa --kind nasa --node <anchor>
    Add {
        id: String,
        #[arg(long)]
        kind: String,
        #[arg(long, default_value = "")]
        service: String,
        /// Node to run on (default: the global --node, else the service's node, else
        /// the anchor).
        #[arg(long = "on", default_value = "")]
        on: String,
        /// key=value (value parsed as JSON if possible)
        #[arg(long = "setting")]
        settings: Vec<String>,
    },
    Rm {
        id: String,
    },
}

#[derive(Subcommand)]
enum SecretCmd {
    Set { name: String, value: String },
    Ls,
}

#[derive(Subcommand)]
enum ConfigCmd {
    Show,
    History {
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    Conflicts,
    /// Set a value: orbit config set models.quick.model '"x"'
    Set {
        path: String,
        value: String,
    },
    /// Pick the value for a conflicting path: orbit config resolve push.apns_topic '"x"'
    Resolve {
        path: String,
        value: String,
    },
}

#[derive(Subcommand)]
enum TasksCmd {
    Ls,
    Arm {
        id: String,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Rm {
        id: String,
    },
    Runs {
        id: String,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
}

#[derive(Subcommand)]
enum ApprovalsCmd {
    Ls {
        #[arg(long)]
        all: bool,
    },
    Approve {
        id: String,
        #[arg(long)]
        remember: bool,
    },
    Deny {
        id: String,
    },
}

#[derive(Subcommand)]
enum PushCmd {
    /// Store the APNs key on the anchor and the push settings in config.
    Configure {
        #[arg(long)]
        team_id: String,
        #[arg(long)]
        key_id: String,
        /// App bundle id (apns-topic).
        #[arg(long)]
        topic: String,
        /// The AuthKey_XXXX.p8 file.
        #[arg(long)]
        key_file: String,
        /// Secret name for the key on the anchor.
        #[arg(long, default_value = "apns_key")]
        secret: String,
    },
    /// Send a test notification through the anchor.
    Test {
        #[arg(default_value = "Hello from Orbit")]
        body: String,
    },
}

#[derive(Subcommand)]
enum ModelsCmd {
    /// Which node serves each tier right now.
    Status,
    /// Set the LM Studio model keys of the tiers.
    Set {
        #[arg(long)]
        quick: Option<String>,
        #[arg(long)]
        work: Option<String>,
        /// Idle seconds after which the work tier unloads.
        #[arg(long)]
        work_idle_secs: Option<u64>,
    },
}

#[derive(Subcommand)]
enum NasaCmd {
    /// Store an api.nasa.gov key on the anchor and point the nasa adapter at it
    /// (without one the adapter uses DEMO_KEY).
    Key {
        key: String,
        /// Secret name on the anchor.
        #[arg(long, default_value = "nasa_api_key")]
        secret: String,
    },
}

#[derive(Subcommand)]
enum AgentCmd {
    /// Write and load a launchd plist (macOS) or systemd unit (Linux).
    Install {
        /// Path to the orbit-agent binary (default: next to `orbit`).
        #[arg(long)]
        bin: Option<String>,
        /// Only print the unit file.
        #[arg(long)]
        print: bool,
    },
    Uninstall,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("ORBIT_LOG")
                .unwrap_or_else(|_| "warn,quinn=error".into()),
        )
        .init();
    let opt = Opt::parse();
    if let Err(e) = run(opt).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn paths(opt: &Opt) -> Paths {
    match &opt.home {
        Some(h) => Paths::new(h),
        None => Paths::default_home(),
    }
}

fn node_options(name: String, a: NodeArgs) -> NodeOptions {
    NodeOptions {
        name,
        listen: a.listen,
        advertise: a.advertise,
        transport: a.transport,
        anchor: a.anchor,
    }
}

fn parse_json_arg(s: &str) -> Result<Value> {
    if let Some(p) = s.strip_prefix('@') {
        let text = std::fs::read_to_string(p).with_context(|| format!("reading {p}"))?;
        return serde_json::from_str(&text).with_context(|| format!("{p} is not valid JSON"));
    }
    serde_json::from_str(s).with_context(|| format!("not valid JSON: {s}"))
}

async fn edit(cli: &Cli, ops: Vec<EditOp>, message: String) -> Result<()> {
    let conn = cli.local().await?;
    conn.rpc(
        "config.edit",
        serde_json::to_value(ConfigEdit { ops, message })?,
    )
    .await?;
    Ok(())
}

async fn run(opt: Opt) -> Result<()> {
    let paths = paths(&opt);
    let json_out = opt.json;
    let cli = || Cli::new(paths.clone(), opt.node.clone(), opt.addr.clone());
    match opt.cmd {
        Cmd::Init { name, node } => {
            let s = setup::init(&paths, &node_options(name, node))?;
            println!(
                "Initialized Orbit in {} (node {}, listen {})",
                paths.home.display(),
                s.node_name,
                s.listen
            );
            println!(
                "owner.key is in {} — back it up; it's needed to enroll devices.",
                paths.owner_key().display()
            );
            println!("Next: start the agent (`orbit-agent` or `orbit agent install`), then `orbit enroll <name>` for other devices.");
        }
        Cmd::Join { token, name, node } => {
            // `@path` reads the token from a file.
            let token = match token.strip_prefix('@') {
                Some(p) => std::fs::read_to_string(p)
                    .with_context(|| format!("reading {p}"))?
                    .trim()
                    .to_string(),
                None => token,
            };
            let s = setup::join(
                &paths,
                &token,
                &node_options(name.unwrap_or_default(), node),
            )
            .await?;
            println!(
                "Joined as {} ({}). Start the agent: `orbit-agent` or `orbit agent install`.",
                s.node_name,
                paths.home.display()
            );
        }
        Cmd::Enroll { name, client, ttl } => {
            let cli = cli()?;
            let kind = if client { "client" } else { "node" };
            let r = cli
                .local()
                .await?
                .rpc(
                    "enroll.create_token",
                    json!({ "name": name, "kind": kind, "ttl_secs": ttl }),
                )
                .await?;
            if json_out {
                pretty(&r);
            } else {
                println!("{}", s(&r["token"]));
                eprintln!(
                    "Expires {}. On the new device: orbit join <token>",
                    fmt::time_ms(r["expires_ms"].as_i64().unwrap_or(0))
                );
            }
        }
        Cmd::Revoke { device } => {
            let cli = cli()?;
            let cfg = cli.config().await?;
            let id = cfg
                .devices
                .iter()
                .find(|(id, d)| *id == &device || d.name == device)
                .map(|(id, _)| id.clone())
                .ok_or_else(|| anyhow!("unknown device {device}"))?;
            cli.local()
                .await?
                .rpc("enroll.revoke", json!({ "device_id": id }))
                .await?;
            println!("revoked {device}");
        }
        Cmd::Nodes => nodes(&cli()?, json_out).await?,
        Cmd::Services => services(&cli()?, json_out).await?,
        Cmd::Start { service } => action(&cli()?, &service, "start").await?,
        Cmd::Stop { service } => action(&cli()?, &service, "stop").await?,
        Cmd::Restart { service } => action(&cli()?, &service, "restart").await?,
        Cmd::Update { service } => action(&cli()?, &service, "update").await?,
        Cmd::Logs {
            service,
            lines,
            follow,
        } => {
            let cli = cli()?;
            let conn = service_conn(&cli, &service).await?;
            let mut stream = conn.tail_logs(&service, lines, follow).await?;
            while let Some(l) = stream.next().await {
                let l = l?;
                if json_out {
                    println!("{}", orbit_agent::log_json(&l));
                } else {
                    let ts = chrono::DateTime::from_timestamp_millis(l.ts_unix_ms)
                        .map(|t| {
                            t.with_timezone(&chrono::Local)
                                .format("%H:%M:%S")
                                .to_string()
                        })
                        .unwrap_or_default();
                    let tag = if l.stream == "stderr" {
                        "!"
                    } else if l.stream == "system" {
                        "#"
                    } else {
                        " "
                    };
                    println!("{ts}{tag} {}", l.line);
                }
            }
        }
        Cmd::Metrics { watch } => metrics(&cli()?, watch, json_out).await?,
        Cmd::Service { cmd } => {
            let cli = cli()?;
            match cmd {
                ServiceCmd::Add(a) => {
                    let spec = service_spec(&cli, *a)?;
                    let name = spec.name.clone();
                    let node = spec.node.clone();
                    edit(
                        &cli,
                        vec![EditOp::Set {
                            path: vec!["services".into(), name.clone()],
                            value: serde_json::to_value(&spec)?,
                        }],
                        format!("add service {name}"),
                    )
                    .await?;
                    println!("added {name} on {node} ({})", spec.runtime.kind());
                }
                ServiceCmd::Rm { name } => {
                    edit(
                        &cli,
                        vec![EditOp::Delete {
                            path: vec!["services".into(), name.clone()],
                        }],
                        format!("remove service {name}"),
                    )
                    .await?;
                    println!("removed {name}");
                }
            }
        }
        Cmd::Adapter { cmd } => {
            let cli = cli()?;
            match cmd {
                AdapterCmd::Add {
                    id,
                    kind,
                    service,
                    on,
                    settings,
                } => {
                    let mut map = serde_json::Map::new();
                    for kv in settings {
                        let (k, v) = kv
                            .split_once('=')
                            .ok_or_else(|| anyhow!("--setting expects key=value, got {kv}"))?;
                        map.insert(
                            k.to_string(),
                            serde_json::from_str(v)
                                .unwrap_or_else(|_| Value::String(v.to_string())),
                        );
                    }
                    let node = if on.is_empty() {
                        opt.node.clone().unwrap_or_default()
                    } else {
                        on
                    };
                    let ac = AdapterConfig {
                        kind,
                        service,
                        node,
                        settings: Value::Object(map),
                    };
                    edit(
                        &cli,
                        vec![EditOp::Set {
                            path: vec!["adapters".into(), id.clone()],
                            value: serde_json::to_value(&ac)?,
                        }],
                        format!("add adapter {id}"),
                    )
                    .await?;
                    println!("added adapter {id}");
                }
                AdapterCmd::Rm { id } => {
                    edit(
                        &cli,
                        vec![EditOp::Delete {
                            path: vec!["adapters".into(), id.clone()],
                        }],
                        format!("remove adapter {id}"),
                    )
                    .await?;
                    println!("removed adapter {id}");
                }
            }
        }
        Cmd::Secret { cmd } => {
            let path = paths.secrets_toml();
            let mut secrets = Secrets::load(&path)?;
            match cmd {
                SecretCmd::Set { name, value } => {
                    secrets.insert(name.clone(), value);
                    secrets.save(&path)?;
                    println!("saved secret {name} in {} (the local agent reloads it within a few seconds)", path.display());
                }
                SecretCmd::Ls => {
                    let text = std::fs::read_to_string(&path).unwrap_or_default();
                    let map: std::collections::BTreeMap<String, String> = toml_names(&text);
                    for k in map.keys() {
                        println!("{k}");
                    }
                }
            }
        }
        Cmd::Intents { all } => {
            let cli = cli()?;
            let r = cli.target().await?.rpc("intents.list", json!({})).await?;
            if json_out {
                {
                    pretty(&r);
                    return Ok(());
                }
            }
            let mut rows = vec![];
            for d in r["intents"].as_array().cloned().unwrap_or_default() {
                if !all && d["internal"] == true {
                    continue;
                }
                rows.push(vec![
                    s(&d["name"]),
                    s(&d["permission"]),
                    s(&d["node"]),
                    s(&d["title"]),
                ]);
            }
            table(&["INTENT", "PERMISSION", "NODE", "TITLE"], rows);
        }
        Cmd::Call { intent, input } => {
            let cli = cli()?;
            let input = parse_json_arg(&input)?;
            let r = cli
                .target()
                .await?
                .invoke_intent(
                    &intent,
                    &input,
                    &Caller::User {
                        device: cli.device_id(),
                    },
                    None,
                )
                .await?;
            pretty(&r);
        }
        Cmd::Search { query, limit } => search(&cli()?, &query.join(" "), limit, json_out).await?,
        Cmd::Events { patterns } => {
            let cli = cli()?;
            let conn = cli.anchor().await?;
            let patterns = if patterns.is_empty() {
                vec!["*".to_string()]
            } else {
                patterns
            };
            let mut stream = conn.subscribe(patterns).await?;
            eprintln!("subscribed on {} (Ctrl-C to stop)", conn.addr());
            while let Some(ev) = stream.next().await {
                let ev = ev?;
                if json_out {
                    println!("{}", serde_json::to_string(&ev)?);
                } else {
                    println!(
                        "{} {:<8} {:<32} {}",
                        fmt::time_ms(ev.ts_ms),
                        ev.node,
                        ev.name,
                        ev.payload
                    );
                }
            }
        }
        Cmd::Config { cmd } => {
            let cli = cli()?;
            match cmd {
                ConfigCmd::Show => {
                    let cfg = cli.config().await?;
                    pretty(&serde_json::to_value(&cfg)?);
                }
                ConfigCmd::History { limit } => {
                    let r = cli
                        .target()
                        .await?
                        .rpc("config.history", json!({ "limit": limit }))
                        .await?;
                    if json_out {
                        {
                            pretty(&r);
                            return Ok(());
                        }
                    }
                    let rows = r
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(|c| {
                            let who = if s(&c["author_name"]).is_empty() {
                                s(&c["author"]).chars().take(8).collect()
                            } else {
                                s(&c["author_name"])
                            };
                            vec![
                                fmt::time_ms(c["ts_ms"].as_i64().unwrap_or(0)),
                                who,
                                s(&c["hash"]).chars().take(10).collect(),
                                s(&c["message"]),
                            ]
                        })
                        .collect();
                    table(&["TIME", "AUTHOR", "HASH", "MESSAGE"], rows);
                }
                ConfigCmd::Conflicts => pretty(
                    &cli.target()
                        .await?
                        .rpc("config.conflicts", json!({}))
                        .await?,
                ),
                ConfigCmd::Resolve { path, value } => {
                    let path: Vec<String> = path.split('.').map(String::from).collect();
                    let value = serde_json::from_str(&value).unwrap_or(Value::String(value));
                    cli.local()
                        .await?
                        .rpc("config.resolve", json!({ "path": path, "value": value }))
                        .await?;
                    println!("resolved");
                }
                ConfigCmd::Set { path, value } => {
                    let path: Vec<String> = path.split('.').map(String::from).collect();
                    let value = serde_json::from_str(&value).unwrap_or(Value::String(value));
                    let msg = format!("set {}", path.join("."));
                    edit(&cli, vec![EditOp::Set { path, value }], msg).await?;
                    println!("ok");
                }
            }
        }
        Cmd::Ask { text } => ask(&cli()?, &text.join(" "), json_out).await?,
        Cmd::Tasks { cmd } => {
            let cli = cli()?;
            let conn = cli.anchor().await?;
            match cmd.unwrap_or(TasksCmd::Ls) {
                TasksCmd::Ls => {
                    let r = conn.rpc("tasks.list", json!({})).await?;
                    if json_out {
                        {
                            pretty(&r);
                            return Ok(());
                        }
                    }
                    let rows = r
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(|t| {
                            vec![
                                s(&t["id"]),
                                s(&t["state"]),
                                s(&t["trigger"]["type"]),
                                s(&t["title"]),
                            ]
                        })
                        .collect();
                    table(&["ID", "STATE", "TRIGGER", "TITLE"], rows);
                }
                TasksCmd::Arm { id } => pretty(&conn.rpc("tasks.arm", json!({ "id": id })).await?),
                TasksCmd::Pause { id } => {
                    pretty(&conn.rpc("tasks.pause", json!({ "id": id })).await?)
                }
                TasksCmd::Resume { id } => {
                    pretty(&conn.rpc("tasks.resume", json!({ "id": id })).await?)
                }
                TasksCmd::Rm { id } => {
                    conn.rpc("tasks.delete", json!({ "id": id })).await?;
                    println!("deleted {id}");
                }
                TasksCmd::Runs { id, limit } => pretty(
                    &conn
                        .rpc("tasks.runs", json!({ "id": id, "limit": limit }))
                        .await?,
                ),
            }
        }
        Cmd::Approvals { cmd } => {
            let cli = cli()?;
            let conn = cli.anchor().await?;
            match cmd.unwrap_or(ApprovalsCmd::Ls { all: false }) {
                ApprovalsCmd::Ls { all } => {
                    let params = if all {
                        json!({})
                    } else {
                        json!({ "state": "pending" })
                    };
                    let r = conn.rpc("approvals.list", params).await?;
                    if json_out {
                        {
                            pretty(&r);
                            return Ok(());
                        }
                    }
                    let rows = r
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(|a| {
                            vec![
                                s(&a["id"]),
                                s(&a["state"]),
                                s(&a["permission"]),
                                s(&a["intent"]),
                                s(&a["caller"]),
                                s(&a["summary"]),
                            ]
                        })
                        .collect();
                    table(
                        &["ID", "STATE", "PERMISSION", "INTENT", "CALLER", "SUMMARY"],
                        rows,
                    );
                }
                ApprovalsCmd::Approve { id, remember } => pretty(
                    &conn
                        .rpc(
                            "approvals.decide",
                            json!({ "id": id, "approve": true, "remember": remember }),
                        )
                        .await?,
                ),
                ApprovalsCmd::Deny { id } => pretty(
                    &conn
                        .rpc(
                            "approvals.decide",
                            json!({ "id": id, "approve": false, "remember": false }),
                        )
                        .await?,
                ),
            }
        }
        Cmd::Audit { limit } => {
            let cli = cli()?;
            let r = cli
                .anchor()
                .await?
                .rpc("audit.list", json!({ "limit": limit }))
                .await?;
            if json_out {
                {
                    pretty(&r);
                    return Ok(());
                }
            }
            let rows = r
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|a| {
                    vec![
                        fmt::time_ms(a["ts_ms"].as_i64().unwrap_or(0)),
                        s(&a["caller"]),
                        s(&a["intent"]),
                        s(&a["permission"]),
                        s(&a["outcome"]),
                        s(&a["detail"]),
                    ]
                })
                .collect();
            table(
                &[
                    "TIME",
                    "CALLER",
                    "INTENT",
                    "PERMISSION",
                    "OUTCOME",
                    "DETAIL",
                ],
                rows,
            );
        }
        Cmd::Rpc { method, params } => {
            let cli = cli()?;
            let r = cli
                .target()
                .await?
                .rpc(&method, parse_json_arg(&params)?)
                .await?;
            pretty(&r);
        }
        Cmd::Mcp => mcp::serve(cli()?).await?,
        Cmd::Push { cmd } => {
            let cli = cli()?;
            match cmd {
                PushCmd::Configure {
                    team_id,
                    key_id,
                    topic,
                    key_file,
                    secret,
                } => {
                    let pem = std::fs::read_to_string(&key_file)
                        .with_context(|| format!("reading {key_file}"))?;
                    let anchor = cli.anchor().await?;
                    let r = anchor
                        .rpc("push.set_key", json!({ "pem": pem, "secret": secret }))
                        .await?;
                    let set = |k: &str, v: &str| EditOp::Set {
                        path: vec!["push".into(), k.into()],
                        value: json!(v),
                    };
                    edit(
                        &cli,
                        vec![
                            set("apns_team_id", &team_id),
                            set("apns_key_id", &key_id),
                            set("apns_topic", &topic),
                            set("apns_key_secret", &secret),
                        ],
                        "configure push".into(),
                    )
                    .await?;
                    println!(
                        "push configured: key stored as secret `{}` on {}, topic {topic}",
                        s(&r["secret"]),
                        s(&r["node"])
                    );
                }
                PushCmd::Test { body } => {
                    let anchor = cli.anchor().await?;
                    let input = json!({ "title": "Orbit test", "body": body, "url": "orbit://" });
                    let r = anchor
                        .invoke_intent(
                            "orbit.notify",
                            &input,
                            &Caller::User {
                                device: cli.device_id(),
                            },
                            None,
                        )
                        .await?;
                    pretty(&r);
                }
            }
        }
        Cmd::Models { cmd } => {
            let cli = cli()?;
            match cmd.unwrap_or(ModelsCmd::Status) {
                ModelsCmd::Status => {
                    let r = cli.target().await?.rpc("models.status", json!({})).await?;
                    if json_out {
                        pretty(&r);
                        return Ok(());
                    }
                    let rows = ["quick", "work"]
                        .iter()
                        .map(|t| {
                            let v = &r[*t];
                            vec![
                                t.to_string(),
                                s(&v["model"]),
                                if v["available"] == true {
                                    "yes".into()
                                } else {
                                    "no".into()
                                },
                                s(&v["node"]),
                            ]
                        })
                        .collect();
                    table(&["TIER", "MODEL", "AVAILABLE", "NODE"], rows);
                }
                ModelsCmd::Set {
                    quick,
                    work,
                    work_idle_secs,
                } => {
                    let mut ops = vec![];
                    let path =
                        |a: &str, b: &str| vec!["models".to_string(), a.to_string(), b.to_string()];
                    if let Some(q) = quick {
                        ops.push(EditOp::Set {
                            path: path("quick", "model"),
                            value: json!(q),
                        });
                    }
                    if let Some(w) = work {
                        ops.push(EditOp::Set {
                            path: path("work", "model"),
                            value: json!(w),
                        });
                    }
                    if let Some(n) = work_idle_secs {
                        ops.push(EditOp::Set {
                            path: vec!["models".into(), "work_idle_unload_secs".into()],
                            value: json!(n),
                        });
                    }
                    if ops.is_empty() {
                        bail!("nothing to set: use --quick, --work or --work-idle-secs");
                    }
                    edit(&cli, ops, "set models".into()).await?;
                    println!("ok");
                }
            }
        }
        Cmd::Ambient => {
            let r = cli()?
                .anchor()
                .await?
                .rpc("ambient.feed", json!({}))
                .await?;
            if json_out {
                pretty(&r);
            } else {
                print_ambient(&r);
            }
        }
        Cmd::Nasa { cmd } => match cmd {
            NasaCmd::Key { key, secret } => {
                let cli = cli()?;
                let cfg = cli.config().await?;
                let ids: Vec<String> = cfg
                    .adapters
                    .iter()
                    .filter(|(_, a)| a.kind == "nasa")
                    .map(|(id, _)| id.clone())
                    .collect();
                if ids.is_empty() {
                    bail!("no nasa adapter configured: run `orbit adapter add nasa --kind nasa --node <anchor>` first");
                }
                let r = cli
                    .anchor()
                    .await?
                    .rpc(
                        "nasa.set_key",
                        json!({ "key": key.trim(), "secret": secret }),
                    )
                    .await?;
                let ops = ids
                    .iter()
                    .map(|id| EditOp::Set {
                        path: vec![
                            "adapters".into(),
                            id.clone(),
                            "settings".into(),
                            "api_key_secret".into(),
                        ],
                        value: json!(secret),
                    })
                    .collect();
                edit(&cli, ops, "set nasa api key secret".into()).await?;
                println!(
                    "NASA key stored as secret `{}` on {}; adapter(s) {} use it",
                    s(&r["secret"]),
                    s(&r["node"]),
                    ids.join(", ")
                );
            }
        },
        Cmd::Agent { cmd } => match cmd {
            AgentCmd::Install { bin, print } => install::install(&paths, bin, print)?,
            AgentCmd::Uninstall => install::uninstall()?,
        },
        Cmd::Mail { cmd } => mail::run(&cli()?, cmd, json_out).await?,
    }
    Ok(())
}

fn toml_names(text: &str) -> std::collections::BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, _)| (k.trim().trim_matches('"').to_string(), String::new()))
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

fn service_spec(cli: &Cli, a: ServiceAdd) -> Result<ServiceSpec> {
    let runtime = if let Some(container) = a.docker {
        Runtime::Docker {
            container,
            image: a.image.unwrap_or_default(),
            ports: a.ports,
            env: a.env,
            volumes: a.volumes,
        }
    } else if let Some(file) = a.compose {
        let file = std::fs::canonicalize(&file)
            .map(|p| p.display().to_string())
            .unwrap_or(file);
        Runtime::Compose {
            file,
            project: a.project.unwrap_or_default(),
            main: a.main.unwrap_or_default(),
        }
    } else if let Some(label) = a.launchd {
        Runtime::Launchd {
            label,
            plist: a.plist.unwrap_or_default(),
        }
    } else if let Some(unit) = a.systemd {
        Runtime::Systemd { unit, user: a.user }
    } else if let Some(start) = a.command_start {
        Runtime::Command {
            start,
            stop: a.command_stop.unwrap_or_default(),
            status: a.command_status.unwrap_or_default(),
            logs: a.command_logs.unwrap_or_default(),
            update: a.command_update.unwrap_or_default(),
        }
    } else {
        bail!("choose a runtime: --docker, --compose, --launchd, --systemd or --command-start");
    };
    Ok(ServiceSpec {
        name: a.name,
        node: a
            .on
            .or_else(|| cli.node.clone())
            .unwrap_or_else(|| cli.settings.node_name.clone()),
        runtime,
        desired: if a.stopped {
            Desired::Stopped
        } else {
            Desired::Running
        },
        web_ui: a.web_ui.unwrap_or_default(),
        adapter: a.adapter.unwrap_or_default(),
        health_url: a.health_url.unwrap_or_default(),
        description: a.description.unwrap_or_default(),
        icon: String::new(),
    })
}

fn print_ambient(r: &Value) {
    let st = &r["status"];
    println!(
        "{}/{} nodes online · {} approval(s) pending · quick model {}",
        st["nodes_online"],
        st["nodes_total"],
        st["approvals_pending"],
        if st["quick_model_available"] == true {
            "available"
        } else {
            "offline"
        }
    );
    for n in st["nodes"].as_array().into_iter().flatten() {
        if n["online"] == true {
            println!(
                "  {:<12} cpu {:>5.1}%  mem {:>5.1}%",
                s(&n["name"]),
                n["cpu_pct"].as_f64().unwrap_or(0.0),
                n["mem_pct"].as_f64().unwrap_or(0.0)
            );
        } else {
            println!("  {:<12} offline", s(&n["name"]));
        }
    }
    let img = &r["image"];
    if img.is_object() {
        println!(
            "\nImage: {} ({}, {}) {}x{} [{}]",
            s(&img["title"]),
            s(&img["credit"]),
            s(&img["date"]),
            img["width"],
            img["height"],
            s(&img["id"])
        );
    } else {
        println!("\nImage: none (no nasa adapter or nothing cached yet)");
    }
    let items = r["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        println!("\nNothing to show.");
    }
    for it in items {
        println!("\n[{}] {}", s(&it["kind"]), s(&it["kicker"]));
        println!("  {}", s(&it["text"]));
        let acts: Vec<String> = it["actions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| {
                let target = ["url", "approval_id", "task_id"]
                    .iter()
                    .find_map(|k| a[*k].as_str())
                    .unwrap_or("");
                format!("{} ({} {})", s(&a["label"]), s(&a["kind"]), target)
            })
            .collect();
        if !acts.is_empty() {
            println!("  → {}", acts.join(" · "));
        }
    }
}

async fn service_conn(cli: &Cli, service: &str) -> Result<orbit_net::NodeConn> {
    if cli.addr.is_some() || cli.node.is_some() {
        return cli.target().await;
    }
    let cfg = cli.config().await?;
    let spec = cfg
        .services
        .get(service)
        .ok_or_else(|| anyhow!("unknown service {service}"))?;
    match cli.node_conn(&spec.node).await {
        Ok(c) => Ok(c),
        // The local agent forwards to the owning node.
        Err(_) => cli.local().await,
    }
}

async fn action(cli: &Cli, service: &str, action: &str) -> Result<()> {
    let conn = service_conn(cli, service).await?;
    let r = conn.service_action(service, action).await?;
    if r.ok {
        println!(
            "{service}: {}",
            if r.message.is_empty() {
                format!("{action} ok")
            } else {
                r.message
            }
        );
        Ok(())
    } else {
        bail!("{service}: {}", r.message)
    }
}

/// (device id, name, addrs, anchor) of every enrolled node.
fn node_list(cfg: &orbit_core::OrbitConfig) -> Vec<(DeviceId, String, Vec<String>, bool)> {
    cfg.nodes()
        .map(|(id, d)| {
            (
                DeviceId(id.clone()),
                d.name.clone(),
                d.addrs.clone(),
                d.anchor,
            )
        })
        .collect()
}

async fn nodes(cli: &Cli, json_out: bool) -> Result<()> {
    let cfg = cli.config().await?;
    let futs = node_list(&cfg)
        .into_iter()
        .map(|(id, name, addrs, anchor)| async move {
            let r = tokio::time::timeout(Duration::from_secs(6), async {
                let c = cli.connect_device(&id, &addrs).await?;
                let pong = c.ping().await?;
                let m = c.metrics().await.ok();
                Ok::<_, anyhow::Error>((pong, m, c.rtt()))
            })
            .await;
            let r = match r {
                Ok(r) => r.ok(),
                Err(_) => None,
            };
            (id, name, addrs, anchor, r)
        });
    let results = futures::future::join_all(futs).await;
    if json_out {
        let v: Vec<Value> = results
            .iter()
            .map(|(id, name, addrs, anchor, r)| {
                json!({
                    "device_id": id.0, "name": name, "anchor": anchor, "addrs": addrs, "online": r.is_some(),
                    "version": r.as_ref().map(|x| x.0.version.clone()),
                    "latency_ms": r.as_ref().map(|x| x.2.as_secs_f64() * 1000.0),
                    "metrics": r.as_ref().and_then(|x| x.1.as_ref()).map(orbit_agent::metrics_json),
                })
            })
            .collect();
        {
            pretty(&Value::Array(v));
            return Ok(());
        }
    }
    let rows = results
        .into_iter()
        .map(|(_, name, addrs, anchor, r)| {
            let (online, version, cpu, mem, up) = match &r {
                Some((p, m, _)) => {
                    let (cpu, mem, up) = match m {
                        Some(m) => (
                            format!("{:.0}%", m.cpu_pct),
                            format!("{}/{}", bytes(m.mem_used), bytes(m.mem_total)),
                            fmt::duration(m.uptime_secs),
                        ),
                        None => Default::default(),
                    };
                    ("yes".to_string(), p.version.clone(), cpu, mem, up)
                }
                None => (
                    "no".to_string(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                ),
            };
            vec![
                name,
                online,
                if anchor { "*".into() } else { String::new() },
                addrs.first().cloned().unwrap_or_default(),
                version,
                cpu,
                mem,
                up,
            ]
        })
        .collect();
    table(
        &[
            "NAME", "ONLINE", "ANCHOR", "ADDR", "VERSION", "CPU", "MEM", "UPTIME",
        ],
        rows,
    );
    Ok(())
}

async fn services(cli: &Cli, json_out: bool) -> Result<()> {
    let cfg = cli.config().await?;
    let wanted: Vec<_> = node_list(&cfg)
        .into_iter()
        .filter(|(_, name, _, _)| cli.node.as_ref().map(|n| n == name).unwrap_or(true))
        .collect();
    let futs = wanted.into_iter().map(|(id, name, addrs, _)| async move {
        let r = tokio::time::timeout(Duration::from_secs(15), async {
            let c = cli.connect_device(&id, &addrs).await?;
            Ok::<_, anyhow::Error>(c.list_service_states().await?)
        })
        .await;
        (name, r.ok().and_then(|r| r.ok()))
    });
    let mut all: Vec<ServiceState> = vec![];
    for (node, r) in futures::future::join_all(futs).await {
        match r {
            Some(list) => all.extend(list),
            None => {
                for spec in cfg.services_on(&node) {
                    all.push(ServiceState {
                        name: spec.name.clone(),
                        node: node.clone(),
                        runtime: spec.runtime.kind().into(),
                        desired: spec.desired,
                        detail: "node offline".into(),
                        ..Default::default()
                    });
                }
            }
        }
    }
    all.sort_by(|a, b| (&a.node, &a.name).cmp(&(&b.node, &b.name)));
    if json_out {
        {
            pretty(&serde_json::to_value(&all)?);
            return Ok(());
        }
    }
    let rows = all
        .into_iter()
        .map(|st| {
            let desired = match st.desired {
                Desired::Running => "running",
                Desired::Stopped => "stopped",
            };
            let (cpu, mem) = if st.state == orbit_core::RunState::Running
                && (st.cpu_pct > 0.0 || st.mem_bytes > 0)
            {
                (format!("{:.1}%", st.cpu_pct), bytes(st.mem_bytes))
            } else {
                (String::new(), String::new())
            };
            vec![
                st.name,
                st.node,
                st.runtime,
                st.state.as_str().to_string(),
                desired.to_string(),
                cpu,
                mem,
                st.detail,
            ]
        })
        .collect();
    table(
        &[
            "NAME", "NODE", "RUNTIME", "STATE", "DESIRED", "CPU", "MEM", "DETAIL",
        ],
        rows,
    );
    Ok(())
}

fn print_metrics(m: &orbit_proto::MetricsSample) {
    println!(
        "{:<10} cpu {:>5.1}%  mem {}/{}  load {:.2}  disk {}/{}  net rx {}/s tx {}/s  up {}",
        m.node,
        m.cpu_pct,
        bytes(m.mem_used),
        bytes(m.mem_total),
        m.load1,
        bytes(m.disk_used),
        bytes(m.disk_total),
        bytes(m.net_rx_bps),
        bytes(m.net_tx_bps),
        fmt::duration(m.uptime_secs)
    );
    for s in &m.services {
        println!(
            "  {:<20} cpu {:>5.1}%  mem {}",
            s.name,
            s.cpu_pct,
            bytes(s.mem_bytes)
        );
    }
}

async fn metrics(cli: &Cli, watch: bool, json_out: bool) -> Result<()> {
    if watch || cli.node.is_some() || cli.addr.is_some() {
        let conn = cli.target().await?;
        let mut stream = conn.watch_metrics(2000, !watch).await?;
        while let Some(m) = stream.next().await {
            let m = m?;
            if json_out {
                println!("{}", orbit_agent::metrics_json(&m));
            } else {
                print_metrics(&m);
            }
        }
        return Ok(());
    }
    let cfg = cli.config().await?;
    for (id, name, addrs, _) in node_list(&cfg) {
        let r = tokio::time::timeout(Duration::from_secs(6), async {
            cli.connect_device(&id, &addrs)
                .await?
                .metrics()
                .await
                .map_err(anyhow::Error::from)
        })
        .await;
        match r {
            Ok(Ok(m)) if json_out => println!("{}", orbit_agent::metrics_json(&m)),
            Ok(Ok(m)) => print_metrics(&m),
            _ => println!("{name:<10} offline"),
        }
    }
    Ok(())
}

async fn search(cli: &Cli, query: &str, limit: usize, json_out: bool) -> Result<()> {
    let cfg = cli.config().await?;
    let futs = node_list(&cfg)
        .into_iter()
        .map(|(id, _, addrs, _)| async move {
            let r = tokio::time::timeout(Duration::from_secs(10), async {
                let c = cli.connect_device(&id, &addrs).await?;
                Ok::<_, anyhow::Error>(
                    c.rpc("search", json!({ "query": query, "limit": limit }))
                        .await?,
                )
            })
            .await;
            r.ok()
                .and_then(|r| r.ok())
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default()
        });
    let mut hits: Vec<Value> = futures::future::join_all(futs)
        .await
        .into_iter()
        .flatten()
        .collect();
    hits.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["score"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(limit);
    if json_out {
        {
            pretty(&Value::Array(hits));
            return Ok(());
        }
    }
    let rows = hits
        .iter()
        .map(|h| {
            let snippet: String = s(&h["snippet"]).chars().take(60).collect();
            vec![
                s(&h["kind"]),
                s(&h["title"]),
                s(&h["node"]),
                snippet,
                s(&h["url"]),
            ]
        })
        .collect();
    table(&["KIND", "TITLE", "NODE", "SNIPPET", "URL"], rows);
    Ok(())
}

async fn ask(cli: &Cli, text: &str, json_out: bool) -> Result<()> {
    let conn = cli.anchor().await?;
    let mut conv = conn.rpc("assistant.ask", json!({ "text": text })).await?;
    let id = s(&conv["id"]);
    let mut shown = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    loop {
        let msgs = conv["messages"].as_array().cloned().unwrap_or_default();
        for m in msgs.iter().skip(shown) {
            if json_out {
                println!("{m}");
                continue;
            }
            match s(&m["role"]).as_str() {
                "user" => {}
                "step" => println!(
                    "  · {} {}",
                    s(&m["intent"]),
                    if m["text"].is_null() {
                        String::new()
                    } else {
                        s(&m["text"])
                    }
                ),
                _ => {
                    println!("{}", s(&m["text"]));
                    for l in m["links"].as_array().cloned().unwrap_or_default() {
                        println!("    {} <{}>", s(&l["title"]), s(&l["url"]));
                    }
                }
            }
        }
        shown = msgs.len();
        let status = s(&conv["status"]);
        match status.as_str() {
            "done" => break,
            "error" => bail!("assistant error"),
            "waiting_approval" => {
                println!(
                    "Waiting for approval: {} — `orbit approvals` to review.",
                    conv["pending_approvals"]
                );
                break;
            }
            "waiting_model" => {
                println!("Waiting for a model (no node has the needed tier available). The assistant continues when one is; check with `orbit rpc assistant.get '{{\"id\":\"{id}\"}}'`.");
                break;
            }
            _ => {}
        }
        if tokio::time::Instant::now() > deadline {
            bail!("timed out waiting for the assistant (conversation {id})");
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
        conv = conn.rpc("assistant.get", json!({ "id": id })).await?;
    }
    if let Some(task) = conv.get("draft_task").filter(|t| !t.is_null()) {
        println!(
            "\nDraft task {}: {}\n  arm it with: orbit tasks arm {}",
            s(&task["id"]),
            s(&task["explanation"]),
            s(&task["id"])
        );
    }
    Ok(())
}
