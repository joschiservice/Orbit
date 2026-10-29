//! Node bootstrap shared by the CLI (`orbit init`, `orbit join`) and tests.

use crate::transport;
use anyhow::Context;
use orbit_config::enroll::JoinToken;
use orbit_config::ConfigLog;
use orbit_core::paths::{AgentSettings, Paths};
use orbit_core::{
    AdapterConfig, ConfigEdit, ConfigStore, Device, DeviceId, DeviceKey, DeviceKind, EditOp,
};
use orbit_net::OrbitClient;
use serde_json::json;

#[derive(Debug, Clone)]
pub struct NodeOptions {
    pub name: String,
    pub listen: String,
    pub advertise: Vec<String>,
    pub transport: String,
    pub anchor: bool,
}

impl NodeOptions {
    fn settings(&self) -> AgentSettings {
        let mut s = AgentSettings::default();
        if !self.name.is_empty() {
            s.node_name = self.name.clone();
        }
        if !self.listen.is_empty() {
            s.listen = self.listen.clone();
        }
        s.advertise = self.advertise.clone();
        if !self.transport.is_empty() {
            s.transport = self.transport.clone();
        }
        s.anchor = self.anchor;
        s
    }
}

/// First node: owner key, device key, config genesis enrolling this node, agent.toml.
pub fn init(paths: &Paths, opts: &NodeOptions) -> anyhow::Result<AgentSettings> {
    if ConfigLog::exists(&paths.config_dir()) {
        anyhow::bail!("{} is already initialized", paths.home.display());
    }
    std::fs::create_dir_all(&paths.home)?;
    let owner = DeviceKey::load_or_create(&paths.owner_key())?;
    let device = DeviceKey::load_or_create(&paths.device_key())?;
    let settings = opts.settings();
    let addrs = transport::advertise_addrs(&settings);
    let me = Device {
        name: settings.node_name.clone(),
        kind: DeviceKind::Node,
        addrs,
        anchor: settings.anchor,
        os: transport::os_name(),
        enrolled_at: orbit_core::now_ms(),
        ..Default::default()
    };
    let log = ConfigLog::create(&paths.config_dir(), device, &owner, me)?;
    if settings.anchor {
        add_anchor_adapters(&log, &settings.node_name)?;
    }
    settings.save(&paths.agent_toml())?;
    Ok(settings)
}

/// New node: device key, `enroll.join` at the token's node, first config pull, agent.toml.
pub async fn join(paths: &Paths, token: &str, opts: &NodeOptions) -> anyhow::Result<AgentSettings> {
    if ConfigLog::exists(&paths.config_dir()) {
        anyhow::bail!("{} is already initialized", paths.home.display());
    }
    let t = JoinToken::decode(token)?;
    if t.expires_ms < orbit_core::now_ms() {
        anyhow::bail!("join token expired");
    }
    std::fs::create_dir_all(&paths.home)?;
    let key = DeviceKey::load_or_create(&paths.device_key())?;
    let mut opts = opts.clone();
    if opts.name.is_empty() {
        opts.name = t.name.clone();
    }
    let settings = opts.settings();
    let addrs = if t.kind == DeviceKind::Node {
        transport::advertise_addrs(&settings)
    } else {
        vec![]
    };

    let client = OrbitClient::new(&key)?;
    let conn = client
        .connect(&t.addr, Some(&DeviceId(t.node_device_id.clone())))
        .await
        .with_context(|| format!("contacting {}", t.addr))?;
    let r = conn
        .rpc("enroll.join", json!({ "token": token, "name": settings.node_name, "kind": t.kind, "addrs": addrs, "os": transport::os_name() }))
        .await
        .context("enroll.join")?;
    if r["owner_key"].as_str() != Some(t.owner_key.as_str()) {
        anyhow::bail!("node answered with a different owner key");
    }
    let log = ConfigLog::create_joining(&paths.config_dir(), key.clone(), &t.owner_key)?;
    let changes = conn.config_pull(vec![]).await.context("config pull")?;
    let rep = log.merge(changes)?;
    if !log.snapshot().is_enrolled(&key.id()) {
        anyhow::bail!(
            "enrollment not visible after config pull ({} rejected: {:?})",
            rep.rejected,
            rep.reasons
        );
    }
    if settings.anchor && t.kind == DeviceKind::Node {
        add_anchor_adapters(&log, &settings.node_name)?;
        // Push the edit while we still hold a connection (the agent syncs later anyway).
        let missing = log.missing_for(&[]);
        let _ = conn.config_push(missing).await;
    }
    conn.close();
    if t.kind == DeviceKind::Node {
        settings.save(&paths.agent_toml())?;
    }
    Ok(settings)
}

/// The built-in adapters every anchor runs: `web` and `nasa` (ambient-mode photos).
pub fn add_anchor_adapters(log: &ConfigLog, node: &str) -> anyhow::Result<()> {
    add_web_adapter(log, node)?;
    add_nasa_adapter(log, node)
}

/// `adapters.nasa = {kind: "nasa", node: <anchor>}`: NASA photos for ambient mode
/// (no service; uses `DEMO_KEY` until `orbit nasa key` sets `api_key_secret`).
pub fn add_nasa_adapter(log: &ConfigLog, node: &str) -> anyhow::Result<()> {
    let ac = AdapterConfig {
        kind: "nasa".into(),
        service: String::new(),
        node: node.to_string(),
        settings: json!({}),
    };
    log.edit(ConfigEdit {
        ops: vec![EditOp::Set {
            path: vec!["adapters".into(), "nasa".into()],
            value: serde_json::to_value(&ac)?,
        }],
        message: format!("nasa adapter on {node}"),
    })
    .map_err(|e| anyhow::anyhow!("adding nasa adapter: {e}"))
}

/// `adapters.web = {kind: "web", node: <anchor>}`: the built-in web adapter (no service)
/// runs on the anchor.
pub fn add_web_adapter(log: &ConfigLog, node: &str) -> anyhow::Result<()> {
    let ac = AdapterConfig {
        kind: "web".into(),
        service: String::new(),
        node: node.to_string(),
        settings: json!({}),
    };
    log.edit(ConfigEdit {
        ops: vec![EditOp::Set {
            path: vec!["adapters".into(), "web".into()],
            value: serde_json::to_value(&ac)?,
        }],
        message: format!("web adapter on {node}"),
    })
    .map_err(|e| anyhow::anyhow!("adding web adapter: {e}"))
}
