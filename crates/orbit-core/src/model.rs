//! Desired state. `OrbitConfig` is the materialized view of the replicated config
//! log (see `orbit-config`). Its JSON form is exactly the Automerge document layout,
//! so config edits address fields by JSON path, e.g. `["services","paperless","desired"]`.

use crate::identity::DeviceId;
use crate::task::{Grant, TaskSpec};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OrbitConfig {
    /// Base64url ed25519 public key of the owner. Root of trust for enrollment.
    pub owner_key: String,
    /// Enrolled devices (nodes and clients), keyed by DeviceId string.
    pub devices: BTreeMap<String, Device>,
    /// Services keyed by service name (unique across the Orbit).
    pub services: BTreeMap<String, ServiceSpec>,
    /// Adapter instances keyed by instance id (usually equal to the service name).
    pub adapters: BTreeMap<String, AdapterConfig>,
    pub models: ModelsConfig,
    /// Standing tasks keyed by task id.
    pub tasks: BTreeMap<String, TaskSpec>,
    /// Standing permission grants keyed by grant id.
    pub grants: BTreeMap<String, Grant>,
    pub push: PushConfig,
}

impl OrbitConfig {
    pub fn device(&self, id: &DeviceId) -> Option<&Device> {
        self.devices.get(id.as_str())
    }
    pub fn is_enrolled(&self, id: &DeviceId) -> bool {
        self.devices
            .get(id.as_str())
            .map(|d| !d.revoked)
            .unwrap_or(false)
    }
    pub fn node_by_name(&self, name: &str) -> Option<(&String, &Device)> {
        self.devices
            .iter()
            .find(|(_, d)| d.kind == DeviceKind::Node && d.name == name && !d.revoked)
    }
    pub fn nodes(&self) -> impl Iterator<Item = (&String, &Device)> {
        self.devices
            .iter()
            .filter(|(_, d)| d.kind == DeviceKind::Node && !d.revoked)
    }
    pub fn anchor(&self) -> Option<(&String, &Device)> {
        self.nodes().find(|(_, d)| d.anchor)
    }
    pub fn services_on(&self, node: &str) -> impl Iterator<Item = &ServiceSpec> {
        let node = node.to_string();
        self.services.values().filter(move |s| s.node == node)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    /// Runs an agent (Mac, VPS, home server).
    #[default]
    Node,
    /// Controls and captures only (iPhone, the Mac app).
    Client,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Device {
    pub name: String,
    pub kind: DeviceKind,
    /// Reachable addresses "host:port" (Tailscale IP / MagicDNS first).
    pub addrs: Vec<String>,
    /// Anchor node: runs standing tasks, sends push, relays.
    pub anchor: bool,
    pub os: String,
    pub enrolled_at: i64,
    /// Owner signature over `enrollment_message(device_id, name, kind)`.
    pub enrollment_sig: String,
    pub revoked: bool,
    /// Owner signature over `revocation_message(device_id)` when revoked.
    pub revocation_sig: String,
    /// APNs device token (hex) for client devices that registered for push.
    pub push_token: String,
    /// "sandbox" | "production"
    pub push_env: String,
}

pub fn enrollment_message(device_id: &DeviceId, name: &str, kind: DeviceKind) -> Vec<u8> {
    let kind = match kind {
        DeviceKind::Node => "node",
        DeviceKind::Client => "client",
    };
    format!("orbit-enroll\n{}\n{}\n{}", device_id.as_str(), name, kind).into_bytes()
}

pub fn revocation_message(device_id: &DeviceId) -> Vec<u8> {
    format!("orbit-revoke\n{}", device_id.as_str()).into_bytes()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Desired {
    #[default]
    Running,
    Stopped,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServiceSpec {
    pub name: String,
    /// Node name the service is pinned to.
    pub node: String,
    pub runtime: Runtime,
    pub desired: Desired,
    /// Web UI URL; `{host}` is replaced with the node's reachable host.
    pub web_ui: String,
    /// Adapter instance id, if any.
    pub adapter: String,
    /// Optional HTTP health URL (`{host}` substitution as above).
    pub health_url: String,
    pub description: String,
    pub icon: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Runtime {
    /// A single Docker container managed via the Docker API.
    Docker {
        container: String,
        #[serde(default)]
        image: String,
        #[serde(default)]
        ports: Vec<String>,
        #[serde(default)]
        env: Vec<String>,
        #[serde(default)]
        volumes: Vec<String>,
    },
    /// A docker compose project (`docker compose -p <project> -f <file>`).
    Compose {
        file: String,
        #[serde(default)]
        project: String,
        /// Main service inside the compose project (for logs/metrics focus).
        #[serde(default)]
        main: String,
    },
    /// macOS launchd job.
    Launchd {
        label: String,
        #[serde(default)]
        plist: String,
    },
    /// Linux systemd unit.
    Systemd {
        unit: String,
        #[serde(default)]
        user: bool,
    },
    /// Arbitrary commands (e.g. `lms server start`).
    Command {
        start: String,
        stop: String,
        #[serde(default)]
        status: String,
        #[serde(default)]
        logs: String,
        #[serde(default)]
        update: String,
    },
}

impl Default for Runtime {
    fn default() -> Self {
        Runtime::Command {
            start: String::new(),
            stop: String::new(),
            status: String::new(),
            logs: String::new(),
            update: String::new(),
        }
    }
}

impl Runtime {
    pub fn kind(&self) -> &'static str {
        match self {
            Runtime::Docker { .. } => "docker",
            Runtime::Compose { .. } => "compose",
            Runtime::Launchd { .. } => "launchd",
            Runtime::Systemd { .. } => "systemd",
            Runtime::Command { .. } => "command",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdapterConfig {
    /// Adapter kind: "paperless" | "lmstudio" | "web".
    pub kind: String,
    /// Service this adapter talks to (empty for built-ins like `web`).
    pub service: String,
    /// Node the adapter runs on (defaults to the service's node).
    pub node: String,
    /// Kind-specific settings (e.g. `{"base_url": "http://127.0.0.1:8000"}`).
    /// Secret values are referenced by name (`"token_secret": "paperless_token"`) and
    /// resolved from the node-local secrets file, never stored in the log.
    pub settings: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsConfig {
    pub quick: TierConfig,
    pub work: TierConfig,
    /// Seconds of idle after which the on-demand work tier unloads.
    pub work_idle_unload_secs: u64,
    /// Embedding model for semantic search (`llm.embed`); empty = [`DEFAULT_EMBED_MODEL`].
    pub embed: String,
}

/// Multilingual (German, Japanese, …), small enough to stay loaded next to the chat models.
pub const DEFAULT_EMBED_MODEL: &str = "qwen3-embedding-0.6b";

impl ModelsConfig {
    pub fn embed_model(&self) -> &str {
        if self.embed.trim().is_empty() {
            DEFAULT_EMBED_MODEL
        } else {
            self.embed.trim()
        }
    }
}

impl Default for ModelsConfig {
    fn default() -> Self {
        ModelsConfig {
            quick: TierConfig {
                model: "google/gemma-4-26b-a4b".into(),
                resident: true,
                context: 32768,
            },
            work: TierConfig {
                model: "qwen/qwen3.8-27b".into(),
                resident: false,
                context: 65536,
            },
            work_idle_unload_secs: 600,
            embed: DEFAULT_EMBED_MODEL.into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TierConfig {
    /// Model identifier as known to the backend (LM Studio model key).
    pub model: String,
    /// Keep loaded (quick) vs load on demand (work).
    pub resident: bool,
    pub context: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Quick,
    Work,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PushConfig {
    pub apns_team_id: String,
    pub apns_key_id: String,
    /// App bundle id used as apns-topic.
    pub apns_topic: String,
    /// Secret name holding the .p8 key PEM on the anchor.
    pub apns_key_secret: String,
}

/// Live status of one service as reported by its node.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServiceState {
    pub name: String,
    pub node: String,
    pub runtime: String,
    pub state: RunState,
    pub desired: Desired,
    pub detail: String,
    pub cpu_pct: f64,
    pub mem_bytes: u64,
    pub since_unix: i64,
    pub health: String,
    pub web_ui: String,
    pub adapter: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Stopped,
    Starting,
    Failed,
    #[default]
    Unknown,
}

impl RunState {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunState::Running => "running",
            RunState::Stopped => "stopped",
            RunState::Starting => "starting",
            RunState::Failed => "failed",
            RunState::Unknown => "unknown",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "running" => RunState::Running,
            "stopped" => RunState::Stopped,
            "starting" => RunState::Starting,
            "failed" => RunState::Failed,
            _ => RunState::Unknown,
        }
    }
}
