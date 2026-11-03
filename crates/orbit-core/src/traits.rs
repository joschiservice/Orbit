//! The seams between crates. The agent composes concrete implementations:
//!
//! | Trait            | Implemented by                         | Used by                         |
//! |------------------|----------------------------------------|---------------------------------|
//! | `Adapter`        | orbit-adapters (paperless, lmstudio, web, nasa) | agent intent router, search |
//! | `IntentInvoker`  | orbit-agent (routes local/remote)      | assistant, scheduler, adapters  |
//! | `ConfigStore`    | orbit-config (Automerge + ed25519)     | agent, net auth, CLI, FFI       |
//! | `Notifier`       | orbit-push (APNs)                      | assistant scheduler             |
//! | `RpcHandler`     | orbit-assistant, orbit-agent built-ins | agent `Rpc` dispatch            |
//! | `KvStore`        | orbit-store (SQLite)                   | adapters, scheduler             |

use crate::error::Result;
use crate::events::EventBus;
use crate::identity::{DeviceId, DeviceKey};
use crate::intent::*;
use crate::model::{AdapterConfig, OrbitConfig, ServiceSpec, Tier};
use crate::paths::Secrets;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

// ---------------------------------------------------------------- adapters

/// Everything an adapter instance gets at construction.
#[derive(Clone)]
pub struct AdapterContext {
    /// Adapter instance id (key in `OrbitConfig.adapters`).
    pub id: String,
    pub config: AdapterConfig,
    /// The service it fronts, if any.
    pub service: Option<ServiceSpec>,
    pub node_name: String,
    pub secrets: Arc<Secrets>,
    pub events: EventBus,
    /// Call other intents (e.g. the web adapter is standalone; paperless may call llm.*).
    pub invoker: Arc<dyn IntentInvoker>,
    pub kv: Arc<dyn KvStore>,
    /// Current models config (tiers), for the LLM-serving adapter.
    pub config_snapshot: Arc<dyn Fn() -> Arc<OrbitConfig> + Send + Sync>,
    /// Node-local directory for adapter file caches: `ORBIT_HOME/cache` on an agent
    /// (see [`crate::paths::Paths::cache_dir`]). Adapters use a subdirectory named after
    /// their instance id (e.g. `cache/nasa/`) and create it on demand.
    pub cache_dir: std::path::PathBuf,
}

#[async_trait]
pub trait Adapter: Send + Sync {
    /// Instance id.
    fn id(&self) -> &str;
    /// "paperless" | "lmstudio" | "web"
    fn kind(&self) -> &str;
    fn intents(&self) -> Vec<IntentDef>;
    fn events(&self) -> Vec<EventDef> {
        vec![]
    }
    /// Execute an intent this adapter declared. Permission checks already happened.
    async fn invoke(
        &self,
        ctx: &IntentCtx,
        intent: &str,
        input: serde_json::Value,
    ) -> Result<serde_json::Value>;
    async fn glance(&self) -> Option<Glance> {
        None
    }
    /// Contribute to cross-service search (command palette).
    async fn search(&self, _query: &str, _limit: usize) -> Result<Vec<SearchHit>> {
        Ok(vec![])
    }
    /// Long-running background work (pollers that emit events). Returns when cancelled.
    async fn run(self: Arc<Self>) {}
}

pub trait AdapterFactory: Send + Sync {
    fn kind(&self) -> &str;
    fn build(&self, ctx: AdapterContext) -> anyhow::Result<Arc<dyn Adapter>>;
}

// ---------------------------------------------------------------- intents

#[async_trait]
pub trait IntentInvoker: Send + Sync {
    /// Invoke an intent wherever it is served (local adapter, built-in, or a remote
    /// node). Enforces permissions for automated callers.
    async fn invoke(
        &self,
        ctx: IntentCtx,
        intent: &str,
        input: serde_json::Value,
    ) -> Result<serde_json::Value>;
    /// All intents currently reachable (this node + online peers).
    async fn list(&self) -> Vec<IntentDef>;
    async fn list_events(&self) -> Vec<EventDef> {
        vec![]
    }
}

// ---------------------------------------------------------------- config log

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignedChange {
    /// Automerge change hash (32 bytes).
    pub hash: Vec<u8>,
    /// Raw Automerge change bytes.
    pub change: Vec<u8>,
    pub author: DeviceId,
    /// ed25519 signature by `author` over `hash`.
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    /// Set a JSON value at a path; intermediate maps are created.
    Set {
        path: Vec<String>,
        value: serde_json::Value,
    },
    Delete {
        path: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfigEdit {
    pub ops: Vec<EditOp>,
    /// Human description stored with the change ("start paperless").
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MergeReport {
    pub accepted: u32,
    pub rejected: u32,
    pub reasons: Vec<String>,
}

/// Concurrent edits to the same field that Automerge resolved by picking a winner.
/// Shown in the app so the user can confirm or pick the other value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conflict {
    pub path: Vec<String>,
    /// The value currently in effect.
    pub winner: serde_json::Value,
    /// All concurrent values with their authors (device names when known).
    pub candidates: Vec<ConflictValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConflictValue {
    pub value: serde_json::Value,
    pub author: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangeInfo {
    pub hash: String,
    pub author: String,
    pub author_name: String,
    pub ts_ms: i64,
    pub message: String,
}

pub trait ConfigStore: Send + Sync {
    fn snapshot(&self) -> Arc<OrbitConfig>;
    /// Watch for materialized config changes (local edits and merges).
    fn watch(&self) -> tokio::sync::watch::Receiver<Arc<OrbitConfig>>;
    /// Apply a local edit, signed with this device's key. Works offline.
    fn edit(&self, edit: ConfigEdit) -> Result<()>;
    fn known_hashes(&self) -> Vec<Vec<u8>>;
    /// Signed changes the peer (who knows `known`) is missing.
    fn missing_for(&self, known: &[Vec<u8>]) -> Vec<SignedChange>;
    /// Verify and merge remote changes (signature + author enrolled).
    fn merge(&self, changes: Vec<SignedChange>) -> Result<MergeReport>;
    fn conflicts(&self) -> Vec<Conflict>;
    fn history(&self, limit: usize) -> Vec<ChangeInfo>;
    fn device_id(&self) -> DeviceId;
}

/// Owner-side operations (only possible where `owner.key` exists).
pub trait OwnerOps {
    fn owner_key(&self) -> Option<&DeviceKey>;
}

// ---------------------------------------------------------------- notifications

#[async_trait]
pub trait Notifier: Send + Sync {
    /// Deliver to all registered client devices. Errors are per-device in the result.
    async fn notify(&self, n: Notification) -> Result<NotifyReport>;
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NotifyReport {
    pub delivered: u32,
    pub failed: u32,
    pub errors: Vec<String>,
}

// ---------------------------------------------------------------- rpc

#[derive(Debug, Clone)]
pub struct RpcCtx {
    /// TLS-authenticated peer.
    pub peer: DeviceId,
    /// Peer is an enrolled device (false only for `enroll.join`).
    pub enrolled: bool,
}

#[async_trait]
pub trait RpcHandler: Send + Sync {
    /// Method names (exact) or prefixes ending in `.` this handler serves.
    fn methods(&self) -> Vec<String>;
    async fn call(
        &self,
        ctx: &RpcCtx,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value>;
}

// ---------------------------------------------------------------- kv

#[async_trait]
pub trait KvStore: Send + Sync {
    async fn get(&self, namespace: &str, key: &str) -> Option<serde_json::Value>;
    async fn put(&self, namespace: &str, key: &str, value: serde_json::Value);
    async fn delete(&self, namespace: &str, key: &str);
}

// ---------------------------------------------------------------- llm

/// Input/output of the internal `llm.chat` intent (OpenAI-compatible shape).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatRequest {
    pub tier: Option<Tier>,
    pub messages: Vec<ChatMessage>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    /// JSON Schema for structured output (`response_format: json_schema`).
    pub json_schema: Option<serde_json::Value>,
    /// Images as data URLs for multimodal work-tier reads.
    pub images: Vec<String>,
    /// When set, the serving adapter streams and emits [`LLM_PROGRESS`] events
    /// ([`LlmProgress`]) carrying this id while it works.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    /// Use this model instead of the tier's (the user forced one). It loads on demand
    /// and unloads after the work tier's idle time unless it is the quick tier's model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Input of the internal `llm.embed` intent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbedRequest {
    pub texts: Vec<String>,
    /// "document" (stored text) | "query" (a search; instruction-tuned models get their
    /// query prompt).
    pub kind: String,
}

/// Output of `llm.embed`: one vector per text, in order.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbedResponse {
    pub model: String,
    pub dims: usize,
    pub vectors: Vec<Vec<f32>>,
}

/// Most texts one `llm.embed` call takes, and the longest text (chars) it embeds.
pub const EMBED_MAX_TEXTS: usize = 64;
pub const EMBED_MAX_CHARS: usize = 8000;

/// The text sent to the embedding model. Qwen3-Embedding expects queries as
/// `Instruct: …\nQuery:…` and documents as they are.
pub fn embed_input(model: &str, kind: &str, text: &str) -> String {
    let text: String = text.chars().take(EMBED_MAX_CHARS).collect();
    if kind == "query" && model.to_ascii_lowercase().contains("qwen3-embedding") {
        format!("Instruct: Given a search query, retrieve the emails and documents that answer it\nQuery:{text}")
    } else {
        text
    }
}

/// One chat model a node can run (`llm.models`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmModel {
    pub id: String,
    pub title: String,
    pub loaded: bool,
    pub size_bytes: u64,
    /// Accepts images.
    pub vision: bool,
}

/// Event emitted while a streamed `llm.chat` runs.
pub const LLM_PROGRESS: &str = "llm.progress";

/// Payload of [`LLM_PROGRESS`]. Throttled; every stage change is sent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmProgress {
    pub stream_id: String,
    /// "loading" (model being loaded) | "reading" (prompt processing, before the first
    /// token) | "thinking" (reasoning tokens) | "writing" (reply tokens)
    pub stage: String,
    pub model: String,
    /// Reply so far (reasoning removed).
    pub text: String,
    /// The last few hundred chars of reasoning, while thinking.
    pub reasoning: String,
    /// Load progress 0..1 when known.
    pub progress: Option<f32>,
}

/// The string value of `"key"` in a JSON object that is still being written: the
/// decoded characters so far, or `None` before the key's string has started.
pub fn partial_json_string(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut from = 0;
    while let Some(i) = text[from..].find(&needle) {
        let rest = text[from + i + needle.len()..].trim_start();
        from += i + needle.len();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let rest = rest.trim_start().strip_prefix('"')?;
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(out),
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => {}
                    Some('u') => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if hex.len() < 4 {
                            break;
                        }
                        if let Some(ch) =
                            u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)
                        {
                            out.push(ch);
                        }
                    }
                    Some(other) => out.push(other),
                    None => break,
                },
                c => out.push(c),
            }
        }
        return Some(out);
    }
    None
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// "system" | "user" | "assistant"
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn system(c: impl Into<String>) -> Self {
        ChatMessage {
            role: "system".into(),
            content: c.into(),
        }
    }
    pub fn user(c: impl Into<String>) -> Self {
        ChatMessage {
            role: "user".into(),
            content: c.into(),
        }
    }
    pub fn assistant(c: impl Into<String>) -> Self {
        ChatMessage {
            role: "assistant".into(),
            content: c.into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatResponse {
    pub content: String,
    pub model: String,
    pub tier: Option<Tier>,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub duration_ms: u64,
}

// ---------------------------------------------------------------- permissions & audit

/// Consulted by the intent router on the *entry* node of every call (the node where
/// the caller's request first arrives). Forwarded node-to-node calls carry the
/// caller and approval id; peers are enrolled devices and trusted to have checked.
///
/// Rules: `User`/`System` callers are allowed. Automated callers (`Assistant`, `Task`,
/// `Mcp`): read runs freely; write needs a valid approval or a matching grant;
/// destructive always needs an approval. When approval is needed the gate creates a
/// pending `Approval` and returns `ErrorCode::ApprovalRequired` with its id.
#[async_trait]
pub trait PermissionGate: Send + Sync {
    async fn authorize(
        &self,
        ctx: &IntentCtx,
        def: &IntentDef,
        input: &serde_json::Value,
    ) -> Result<()>;
    /// Append to the audit log (called for automated callers and all write/destructive calls).
    async fn record(
        &self,
        ctx: &IntentCtx,
        def: &IntentDef,
        input: &serde_json::Value,
        outcome: &Result<serde_json::Value>,
    );
}

#[cfg(test)]
mod partial_json_tests {
    use super::partial_json_string as p;

    #[test]
    fn partial_strings() {
        assert_eq!(
            p(r#"{"kind":"answer_directly","answer":"Hi th"#, "answer").as_deref(),
            Some("Hi th")
        );
        assert_eq!(
            p(r#"{"answer": "a\"b\nc\u00e9", "x":1}"#, "answer").as_deref(),
            Some("a\"b\nc\u{e9}")
        );
        assert_eq!(
            p(r#"{"answer":"ends with \"#, "answer").as_deref(),
            Some("ends with ")
        );
        assert_eq!(p(r#"{"answer":"\u00"#, "answer").as_deref(), Some(""));
        assert_eq!(p(r#"{"kind":"one_off","answer"#, "answer"), None);
        assert_eq!(p(r#"{"answer": null}"#, "answer"), None);
        // A key name inside another value does not count.
        assert_eq!(
            p(r#"{"why":"\"answer\" later","answer":"yes"}"#, "answer").as_deref(),
            Some("yes")
        );
    }
}
