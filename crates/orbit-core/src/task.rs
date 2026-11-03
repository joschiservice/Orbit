//! Standing tasks, approvals, grants and the audit log.
//!
//! The LLM compiles a request into a `TaskSpec` once; the deterministic scheduler on
//! the anchor runs it without the LLM (except optional fuzzy checks).

use crate::intent::Permission;
use crate::model::Tier;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskSpec {
    pub id: String,
    pub title: String,
    /// The original request in the user's words.
    pub request: String,
    /// The compiled task explained in plain words (shown before arming).
    pub explanation: String,
    pub trigger: Trigger,
    pub check: Check,
    #[serde(default)]
    pub fuzzy: Option<FuzzyCheck>,
    pub action: Action,
    pub end: End,
    pub state: TaskState,
    #[serde(default)]
    pub created_ms: i64,
    #[serde(default)]
    pub created_by: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Trigger {
    /// Fixed interval.
    Interval { every_secs: u64 },
    /// Cron expression with seconds field optional, e.g. "0 8 * * Mon-Fri" (local time of anchor).
    Cron {
        expr: String,
        #[serde(default)]
        tz: String,
    },
    /// React to an event (glob on event name) instead of polling.
    Event {
        name: String,
        #[serde(default)]
        filter: Option<Condition>,
    },
}

/// Deterministic part of the check: call an intent, then evaluate a condition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Check {
    /// Intent to call; may be empty for event triggers that only use the event payload.
    #[serde(default)]
    pub intent: String,
    /// Input; string values may reference the triggering event with `{{event.payload.x}}`.
    #[serde(default)]
    pub input: serde_json::Value,
    /// Condition over `{ "result": <intent output>, "event": <event>, "last": <previous result> }`.
    /// `None` means "always matches" (e.g. leave it entirely to the fuzzy check).
    #[serde(default)]
    pub condition: Option<Condition>,
}

/// A tiny, total condition language (no code execution).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Condition {
    /// Compare the value at a dotted path (`result.count`, `result.items.0.title`).
    Compare {
        path: String,
        cmp: Cmp,
        value: serde_json::Value,
    },
    /// Value at path is a string containing `needle` (case-insensitive).
    Contains {
        path: String,
        needle: String,
    },
    /// Value at path differs from the same path in `last` (first run: false).
    Changed {
        path: String,
    },
    Exists {
        path: String,
    },
    And {
        all: Vec<Condition>,
    },
    Or {
        any: Vec<Condition>,
    },
    Not {
        cond: Box<Condition>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cmp {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FuzzyCheck {
    /// Question for the LLM, answered yes/no over the check context.
    pub question: String,
    #[serde(default = "default_quick")]
    pub tier: Tier,
}

fn default_quick() -> Tier {
    Tier::Quick
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    /// Push notification; templates may use `{{result.x}}`, `{{event.payload.x}}`, `{{diff}}`, `{{fuzzy.reason}}`.
    Notify {
        title: String,
        body: String,
        #[serde(default)]
        url: String,
    },
    /// Call an intent (subject to permission: write needs a grant on the task).
    Intent {
        intent: String,
        input: serde_json::Value,
    },
    /// Create an approval request; on approval, run the inner intent.
    AskFirst {
        intent: String,
        input: serde_json::Value,
        prompt: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum End {
    AfterFirstMatch,
    OnDate { at_ms: i64 },
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Compiled, shown to the user, not running yet.
    Draft,
    Armed,
    Paused,
    /// End condition reached.
    Done,
}

/// Standing permission grant (lives in the config log).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    /// Intent name or glob (`paperless.*`).
    pub intent: String,
    /// Restrict to a task id ("" = any assistant/task caller).
    #[serde(default)]
    pub task_id: String,
    /// Maximum permission covered; never covers `destructive`.
    pub permission: Permission,
    pub created_ms: i64,
    #[serde(default)]
    pub expires_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalState {
    Pending,
    Approved,
    Denied,
    Expired,
}

/// A pending or decided approval request (node-local SQLite on the node that asked).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    pub id: String,
    pub intent: String,
    pub input: serde_json::Value,
    pub permission: Permission,
    /// Plain-words description of what will happen.
    pub summary: String,
    pub caller: String,
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub task_id: String,
    pub state: ApprovalState,
    pub created_ms: i64,
    #[serde(default)]
    pub decided_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: i64,
    pub ts_ms: i64,
    /// `Caller::label()`
    pub caller: String,
    pub intent: String,
    pub permission: Permission,
    pub input: serde_json::Value,
    /// "ok" | "error" | "denied" | "pending_approval"
    pub outcome: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub approval_id: String,
    pub node: String,
}

/// Assistant conversation transcript (one-off requests).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Conversation {
    pub id: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// "thinking" | "waiting_approval" | "waiting_model" | "done" | "error"
    pub status: String,
    pub messages: Vec<ChatItem>,
    /// Draft standing task compiled from the request, awaiting the user's "arm".
    pub draft_task: Option<TaskSpec>,
    pub pending_approvals: Vec<String>,
    /// Model the user picked for this conversation; empty = Auto (the quick and work tiers).
    pub model: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatItem {
    /// "user" | "assistant" | "step" (an intent call shown in the transcript)
    pub role: String,
    pub text: String,
    pub ts_ms: i64,
    pub intent: String,
    pub input: serde_json::Value,
    pub output: serde_json::Value,
    /// Links to source documents etc.
    pub links: Vec<Link>,
    pub tier: Option<Tier>,
    /// Model that wrote an assistant answer.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub title: String,
    pub url: String,
}

/// One execution of a standing task (anchor SQLite).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRun {
    pub task_id: String,
    pub ts_ms: i64,
    /// "no_match" | "matched" | "waiting_model" | "error" | "rate_limited"
    pub outcome: String,
    pub detail: String,
}
