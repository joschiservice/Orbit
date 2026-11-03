//! Anchor-only RPCs for ambient mode: `ambient.feed` and `notifications.list`
//! (see ARCHITECTURE.md "Ambient mode"). Registered on the anchor only, so other nodes
//! forward them there.
//!
//! The feed is assembled from independent sources that run concurrently, each with a
//! short timeout; a failing or slow source contributes nothing instead of failing the
//! whole feed.

use crate::agent::Core;
use async_trait::async_trait;
use chrono::TimeZone;
use orbit_core::{
    now_ms, Approval, IntentCtx, IntentInvoker, OrbitError, Result, RpcCtx, RpcHandler, TaskSpec,
    TaskState, Trigger,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Weak;
use std::time::Duration;

const DAY_MS: i64 = 24 * 3600 * 1000;
/// Per-source budget; the feed as a whole stays well under ~300 ms.
const SOURCE_TIMEOUT: Duration = Duration::from_millis(250);
/// Per-peer metrics budget (inside the node source).
const PEER_METRICS_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_APPROVALS: usize = 10;
const MAX_NOTIFICATIONS: usize = 10;
const MAX_UPCOMING: usize = 5;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AmbientFeed {
    pub generated_ms: i64,
    /// Ordered by importance; the client rotates through them.
    pub items: Vec<AmbientItem>,
    pub status: AmbientStatus,
    /// `nasa.today`, or null when the nasa adapter is missing or fails.
    pub image: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AmbientItem {
    pub id: String,
    /// "approval" | "notification" | "upcoming" | "fact" | "status"
    pub kind: String,
    pub kicker: String,
    pub text: String,
    pub ts_ms: i64,
    pub source: ItemSource,
    pub actions: Vec<ItemAction>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ItemSource {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ItemAction {
    pub label: String,
    /// "approve" | "deny" | "open_url" | "open_task" | "open_approval"
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AmbientStatus {
    pub nodes_online: u32,
    pub nodes_total: u32,
    pub approvals_pending: u32,
    pub quick_model_available: bool,
    pub nodes: Vec<AmbientNode>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AmbientNode {
    pub name: String,
    pub online: bool,
    /// 0 when unknown (offline or no sample in time).
    pub cpu_pct: f64,
    pub mem_pct: f64,
}

/// `ambient.feed` and `notifications.list` (registered on the anchor only).
pub struct AnchorRpc {
    core: Weak<Core>,
}

impl AnchorRpc {
    pub(crate) fn new(core: Weak<Core>) -> Self {
        AnchorRpc { core }
    }
}

#[async_trait]
impl RpcHandler for AnchorRpc {
    fn methods(&self) -> Vec<String> {
        vec!["ambient.feed".into(), "notifications.list".into()]
    }

    async fn call(&self, _ctx: &RpcCtx, method: &str, params: Value) -> Result<Value> {
        let core = self
            .core
            .upgrade()
            .ok_or_else(|| OrbitError::unavailable("agent is shutting down"))?;
        match method {
            "ambient.feed" => Ok(serde_json::to_value(core.ambient_feed().await)?),
            "notifications.list" => {
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50)
                    .clamp(1, 500) as usize;
                let since = params.get("since_ms").and_then(Value::as_i64);
                let list = crate::notify::list(&core.store, limit, since)
                    .await
                    .map_err(|e| OrbitError::internal(format!("notifications.list: {e:#}")))?;
                Ok(serde_json::to_value(list)?)
            }
            _ => Err(OrbitError::not_found(format!("unknown method {method}"))),
        }
    }
}

async fn within<T: Default>(what: &str, f: impl std::future::Future<Output = T>) -> T {
    match tokio::time::timeout(SOURCE_TIMEOUT, f).await {
        Ok(v) => v,
        Err(_) => {
            tracing::debug!("ambient.feed: {what} timed out");
            T::default()
        }
    }
}

impl Core {
    /// Assemble the ambient feed. Never fails: every source degrades to empty.
    pub(crate) async fn ambient_feed(&self) -> AmbientFeed {
        let now = now_ms();
        let (approvals, notifications, upcoming, nodes, models, image) = tokio::join!(
            within("approvals", self.feed_approvals()),
            within("notifications", self.feed_notifications(now)),
            within("upcoming", self.feed_upcoming(now)),
            self.feed_nodes(),
            within("models", async { Some(self.models_status().await) }),
            within("image", self.feed_image()),
        );
        let cfg = self.config.snapshot();
        let quick_available = models
            .as_ref()
            .and_then(|m| m.pointer("/quick/available"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut items: Vec<AmbientItem> = approvals.iter().map(approval_item).collect();

        // Status: only when something is wrong.
        for n in nodes.iter().filter(|n| !n.online) {
            items.push(AmbientItem {
                id: format!("status:node:{}", n.name),
                kind: "status".into(),
                kicker: "Status".into(),
                text: format!("{} is offline.", n.name),
                ts_ms: now,
                source: ItemSource {
                    node: Some(n.name.clone()),
                    ..Default::default()
                },
                actions: vec![],
            });
        }
        // The quick model is "wrong" only when one is expected: an LLM adapter is configured.
        let expects_model = cfg
            .adapters
            .values()
            .any(|a| a.kind == "lmstudio" || a.kind == "ollama");
        if models.is_some() && expects_model && !quick_available {
            items.push(AmbientItem {
                id: "status:model:quick".into(),
                kind: "status".into(),
                kicker: "Status".into(),
                text: "The quick model is offline, so checks that need it are waiting.".into(),
                ts_ms: now,
                source: ItemSource::default(),
                actions: vec![],
            });
        }

        // Approval pushes ("Orbit wants to …") duplicate the approval items.
        items.extend(
            notifications
                .iter()
                .filter(|n| !n.url.starts_with("orbit://approvals/"))
                .map(|n| {
                    let task_title = (!n.task_id.is_empty())
                        .then(|| cfg.tasks.get(&n.task_id).map(|t| t.title.clone()))
                        .flatten()
                        .filter(|t| !t.is_empty());
                    notification_item(n, task_title)
                }),
        );
        items.extend(upcoming.iter().map(|(t, at)| upcoming_item(t, *at, now)));

        let image_v = image.clone();
        if let Some(fact) = image
            .as_ref()
            .and_then(|i| i.get("fact"))
            .and_then(Value::as_str)
            .filter(|f| !f.trim().is_empty())
        {
            let img = image.as_ref().unwrap();
            let date_ms = img
                .get("date")
                .and_then(Value::as_str)
                .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .and_then(|d| chrono::Local.from_local_datetime(&d).earliest())
                .map(|d| d.timestamp_millis())
                .unwrap_or(now);
            items.push(AmbientItem {
                id: format!(
                    "fact:{}",
                    img.get("id").and_then(Value::as_str).unwrap_or("")
                ),
                kind: "fact".into(),
                kicker: "About this image".into(),
                text: fact.trim().to_string(),
                ts_ms: date_ms,
                source: ItemSource::default(),
                actions: vec![],
            });
        }

        AmbientFeed {
            generated_ms: now,
            items,
            status: AmbientStatus {
                nodes_online: nodes.iter().filter(|n| n.online).count() as u32,
                nodes_total: nodes.len() as u32,
                approvals_pending: approvals.len() as u32,
                quick_model_available: quick_available,
                nodes,
            },
            image: image_v,
        }
    }

    async fn feed_approvals(&self) -> Vec<Approval> {
        let Some(rt) = self.assistant.get() else {
            return vec![];
        };
        match rt.approvals().list(Some("pending"), MAX_APPROVALS).await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("ambient.feed: approvals: {e}");
                vec![]
            }
        }
    }

    async fn feed_notifications(&self, now: i64) -> Vec<crate::notify::NotificationRecord> {
        crate::notify::list(&self.store, MAX_NOTIFICATIONS, Some(now - DAY_MS))
            .await
            .unwrap_or_else(|e| {
                tracing::debug!("ambient.feed: notifications: {e:#}");
                vec![]
            })
    }

    /// Armed time-triggered tasks whose next run is within 24 h, soonest first.
    async fn feed_upcoming(&self, now: i64) -> Vec<(TaskSpec, i64)> {
        let cfg = self.config.snapshot();
        let armed: Vec<TaskSpec> = cfg
            .tasks
            .values()
            .filter(|t| t.state == TaskState::Armed && !matches!(t.trigger, Trigger::Event { .. }))
            .cloned()
            .collect();
        let rt = self.assistant.get().cloned();
        let mut out = vec![];
        for t in armed {
            let next = match &rt {
                Some(rt) => rt.next_run_ms(&t, now).await,
                None => orbit_assistant::scheduler::next_run_after(&t, &Default::default(), now),
            };
            if let Some(at) = next.filter(|at| *at - now <= DAY_MS) {
                out.push((t, at));
            }
        }
        out.sort_by_key(|(_, at)| *at);
        out.truncate(MAX_UPCOMING);
        out
    }

    /// This node and every known peer, with CPU/memory where a sample arrives in time.
    async fn feed_nodes(&self) -> Vec<AmbientNode> {
        let me = async {
            let m = tokio::time::timeout(PEER_METRICS_TIMEOUT, self.node_metrics())
                .await
                .ok();
            node_view(&self.node_name, true, m.as_ref())
        };
        let peers = self.mesh.nodes();
        let mesh = &self.mesh;
        let others = futures::future::join_all(peers.into_iter().map(|p| async move {
            let m = if p.online {
                match mesh.conn(&p.name).await {
                    Ok(c) => tokio::time::timeout(PEER_METRICS_TIMEOUT, c.metrics())
                        .await
                        .ok()
                        .and_then(|r| r.ok()),
                    Err(_) => None,
                }
            } else {
                None
            };
            node_view(&p.name, p.online, m.as_ref())
        }));
        let (me, others) = tokio::join!(me, others);
        let mut out = vec![me];
        out.extend(others);
        out
    }

    /// `nasa.today` when some reachable node serves it.
    async fn feed_image(&self) -> Option<Value> {
        if !self.all_intents().iter().any(|d| d.name == "nasa.today") {
            return None;
        }
        match self
            .router
            .invoke(IntentCtx::system(), "nasa.today", json!({}))
            .await
        {
            Ok(v) if v.is_object() => Some(v),
            Ok(_) => None,
            Err(e) => {
                tracing::debug!("ambient.feed: nasa.today: {}", e.message);
                None
            }
        }
    }
}

fn node_view(name: &str, online: bool, m: Option<&orbit_proto::MetricsSample>) -> AmbientNode {
    let (cpu, mem) = match m {
        Some(m) => (
            round1(m.cpu_pct),
            if m.mem_total > 0 {
                round1(m.mem_used as f64 * 100.0 / m.mem_total as f64)
            } else {
                0.0
            },
        ),
        None => (0.0, 0.0),
    };
    AmbientNode {
        name: name.to_string(),
        online,
        cpu_pct: cpu,
        mem_pct: mem,
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// "HH:MM" in the anchor's local time.
fn hhmm(ms: i64) -> String {
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|d| d.format("%H:%M").to_string())
        .unwrap_or_default()
}

/// "Today" / "Tomorrow" / weekday for a time relative to `now` (local time).
fn day_label(ms: i64, now: i64) -> String {
    let (Some(d), Some(n)) = (
        chrono::Local.timestamp_millis_opt(ms).single(),
        chrono::Local.timestamp_millis_opt(now).single(),
    ) else {
        return String::new();
    };
    let days = (d.date_naive() - n.date_naive()).num_days();
    match days {
        0 => "Today".into(),
        1 => "Tomorrow".into(),
        _ => d.format("%A").to_string(),
    }
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        // Keep acronyms ("NAS", "URL") as they are.
        Some(f) if !c.clone().next().is_some_and(|x| x.is_uppercase()) => {
            f.to_lowercase().collect::<String>() + c.as_str()
        }
        Some(f) => f.to_string() + c.as_str(),
        None => String::new(),
    }
}

/// The approval summary as a question ("Okay to restart paperless?").
pub fn approval_question(a: &Approval) -> String {
    let s = a.summary.trim();
    if s.is_empty() {
        return format!("Okay to run {}?", a.intent);
    }
    if s.ends_with('?') {
        return s.to_string();
    }
    // The gate's default summary is "<Title>: <intent> <json input>".
    let (head, detail) = match s.split_once(": ") {
        Some((h, rest)) if rest.starts_with(&a.intent) => {
            let vals: Vec<String> = a
                .input
                .as_object()
                .map(|m| {
                    m.values()
                        .filter_map(|v| match v {
                            Value::String(s) if !s.is_empty() && s.chars().count() <= 40 => {
                                Some(s.clone())
                            }
                            Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        })
                        .take(2)
                        .collect()
                })
                .unwrap_or_default();
            (
                h,
                if vals.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", vals.join(", "))
                },
            )
        }
        _ => (s, String::new()),
    };
    let mut head = head.trim().trim_end_matches(['.', '!']).to_string();
    for p in [
        "Orbit wants to ",
        "Orbit would like to ",
        "I want to ",
        "I'd like to ",
        "Wants to ",
    ] {
        if let Some(rest) = head.strip_prefix(p) {
            head = rest.to_string();
            break;
        }
    }
    format!("Okay to {}{detail}?", lower_first(&head))
}

fn approval_item(a: &Approval) -> AmbientItem {
    let aid = Some(a.id.clone());
    AmbientItem {
        id: format!("approval:{}", a.id),
        kind: "approval".into(),
        kicker: "Waiting for you".into(),
        text: approval_question(a),
        ts_ms: a.created_ms,
        source: ItemSource {
            approval_id: aid.clone(),
            task_id: (!a.task_id.is_empty()).then(|| a.task_id.clone()),
            ..Default::default()
        },
        actions: vec![
            ItemAction {
                label: "Approve".into(),
                kind: "approve".into(),
                approval_id: aid.clone(),
                ..Default::default()
            },
            ItemAction {
                label: "Deny".into(),
                kind: "deny".into(),
                approval_id: aid,
                ..Default::default()
            },
        ],
    }
}

/// kicker "<task title, else notification title> · HH:MM" (or "Orbit · HH:MM" when the
/// title is already the text); text is the body, or the title when the body is empty.
fn notification_item(
    n: &crate::notify::NotificationRecord,
    task_title: Option<String>,
) -> AmbientItem {
    let body = n.body.trim();
    let title = n.title.trim();
    let (label, text) = if body.is_empty() {
        (
            task_title.unwrap_or_else(|| "Orbit".into()),
            title.to_string(),
        )
    } else {
        (
            task_title.unwrap_or_else(|| {
                if title.is_empty() {
                    "Orbit".into()
                } else {
                    title.to_string()
                }
            }),
            body.to_string(),
        )
    };
    let task_id = (!n.task_id.is_empty()).then(|| n.task_id.clone());
    let mut actions = vec![];
    if !n.url.trim().is_empty() {
        actions.push(ItemAction {
            label: "Open".into(),
            kind: "open_url".into(),
            url: Some(n.url.trim().to_string()),
            ..Default::default()
        });
    }
    if let Some(t) = &task_id {
        actions.push(ItemAction {
            label: "Task".into(),
            kind: "open_task".into(),
            task_id: Some(t.clone()),
            ..Default::default()
        });
    }
    AmbientItem {
        id: format!("notification:{}", n.id),
        kind: "notification".into(),
        kicker: format!("{label} · {}", hhmm(n.ts_ms)),
        text,
        ts_ms: n.ts_ms,
        source: ItemSource {
            task_id,
            ..Default::default()
        },
        actions,
    }
}

/// Third-person verb → first person ("checks" → "check", "notifies" → "notify").
fn base_verb(w: &str) -> String {
    let lw = w.to_lowercase();
    if lw == "is" || lw == "has" || lw.len() < 4 {
        return match lw.as_str() {
            "is" => "be".into(),
            "has" => "have".into(),
            _ => w.to_string(),
        };
    }
    if let Some(stem) = w.strip_suffix("ies") {
        return format!("{stem}y");
    }
    for suf in ["ches", "shes", "sses", "xes", "zes"] {
        if w.ends_with(suf) {
            return w[..w.len() - 2].to_string();
        }
    }
    match w.strip_suffix('s') {
        Some(stem) if !stem.ends_with('s') => stem.to_string(),
        _ => w.to_string(),
    }
}

/// One sentence for a person: "I'll check paperless for anything new from your landlord."
pub fn upcoming_text(t: &TaskSpec) -> String {
    // First sentence: up to a '.', '!' or '?' followed by whitespace or the end.
    let ex = t.explanation.trim();
    let mut end = ex.len();
    let mut it = ex.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if matches!(c, '.' | '!' | '?') && it.peek().is_none_or(|(_, n)| n.is_whitespace()) {
            end = i;
            break;
        }
    }
    let first = ex[..end].trim().to_string();
    let lower = first.to_lowercase();
    if lower.starts_with("i'll ") || lower.starts_with("i will ") {
        return format!("{first}.");
    }
    // "Every weekday at 08:00 Orbit searches Paperless … and notifies you …"
    if let Some(i) = first.find("Orbit ") {
        let rest = &first[i + "Orbit ".len()..];
        let mut words: Vec<String> = rest.split(' ').map(String::from).collect();
        if let Some(w) = words.first_mut() {
            *w = base_verb(w);
        }
        // A second verb right after "and" ("… and notifies you").
        for k in 1..words.len() {
            if words[k - 1] == "and"
                && words[k].ends_with('s')
                && words.get(k + 1).map(|s| s.as_str()) == Some("you")
            {
                words[k] = base_verb(&words[k]);
            }
        }
        let s = words.join(" ");
        if !s.trim().is_empty() {
            return format!("I'll {}.", s.trim());
        }
    }
    let title = t.title.trim();
    if title.is_empty() {
        "I'll run a standing task.".into()
    } else {
        format!("I'll run \u{201c}{title}\u{201d}.")
    }
}

fn upcoming_item(t: &TaskSpec, at: i64, now: i64) -> AmbientItem {
    let label = if at - now < 60_000 {
        "Now".to_string()
    } else {
        format!("{} · {}", day_label(at, now), hhmm(at))
    };
    AmbientItem {
        id: format!("upcoming:{}", t.id),
        kind: "upcoming".into(),
        kicker: label,
        text: upcoming_text(t),
        ts_ms: at,
        source: ItemSource {
            task_id: Some(t.id.clone()),
            ..Default::default()
        },
        actions: vec![ItemAction {
            label: "Task".into(),
            kind: "open_task".into(),
            task_id: Some(t.id.clone()),
            ..Default::default()
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approval(summary: &str, intent: &str, input: Value) -> Approval {
        serde_json::from_value(json!({
            "id": "ap_1", "intent": intent, "input": input, "permission": "write", "summary": summary,
            "caller": "task:t", "state": "pending", "created_ms": 1
        }))
        .unwrap()
    }

    #[test]
    fn approvals_as_questions() {
        let q = |s: &str| {
            approval_question(&approval(
                s,
                "orbit.service.restart",
                json!({"service": "paperless"}),
            ))
        };
        assert_eq!(q("Restart paperless"), "Okay to restart paperless?");
        assert_eq!(q("Restart paperless."), "Okay to restart paperless?");
        assert_eq!(
            q("Shall I restart paperless?"),
            "Shall I restart paperless?"
        );
        assert_eq!(
            q("Orbit wants to delete document 12"),
            "Okay to delete document 12?"
        );
        assert_eq!(
            q("Restart service: orbit.service.restart {\"service\":\"paperless\"}"),
            "Okay to restart service (paperless)?"
        );
        assert_eq!(q("NAS backup now"), "Okay to NAS backup now?");
        assert_eq!(q(""), "Okay to run orbit.service.restart?");
    }

    fn task(title: &str, explanation: &str) -> TaskSpec {
        serde_json::from_value(json!({
            "id": "t1", "title": title, "request": "", "explanation": explanation,
            "trigger": {"type": "cron", "expr": "0 8 * * *", "tz": ""},
            "check": {"intent": "", "input": {}, "condition": null},
            "action": {"type": "notify", "title": "x", "body": "y"},
            "end": {"type": "never"}, "state": "armed"
        }))
        .unwrap()
    }

    #[test]
    fn upcoming_sentences() {
        assert_eq!(
            upcoming_text(&task("x", "Every weekday at 08:00 Orbit searches Paperless for documents tagged inbox and notifies you with the count. It keeps running.")),
            "I'll search Paperless for documents tagged inbox and notify you with the count."
        );
        assert_eq!(
            upcoming_text(&task(
                "x",
                "Every morning Orbit checks paperless for anything new from your landlord."
            )),
            "I'll check paperless for anything new from your landlord."
        );
        assert_eq!(
            upcoming_text(&task(
                "x",
                "Every hour Orbit fetches https://shop.example/p/42. When the page changes…"
            )),
            "I'll fetch https://shop.example/p/42."
        );
        assert_eq!(
            upcoming_text(&task("x", "I'll water the plants.")),
            "I'll water the plants."
        );
        assert_eq!(
            upcoming_text(&task("Morning inbox", "")),
            "I'll run \u{201c}Morning inbox\u{201d}."
        );
        assert_eq!(base_verb("watches"), "watch");
        assert_eq!(base_verb("runs"), "run");
        assert_eq!(base_verb("is"), "be");
    }

    #[test]
    fn notification_kickers() {
        let n = crate::notify::NotificationRecord {
            id: "n1".into(),
            ts_ms: now_ms(),
            title: "Paperless".into(),
            body: "A new letter from your landlord arrived.".into(),
            url: "https://paperless.local/documents/12".into(),
            task_id: "t1".into(),
        };
        let it = notification_item(&n, Some("Landlord letters".into()));
        assert!(
            it.kicker.starts_with("Landlord letters · "),
            "{}",
            it.kicker
        );
        assert_eq!(it.kicker.len(), "Landlord letters · ".len() + 5);
        assert_eq!(it.text, "A new letter from your landlord arrived.");
        assert_eq!(it.actions[0].kind, "open_url");
        assert_eq!(
            it.actions[0].url.as_deref(),
            Some("https://paperless.local/documents/12")
        );
        assert_eq!(it.actions[1].kind, "open_task");
        let it = notification_item(
            &crate::notify::NotificationRecord {
                body: String::new(),
                task_id: String::new(),
                url: String::new(),
                ..n.clone()
            },
            None,
        );
        assert!(it.kicker.starts_with("Orbit · "));
        assert_eq!(it.text, "Paperless");
        assert!(it.actions.is_empty());
        let it = notification_item(
            &crate::notify::NotificationRecord {
                task_id: String::new(),
                ..n
            },
            None,
        );
        assert!(it.kicker.starts_with("Paperless · "));
        let v = serde_json::to_value(&it).unwrap();
        assert_eq!(v["source"], json!({}));
        assert!(v["actions"][0].get("approval_id").is_none());
    }
}
