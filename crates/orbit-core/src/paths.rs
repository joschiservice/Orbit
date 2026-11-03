//! Node-local files under `ORBIT_HOME` (default `~/.orbit`):
//!
//! ```text
//! device.key      ed25519 device secret (0600)
//! owner.key       owner secret, only on the owner's primary device (0600)
//! agent.toml      node-local settings (AgentSettings)
//! secrets.toml    node-local secrets: name = "value"   (0600)
//! config/         config log storage (orbit-config)
//! orbit.db        SQLite: metrics, logs, task runs, audit, approvals, kv
//! cache/          adapter file caches, one subdirectory per adapter instance
//! ```

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 7443;

pub fn orbit_home() -> PathBuf {
    if let Ok(p) = std::env::var("ORBIT_HOME") {
        return PathBuf::from(p);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".orbit")
}

#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
}

impl Paths {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Paths { home: home.into() }
    }
    pub fn default_home() -> Self {
        Paths::new(orbit_home())
    }
    pub fn device_key(&self) -> PathBuf {
        self.home.join("device.key")
    }
    pub fn owner_key(&self) -> PathBuf {
        self.home.join("owner.key")
    }
    pub fn agent_toml(&self) -> PathBuf {
        self.home.join("agent.toml")
    }
    pub fn secrets_toml(&self) -> PathBuf {
        self.home.join("secrets.toml")
    }
    pub fn config_dir(&self) -> PathBuf {
        self.home.join("config")
    }
    pub fn db(&self) -> PathBuf {
        self.home.join("orbit.db")
    }
    /// Adapter file caches (`AdapterContext::cache_dir`).
    pub fn cache_dir(&self) -> PathBuf {
        self.home.join("cache")
    }
    /// Known peers cache for clients (CLI) before/without a full config: addr list.
    pub fn client_toml(&self) -> PathBuf {
        self.home.join("client.toml")
    }
}

/// Node-local agent settings (not replicated).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentSettings {
    pub node_name: String,
    /// QUIC listen address.
    pub listen: String,
    /// Addresses other devices use to reach this node. Empty = autodetect via transport.
    pub advertise: Vec<String>,
    /// "tailscale" | "static"
    pub transport: String,
    pub anchor: bool,
    /// Docker socket override.
    pub docker_host: String,
    /// Metrics sampling interval.
    pub metrics_interval_secs: u64,
    /// Reconcile loop interval (converge services toward desired state).
    pub reconcile_interval_secs: u64,
}

impl Default for AgentSettings {
    fn default() -> Self {
        AgentSettings {
            node_name: hostname(),
            listen: format!("0.0.0.0:{DEFAULT_PORT}"),
            advertise: vec![],
            transport: "tailscale".into(),
            anchor: false,
            docker_host: String::new(),
            metrics_interval_secs: 5,
            reconcile_interval_secs: 30,
        }
    }
}

impl AgentSettings {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        Ok(toml::from_str(&std::fs::read_to_string(path)?)?)
    }
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(path, toml::to_string_pretty(self)?)?;
        Ok(())
    }
}

pub fn hostname() -> String {
    std::process::Command::new("hostname")
        .arg("-s")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "node".into())
}

/// Node-local secrets: flat `name = "value"` TOML.
#[derive(Debug, Clone, Default)]
pub struct Secrets {
    values: BTreeMap<String, String>,
}

impl Secrets {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let values: BTreeMap<String, String> = toml::from_str(&std::fs::read_to_string(path)?)?;
        Ok(Secrets { values })
    }
    pub fn get(&self, name: &str) -> Option<&str> {
        // Environment overrides: ORBIT_SECRET_<NAME>
        self.values.get(name).map(|s| s.as_str())
    }
    pub fn get_or_env(&self, name: &str) -> Option<String> {
        std::env::var(format!("ORBIT_SECRET_{}", name.to_uppercase()))
            .ok()
            .or_else(|| self.get(name).map(String::from))
    }
    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.values.insert(name.into(), value.into());
    }
    pub fn remove(&mut self, name: &str) -> Option<String> {
        self.values.remove(name)
    }
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(path, toml::to_string(&self.values)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}
