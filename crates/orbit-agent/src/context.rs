use crate::mesh::Mesh;
use orbit_core::paths::{AgentSettings, Paths, Secrets};
use orbit_core::{ConfigStore, DeviceId, DeviceKey, EventBus, IntentInvoker, KvStore, OrbitConfig};
use orbit_services::ServiceManager;
use orbit_store::Store;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Everything a plugin (assistant, scheduler, adapters wiring...) needs from the
/// running agent. Cheap to clone.
#[derive(Clone)]
pub struct AgentContext {
    pub node_name: String,
    pub device_id: DeviceId,
    pub device_key: DeviceKey,
    /// Present only on the owner's primary node (`owner.key`).
    pub owner_key: Option<DeviceKey>,
    pub paths: Paths,
    pub settings: Arc<AgentSettings>,
    pub secrets: Arc<Secrets>,
    pub config: Arc<dyn ConfigStore>,
    /// Routes intents locally or to peers; enforces permissions on entry.
    pub invoker: Arc<dyn IntentInvoker>,
    pub events: EventBus,
    pub store: Store,
    pub kv: Arc<dyn KvStore>,
    pub services: ServiceManager,
    /// Connections to the other nodes.
    pub mesh: Arc<Mesh>,
    /// Cancelled on agent shutdown.
    pub shutdown: CancellationToken,
    /// The assistant runtime when the agent was built with it.
    pub assistant: Option<Arc<orbit_assistant::AssistantRuntime>>,
}

impl AgentContext {
    pub fn config_snapshot(&self) -> Arc<OrbitConfig> {
        self.config.snapshot()
    }

    /// This node is the anchor (agent.toml `anchor`, or the config device record).
    pub fn is_anchor(&self) -> bool {
        self.settings.anchor
            || self
                .config
                .snapshot()
                .device(&self.device_id)
                .map(|d| d.anchor)
                .unwrap_or(false)
    }
}
