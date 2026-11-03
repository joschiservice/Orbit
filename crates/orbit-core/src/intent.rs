//! Intents, events and the data that flows through them.

use crate::identity::DeviceId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Read,
    Write,
    Destructive,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntentDef {
    /// Dotted name: `<adapter-kind>.<verb>` e.g. `paperless.search`, `orbit.service.start`.
    pub name: String,
    pub title: String,
    pub description: String,
    pub permission: Permission,
    pub input_schema: serde_json::Value,
    pub output_schema: serde_json::Value,
    /// Filled in by the agent that serves the intent.
    #[serde(default)]
    pub node: String,
    /// Adapter instance id providing it ("" for agent built-ins).
    #[serde(default)]
    pub adapter: String,
    /// Hidden from the palette/assistant (internal plumbing like `llm.chat`).
    #[serde(default)]
    pub internal: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventDef {
    /// e.g. `paperless.document_added`
    pub name: String,
    pub description: String,
    pub payload_schema: serde_json::Value,
    #[serde(default)]
    pub node: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    pub name: String,
    pub node: String,
    pub ts_ms: i64,
    pub payload: serde_json::Value,
}

impl Event {
    pub fn new(
        name: impl Into<String>,
        node: impl Into<String>,
        payload: serde_json::Value,
    ) -> Self {
        Event {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.into(),
            node: node.into(),
            ts_ms: crate::now_ms(),
            payload,
        }
    }
}

/// Who is invoking an intent. Determines permission handling:
/// * `User`: the human acted directly (app, CLI, Shortcuts). Everything allowed.
/// * `Assistant` / `Task` / `Mcp`: read runs freely; write needs an approval or a
///   standing grant; destructive always needs an approval.
/// * `System`: agent-internal plumbing (e.g. `llm.chat`, adapter-to-adapter). Allowed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Caller {
    User {
        device: DeviceId,
    },
    Assistant {
        device: DeviceId,
        conversation_id: String,
    },
    Task {
        task_id: String,
    },
    Mcp {
        device: DeviceId,
        client: String,
    },
    System,
}

impl Caller {
    pub fn is_automated(&self) -> bool {
        matches!(
            self,
            Caller::Assistant { .. } | Caller::Task { .. } | Caller::Mcp { .. }
        )
    }
    pub fn label(&self) -> String {
        match self {
            Caller::User { device } => format!("user:{}", device.short()),
            Caller::Assistant {
                conversation_id, ..
            } => format!("assistant:{conversation_id}"),
            Caller::Task { task_id } => format!("task:{task_id}"),
            Caller::Mcp { client, .. } => format!("mcp:{client}"),
            Caller::System => "system".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct IntentCtx {
    pub caller: Caller,
    /// Approval id granted by the user for this specific call, if any.
    pub approval_id: Option<String>,
}

impl IntentCtx {
    pub fn system() -> Self {
        IntentCtx {
            caller: Caller::System,
            approval_id: None,
        }
    }
    pub fn user(device: DeviceId) -> Self {
        IntentCtx {
            caller: Caller::User { device },
            approval_id: None,
        }
    }
}

/// A live card on the topology view for a service.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Glance {
    pub service: String,
    pub adapter: String,
    pub title: String,
    /// One-line status, e.g. "1,284 documents · 3 in inbox".
    pub summary: String,
    pub metrics: Vec<GlanceMetric>,
    /// "ok" | "warn" | "error"
    pub level: String,
    pub updated_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GlanceMetric {
    pub label: String,
    pub value: String,
}

/// A cross-service search result (command palette).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchHit {
    pub id: String,
    pub title: String,
    pub snippet: String,
    /// "document" | "service" | "intent" | "model" | "task" ...
    pub kind: String,
    pub service: String,
    pub node: String,
    /// Deep link in the service's web UI.
    pub url: String,
    pub score: f64,
    /// Intent + input to open/act on this hit natively, if any.
    pub open_intent: String,
    pub open_input: serde_json::Value,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Notification {
    pub title: String,
    pub body: String,
    /// Deep link (service web URL or `orbit://...`).
    pub url: String,
    pub task_id: String,
    /// Thread / collapse id for grouping.
    pub thread: String,
}
