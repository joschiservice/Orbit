//! How the CLI reaches nodes: the local agent (same device key, `settings.listen` on
//! loopback), a named node (addresses from the config replica), or `--addr`.

use anyhow::{anyhow, Context, Result};
use orbit_agent::transport;
use orbit_agent::ConfigLog;
use orbit_core::paths::{AgentSettings, Paths};
use orbit_core::{ConfigStore, DeviceId, DeviceKey, OrbitConfig};
use orbit_net::{NodeConn, OrbitClient};
use serde_json::json;
use std::time::Duration;

pub struct Cli {
    pub paths: Paths,
    pub settings: AgentSettings,
    pub key: DeviceKey,
    pub client: OrbitClient,
    pub node: Option<String>,
    pub addr: Option<String>,
}

impl Cli {
    pub fn new(paths: Paths, node: Option<String>, addr: Option<String>) -> Result<Cli> {
        let settings = AgentSettings::load(&paths.agent_toml())?;
        if !paths.device_key().exists() {
            anyhow::bail!(
                "no device key in {} — run `orbit init` or `orbit join <token>` first",
                paths.home.display()
            );
        }
        let key = DeviceKey::load_or_create(&paths.device_key())?;
        let client = OrbitClient::new(&key)?;
        Ok(Cli {
            paths,
            settings,
            key,
            client,
            node,
            addr,
        })
    }

    pub fn device_id(&self) -> DeviceId {
        self.key.id()
    }

    /// The local agent (or `--addr`).
    pub async fn local(&self) -> Result<NodeConn> {
        if let Some(a) = &self.addr {
            return self
                .client
                .connect(a, None)
                .await
                .with_context(|| format!("connecting to {a}"));
        }
        let addr = transport::local_connect_addr(&self.settings);
        self.client
            .connect(&addr, Some(&self.key.id()))
            .await
            .with_context(|| {
                format!("connecting to the local agent at {addr} (is orbit-agent running?)")
            })
    }

    /// `--addr`, else `--node`, else the local agent.
    pub async fn target(&self) -> Result<NodeConn> {
        if self.addr.is_some() {
            return self.local().await;
        }
        match &self.node {
            Some(n) => self.node_conn(n).await,
            None => self.local().await,
        }
    }

    /// Current config: from the local agent if reachable, else the on-disk replica.
    pub async fn config(&self) -> Result<OrbitConfig> {
        if let Ok(Ok(conn)) = tokio::time::timeout(Duration::from_secs(3), self.local()).await {
            if let Ok(v) = conn.rpc("config.get", json!({})).await {
                return Ok(serde_json::from_value(v)?);
            }
        }
        self.config_file()
    }

    pub fn config_file(&self) -> Result<OrbitConfig> {
        let dir = self.paths.config_dir();
        if !ConfigLog::exists(&dir) {
            anyhow::bail!("no config replica in {}", dir.display());
        }
        Ok((*ConfigLog::open(&dir, self.key.clone())?.snapshot()).clone())
    }

    /// Connection to the node named `name`.
    pub async fn node_conn(&self, name: &str) -> Result<NodeConn> {
        if name == self.settings.node_name && self.addr.is_none() {
            if let Ok(c) = self.local().await {
                return Ok(c);
            }
        }
        let cfg = self.config().await?;
        let (id, dev) = cfg
            .node_by_name(name)
            .ok_or_else(|| anyhow!("unknown node {name}"))?;
        self.connect_device(&DeviceId(id.clone()), &dev.addrs)
            .await
            .with_context(|| format!("node {name} is unreachable"))
    }

    pub async fn connect_device(&self, id: &DeviceId, addrs: &[String]) -> Result<NodeConn> {
        if id == &self.key.id() {
            return self.local().await;
        }
        let mut last = anyhow!("no addresses");
        for a in addrs {
            match self.client.connect(a, Some(id)).await {
                Ok(c) => return Ok(c),
                Err(e) => last = e.into(),
            }
        }
        Err(last)
    }

    /// The anchor node (anchor methods). Falls back to the local agent, which forwards.
    pub async fn anchor(&self) -> Result<NodeConn> {
        if self.addr.is_some() || self.node.is_some() {
            return self.target().await;
        }
        let cfg = self.config().await?;
        if let Some((id, dev)) = cfg.anchor() {
            if let Ok(c) = self.connect_device(&DeviceId(id.clone()), &dev.addrs).await {
                return Ok(c);
            }
        }
        self.local().await
    }
}
