//! One-off requests: routing, the agentic intent loop, document lookup and the
//! standing-task compiler. Conversations run in the background and are persisted.

use crate::clock::Clock;
use crate::db::Db;
use crate::llm::{is_unavailable, InvokerCell, JsonReply, Llm, Stream};
use crate::prompts;
use crate::scheduler::parse_cron;
use orbit_core::{
    glob_match, partial_json_string, Action, Caller, ChatItem, ChatMessage, Check, Conversation,
    DeviceId, End, ErrorCode, Event, EventBus, EventDef, FuzzyCheck, IntentCtx, IntentDef, Link,
    LlmProgress, OrbitError, Permission, Result, TaskSpec, TaskState, Tier, Trigger, LLM_PROGRESS,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct AssistantOptions {
    /// Maximum intent calls per request in the agent loop.
    pub max_steps: usize,
    /// Intent outputs fed back to the model are truncated to this many chars.
    pub max_output_chars: usize,
    /// Documents read in full for document questions.
    pub max_docs: usize,
    /// Backoff while the model tier is offline (doubles up to `model_backoff_max`).
    pub model_backoff: Duration,
    pub model_backoff_max: Duration,
    /// Give up (status `error`) after waiting this long for a model.
    pub max_model_wait: Duration,
}

impl Default for AssistantOptions {
    fn default() -> Self {
        AssistantOptions {
            max_steps: 8,
            max_output_chars: 4000,
            max_docs: 3,
            model_backoff: Duration::from_secs(5),
            model_backoff_max: Duration::from_secs(120),
            max_model_wait: Duration::from_secs(6 * 3600),
        }
    }
}

/// Router output (quick tier).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Route {
    pub kind: String,
    pub intents: Vec<String>,
    pub answer: String,
    pub search_queries: Vec<String>,
    pub expected_calls: u32,
    pub writes: bool,
    pub reason: String,
}

/// One agent-loop decision.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentAction {
    pub action: String,
    pub intent: String,
    pub input: serde_json::Value,
    pub why: String,
    pub answer: String,
    pub links: Vec<Link>,
}

/// The parts of a `TaskSpec` the model writes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskDraft {
    pub title: String,
    pub explanation: String,
    pub trigger: Trigger,
    #[serde(default = "empty_check")]
    pub check: Check,
    #[serde(default)]
    pub fuzzy: Option<FuzzyCheck>,
    pub action: Action,
    pub end: End,
}

fn empty_check() -> Check {
    Check {
        intent: String::new(),
        input: serde_json::json!({}),
        condition: None,
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct DocAnswer {
    answer: String,
    links: Vec<Link>,
}

/// What a model call is for: its status label and where its reply text is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Purpose {
    Route,
    Step,
    Docs,
    Task,
}

impl Purpose {
    fn label(self) -> &'static str {
        match self {
            Purpose::Route => "Understanding your request",
            Purpose::Step => "Choosing the next step",
            Purpose::Docs => "Writing the answer",
            Purpose::Task => "Drafting the task",
        }
    }

    /// The user-facing answer inside a reply that is still being written, once the
    /// model has committed to answering (rather than routing or calling an intent).
    fn answer(self, raw: &str) -> Option<String> {
        let answering = match self {
            Purpose::Route => raw.contains("\"answer_directly\""),
            Purpose::Step => raw.contains("\"final\""),
            Purpose::Docs => true,
            Purpose::Task => false,
        };
        answering
            .then(|| partial_json_string(raw, "answer"))
            .flatten()
            .filter(|a| !a.trim().is_empty())
    }
}

/// `org/model-name` → `model-name`.
fn short_model(m: &str) -> &str {
    m.rsplit('/').next().unwrap_or(m)
}

/// Event with live progress of a conversation's turn (not persisted).
pub const ASSISTANT_PROGRESS: &str = "assistant.progress";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Route,
    Loop,
    Docs,
    Compile,
    Done,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct PendingCall {
    approval_id: String,
    intent: String,
    input: serde_json::Value,
    why: String,
    raw: String,
}

/// Background state of a conversation's current turn (persisted between steps).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct TurnState {
    phase: Phase,
    request: String,
    route: Option<Route>,
    /// Agent loop transcript after the system prompt + request.
    transcript: Vec<ChatMessage>,
    escalated: bool,
    calls: u32,
    docs_read: u32,
    steps: u32,
    pending: Option<PendingCall>,
}

pub struct Assistant {
    node_name: String,
    llm: Llm,
    invoker: InvokerCell,
    db: Db,
    events: EventBus,
    clock: Arc<dyn Clock>,
    opts: AssistantOptions,
    /// Conversations with a background run (and how to abort it).
    running: Mutex<HashMap<String, Option<tokio::task::AbortHandle>>>,
    /// Stopped or deleted while running: their run must not save anymore.
    cancelled: Mutex<HashSet<String>>,
    /// The answer streamed so far per conversation (kept when the user stops a turn).
    live: Mutex<HashMap<String, String>>,
}

impl Assistant {
    pub(crate) fn new(
        node_name: String,
        invoker: InvokerCell,
        db: Db,
        events: EventBus,
        clock: Arc<dyn Clock>,
        opts: AssistantOptions,
    ) -> Self {
        Assistant {
            node_name,
            llm: Llm::new(invoker.clone()),
            invoker,
            db,
            events,
            clock,
            opts,
            running: Mutex::new(HashMap::new()),
            cancelled: Mutex::new(HashSet::new()),
            live: Mutex::new(HashMap::new()),
        }
    }

    /// Start (or continue) a conversation. Returns immediately with status `thinking`;
    /// the work runs in the background and emits `assistant.updated` on every change.
    /// `model`: `Some("")` switches the conversation to Auto, `Some(id)` forces a model for
    /// this and later turns, `None` keeps the conversation's choice.
    pub async fn ask(
        self: &Arc<Self>,
        device: &DeviceId,
        text: &str,
        conversation_id: Option<&str>,
        model: Option<&str>,
    ) -> Result<Conversation> {
        let text = text.trim();
        if text.is_empty() {
            return Err(OrbitError::invalid("empty request"));
        }
        let now = self.clock.now_ms();
        let (mut conv, owner) = match conversation_id.filter(|s| !s.is_empty()) {
            Some(id) => {
                let (c, owner) = self
                    .db
                    .get_conversation(id)
                    .await?
                    .ok_or_else(|| OrbitError::not_found(format!("conversation {id}")))?;
                if self.is_running(id) || matches!(c.status.as_str(), "thinking" | "waiting_model")
                {
                    return Err(OrbitError::new(
                        ErrorCode::Conflict,
                        "the assistant is still working on this conversation",
                    ));
                }
                if c.status == "waiting_approval" {
                    return Err(OrbitError::new(
                        ErrorCode::Conflict,
                        "decide the pending approval first",
                    ));
                }
                (c, owner)
            }
            None => (
                Conversation {
                    id: format!("c_{}", uuid::Uuid::new_v4().simple()),
                    created_ms: now,
                    ..Default::default()
                },
                device.0.clone(),
            ),
        };
        if let Some(m) = model {
            conv.model = m.trim().to_string();
        }
        conv.messages.push(ChatItem {
            role: "user".into(),
            text: text.into(),
            ts_ms: now,
            ..Default::default()
        });
        self.cancelled.lock().unwrap().remove(&conv.id);
        conv.status = "thinking".into();
        conv.pending_approvals.clear();
        conv.updated_ms = now;
        self.db.save_conversation(&owner, &conv).await?;
        let state = TurnState {
            request: text.into(),
            ..Default::default()
        };
        self.db.save_conversation_state(&conv.id, &state).await?;
        self.emit(&conv);
        self.spawn_run(conv.id.clone());
        Ok(conv)
    }

    pub async fn get(&self, id: &str) -> Result<Conversation> {
        Ok(self
            .db
            .get_conversation(id)
            .await?
            .ok_or_else(|| OrbitError::not_found(format!("conversation {id}")))?
            .0)
    }

    pub async fn list(&self, limit: usize) -> Result<Vec<Conversation>> {
        self.db.list_conversations(limit).await
    }

    /// Stop the current turn. What was streamed of the answer so far is kept.
    pub async fn cancel(&self, id: &str) -> Result<Conversation> {
        let (mut conv, owner) = self
            .db
            .get_conversation(id)
            .await?
            .ok_or_else(|| OrbitError::not_found(format!("conversation {id}")))?;
        let running = self.stop_run(id);
        let partial = self.live.lock().unwrap().remove(id).unwrap_or_default();
        if !running
            && !matches!(
                conv.status.as_str(),
                "thinking" | "waiting_model" | "waiting_approval"
            )
        {
            return Ok(conv);
        }
        let now = self.clock.now_ms();
        if !partial.trim().is_empty() {
            conv.messages.push(ChatItem {
                role: "assistant".into(),
                text: partial,
                ts_ms: now,
                ..Default::default()
            });
        }
        conv.messages.push(ChatItem {
            role: "note".into(),
            text: "Stopped".into(),
            ts_ms: now,
            ..Default::default()
        });
        conv.status = "done".into();
        conv.pending_approvals.clear();
        conv.updated_ms = now;
        self.db
            .save_conversation_state(
                id,
                &TurnState {
                    phase: Phase::Done,
                    ..Default::default()
                },
            )
            .await?;
        self.db.save_conversation(&owner, &conv).await?;
        self.emit(&conv);
        Ok(conv)
    }

    /// Delete a conversation (stops it first). Its approvals and draft task stay.
    pub async fn delete(&self, id: &str) -> Result<bool> {
        self.stop_run(id);
        self.live.lock().unwrap().remove(id);
        let deleted = self.db.delete_conversation(id).await?;
        if deleted {
            self.events.emit(Event::new(
                "assistant.deleted",
                &self.node_name,
                serde_json::json!({ "conversation_id": id }),
            ));
        }
        Ok(deleted)
    }

    /// Abort a background run and keep it from saving; true if one was running.
    fn stop_run(&self, id: &str) -> bool {
        self.cancelled.lock().unwrap().insert(id.to_string());
        match self.running.lock().unwrap().remove(id) {
            Some(handle) => {
                if let Some(h) = handle {
                    h.abort();
                }
                true
            }
            None => false,
        }
    }

    fn is_cancelled(&self, id: &str) -> bool {
        self.cancelled.lock().unwrap().contains(id)
    }

    /// Resume conversations that were mid-work when the process stopped.
    pub async fn recover(self: &Arc<Self>) {
        if let Ok(list) = self.db.list_conversations(200).await {
            for c in list
                .into_iter()
                .filter(|c| matches!(c.status.as_str(), "thinking" | "waiting_model"))
            {
                self.spawn_run(c.id);
            }
        }
    }

    pub(crate) async fn draft_for_task(
        &self,
        task_id: &str,
    ) -> Result<Option<(Conversation, String)>> {
        self.db.conversation_by_draft(task_id).await
    }

    pub(crate) async fn mark_draft_armed(&self, task: &TaskSpec) -> Result<()> {
        if let Some((mut conv, owner)) = self.db.conversation_by_draft(&task.id).await? {
            conv.draft_task = Some(task.clone());
            conv.updated_ms = self.clock.now_ms();
            conv.messages.push(ChatItem {
                role: "assistant".into(),
                text: format!("Armed \"{}\". I'll take it from here.", task.title),
                ts_ms: conv.updated_ms,
                ..Default::default()
            });
            self.db.save_conversation(&owner, &conv).await?;
            self.emit(&conv);
        }
        Ok(())
    }

    /// Called when an approval that belongs to a conversation was decided.
    pub async fn resume_approval(self: &Arc<Self>, approval: &orbit_core::Approval) -> Result<()> {
        let id = approval.conversation_id.clone();
        let Some((mut conv, owner)) = self.db.get_conversation(&id).await? else {
            return Ok(());
        };
        let mut state: TurnState = self.db.conversation_state(&id).await?.unwrap_or_default();
        let Some(pending) = state
            .pending
            .clone()
            .filter(|p| p.approval_id == approval.id)
        else {
            tracing::debug!(approval = %approval.id, "approval does not match the conversation's pending step");
            return Ok(());
        };
        let tier = if state.escalated {
            Tier::Work
        } else {
            Tier::Quick
        };
        let caller = Caller::Assistant {
            device: DeviceId(owner.clone()),
            conversation_id: id.clone(),
        };
        let now = self.clock.now_ms();
        let feedback = if approval.state == orbit_core::ApprovalState::Approved {
            let ctx = IntentCtx {
                caller,
                approval_id: Some(approval.id.clone()),
            };
            match self
                .invoker
                .get()?
                .invoke(ctx, &pending.intent, pending.input.clone())
                .await
            {
                Ok(out) => {
                    state.calls += 1;
                    conv.messages.push(self.step_item(
                        &pending.intent,
                        &pending.input,
                        &out,
                        &format!("Approved: {}", pending.why),
                        tier,
                    ));
                    format!(
                        "The user approved. Result of {}:\n{}",
                        pending.intent,
                        crate::truncate_chars(&out.to_string(), self.opts.max_output_chars)
                    )
                }
                Err(e) => {
                    conv.messages.push(self.step_item(
                        &pending.intent,
                        &pending.input,
                        &err_json(&e),
                        &format!("Approved but failed: {}", pending.why),
                        tier,
                    ));
                    format!(
                        "The user approved, but {} failed: {}: {}",
                        pending.intent,
                        e.code.as_str(),
                        e.message
                    )
                }
            }
        } else {
            conv.messages.push(ChatItem {
                role: "step".into(),
                text: format!("You denied: {}", pending.why),
                ts_ms: now,
                intent: pending.intent.clone(),
                input: pending.input.clone(),
                tier: Some(tier),
                ..Default::default()
            });
            format!("The user DENIED the call to {}. Do not retry it; continue without it or give the final answer.", pending.intent)
        };
        state
            .transcript
            .push(ChatMessage::assistant(pending.raw.clone()));
        state.transcript.push(ChatMessage::user(feedback));
        state.pending = None;
        conv.pending_approvals.retain(|a| a != &approval.id);
        self.cancelled.lock().unwrap().remove(&id);
        conv.status = "thinking".into();
        conv.updated_ms = now;
        self.db.save_conversation_state(&id, &state).await?;
        self.db.save_conversation(&owner, &conv).await?;
        self.emit(&conv);
        self.spawn_run(id);
        Ok(())
    }

    // ------------------------------------------------------------ background driver

    fn is_running(&self, id: &str) -> bool {
        self.running.lock().unwrap().contains_key(id)
    }

    fn spawn_run(self: &Arc<Self>, id: String) {
        // Held while spawning, so the task cannot remove its entry before it exists.
        let mut running = self.running.lock().unwrap();
        if running.contains_key(&id) {
            return;
        }
        let this = self.clone();
        let key = id.clone();
        let task = tokio::spawn(async move {
            this.run(&key).await;
            this.running.lock().unwrap().remove(&key);
            this.live.lock().unwrap().remove(&key);
        });
        running.insert(id, Some(task.abort_handle()));
    }

    async fn run(self: &Arc<Self>, id: &str) {
        let started = std::time::Instant::now();
        let mut backoff = self.opts.model_backoff;
        loop {
            match self.drive(id).await {
                Ok(()) => return,
                Err(e) if is_unavailable(&e) => {
                    if started.elapsed() > self.opts.max_model_wait {
                        self.fail(id, "The model is still offline, so I gave up on this request. Ask again later.").await;
                        return;
                    }
                    let _ = self.set_status(id, "waiting_model").await;
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(self.opts.model_backoff_max);
                }
                Err(e) => {
                    tracing::warn!(conversation = id, "assistant failed: {e}");
                    self.fail(id, &format!("Sorry, something went wrong: {}", e.message))
                        .await;
                    return;
                }
            }
        }
    }

    async fn fail(&self, id: &str, text: &str) {
        if self.is_cancelled(id) {
            return;
        }
        if let Ok(Some((mut conv, owner))) = self.db.get_conversation(id).await {
            conv.status = "error".into();
            conv.updated_ms = self.clock.now_ms();
            conv.messages.push(ChatItem {
                role: "assistant".into(),
                text: text.into(),
                ts_ms: conv.updated_ms,
                ..Default::default()
            });
            let _ = self.db.save_conversation(&owner, &conv).await;
            let _ = self
                .db
                .save_conversation_state(
                    id,
                    &TurnState {
                        phase: Phase::Done,
                        ..Default::default()
                    },
                )
                .await;
            self.emit(&conv);
        }
    }

    async fn set_status(&self, id: &str, status: &str) -> Result<()> {
        if self.is_cancelled(id) {
            return Ok(());
        }
        if let Some((mut conv, owner)) = self.db.get_conversation(id).await? {
            if conv.status != status {
                conv.status = status.into();
                conv.updated_ms = self.clock.now_ms();
                self.db.save_conversation(&owner, &conv).await?;
                self.emit(&conv);
            }
        }
        Ok(())
    }

    fn emit(&self, conv: &Conversation) {
        self.events.emit(Event::new(
            "assistant.updated",
            &self.node_name,
            serde_json::json!({ "conversation_id": conv.id, "status": conv.status }),
        ));
    }

    /// Live status of a turn: `stage` is loading | reading | thinking | writing | calling.
    fn progress(&self, conv: &str, stage: &str, label: &str, extra: serde_json::Value) {
        let mut payload =
            serde_json::json!({ "conversation_id": conv, "stage": stage, "label": label });
        if let (Some(p), serde_json::Value::Object(e)) = (payload.as_object_mut(), extra) {
            p.extend(e);
        }
        self.events
            .emit(Event::new(ASSISTANT_PROGRESS, &self.node_name, payload));
    }

    /// A structured model call for a conversation, streamed: the adapter's
    /// `llm.progress` events become `assistant.progress` with a label and the answer so far.
    async fn ask_model<T: DeserializeOwned>(
        &self,
        conv: &str,
        model: &str,
        purpose: Purpose,
        tier: Tier,
        messages: Vec<ChatMessage>,
        schema: &serde_json::Value,
    ) -> Result<JsonReply<T>> {
        let stream_id = format!("{conv}/{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let mut rx = self.events.subscribe();
        self.progress(
            conv,
            "starting",
            purpose.label(),
            serde_json::json!({ "tier": tier }),
        );
        let stream = Stream {
            stream_id: Some(stream_id.clone()),
            model: Some(model.to_string()).filter(|m| !m.is_empty()),
        };
        let call = self.llm.chat_json_streamed(tier, messages, schema, stream);
        tokio::pin!(call);
        loop {
            tokio::select! {
                biased;
                ev = rx.recv() => match ev {
                    Ok(ev) => self.forward_progress(conv, &stream_id, purpose, tier, ev),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => return call.await,
                },
                out = &mut call => {
                    while let Ok(ev) = rx.try_recv() {
                        self.forward_progress(conv, &stream_id, purpose, tier, ev);
                    }
                    return out;
                }
            }
        }
    }

    /// `llm.progress` of `stream_id` → `assistant.progress` for `conv`.
    fn forward_progress(
        &self,
        conv: &str,
        stream_id: &str,
        purpose: Purpose,
        tier: Tier,
        ev: Event,
    ) {
        if ev.name != LLM_PROGRESS
            || ev.payload.get("stream_id").and_then(|s| s.as_str()) != Some(stream_id)
        {
            return;
        }
        let Ok(p) = serde_json::from_value::<LlmProgress>(ev.payload) else {
            return;
        };
        let text = if p.stage == "writing" {
            purpose.answer(&p.text).unwrap_or_default()
        } else {
            String::new()
        };
        let label = match p.stage.as_str() {
            "loading" => format!("Loading {}", short_model(&p.model)),
            "reading" => "Reading the prompt".into(),
            "thinking" => "Thinking".into(),
            _ if !text.is_empty() => "Writing".into(),
            _ => purpose.label().into(),
        };
        if !text.is_empty() {
            self.live
                .lock()
                .unwrap()
                .insert(conv.to_string(), text.clone());
        }
        let extra = serde_json::json!({ "tier": tier, "model": p.model, "text": text, "reasoning": p.reasoning, "progress": p.progress });
        self.progress(conv, &p.stage, &label, extra);
    }

    /// Advance the current turn until it is done or waits for an approval.
    async fn drive(&self, id: &str) -> Result<()> {
        loop {
            let Some((mut conv, owner)) = self.db.get_conversation(id).await? else {
                return Ok(());
            };
            let mut state: TurnState = self.db.conversation_state(id).await?.unwrap_or_default();
            if state.pending.is_some() || state.phase == Phase::Done {
                return Ok(());
            }
            let invoker = self.invoker.get()?;
            let catalog: Vec<IntentDef> = invoker
                .list()
                .await
                .into_iter()
                .filter(|d| !d.internal)
                .collect();
            let history = history_messages(&conv);
            let done = match state.phase {
                Phase::Route => {
                    self.route(&mut conv, &mut state, &catalog, &history)
                        .await?;
                    state.phase == Phase::Done
                }
                Phase::Loop => {
                    self.loop_step(&mut conv, &owner, &mut state, &catalog, &history)
                        .await?
                }
                Phase::Docs => self.docs(&mut conv, &owner, &mut state, &catalog).await?,
                Phase::Compile => {
                    let events = invoker.list_events().await;
                    self.compile(&mut conv, &owner, &mut state, &catalog, &events)
                        .await?;
                    true
                }
                Phase::Done => true,
            };
            // The model answered again.
            if conv.status == "waiting_model" {
                conv.status = "thinking".into();
            }
            if done {
                state.phase = Phase::Done;
                if conv.status != "waiting_approval" {
                    conv.status = "done".into();
                }
            }
            if self.is_cancelled(id) {
                return Ok(());
            }
            conv.updated_ms = self.clock.now_ms();
            self.db.save_conversation_state(id, &state).await?;
            self.db.save_conversation(&owner, &conv).await?;
            self.live.lock().unwrap().remove(id);
            self.emit(&conv);
            if done || state.pending.is_some() {
                return Ok(());
            }
        }
    }

    async fn route(
        &self,
        conv: &mut Conversation,
        state: &mut TurnState,
        catalog: &[IntentDef],
        history: &[ChatMessage],
    ) -> Result<()> {
        let mut messages = vec![ChatMessage::system(format!(
            "{}\nAvailable intents:\n{}",
            prompts::ROUTER_SYSTEM,
            prompts::catalog(catalog)
        ))];
        messages.extend(history.iter().cloned());
        messages.push(ChatMessage::user(state.request.clone()));
        let reply = self
            .ask_model::<Route>(
                &conv.id,
                &conv.model,
                Purpose::Route,
                Tier::Quick,
                messages,
                &prompts::route_schema(),
            )
            .await?;
        let (route, model) = (reply.value, reply.model);
        tracing::debug!(?route, "routed");
        let known: HashSet<&str> = catalog.iter().map(|d| d.name.as_str()).collect();
        let selected: Vec<&IntentDef> = catalog
            .iter()
            .filter(|d| route.intents.iter().any(|i| i == &d.name))
            .collect();
        match route.kind.as_str() {
            "answer_directly" if !route.answer.trim().is_empty() => {
                conv.messages
                    .push(self.assistant_item(&route.answer, vec![], Tier::Quick, &model));
                state.phase = Phase::Done;
            }
            "standing_task" => state.phase = Phase::Compile,
            _ => {
                let wants_docs = route
                    .intents
                    .iter()
                    .any(|i| i.ends_with(".search") && i.starts_with("paperless"))
                    && known.contains("paperless.search")
                    && !route.writes;
                state.escalated = route.expected_calls > 1
                    || route.writes
                    || selected.iter().any(|d| d.permission != Permission::Read);
                state.phase = if wants_docs { Phase::Docs } else { Phase::Loop };
            }
        }
        state.route = Some(route);
        Ok(())
    }

    /// Document question: quick-tier queries → search → work tier reads the top documents.
    async fn docs(
        &self,
        conv: &mut Conversation,
        owner: &str,
        state: &mut TurnState,
        catalog: &[IntentDef],
    ) -> Result<bool> {
        let invoker = self.invoker.get()?;
        let caller = Caller::Assistant {
            device: DeviceId(owner.into()),
            conversation_id: conv.id.clone(),
        };
        let ctx = || IntentCtx {
            caller: caller.clone(),
            approval_id: None,
        };
        let route = state.route.clone().unwrap_or_default();
        let mut queries: Vec<String> = route
            .search_queries
            .iter()
            .map(|q| q.trim().to_string())
            .filter(|q| !q.is_empty())
            .take(3)
            .collect();
        if queries.is_empty() {
            queries.push(state.request.clone());
        }
        // Collect documents, interleaving results of the queries (best ranks first).
        let mut per_query: Vec<Vec<serde_json::Value>> = Vec::new();
        for q in &queries {
            let input = serde_json::json!({ "query": q, "limit": 5 });
            self.progress(
                &conv.id,
                "calling",
                &format!("Searching documents for \"{q}\""),
                serde_json::json!({ "intent": "paperless.search" }),
            );
            match invoker
                .invoke(ctx(), "paperless.search", input.clone())
                .await
            {
                Ok(out) => {
                    let docs = out
                        .get("documents")
                        .and_then(|d| d.as_array())
                        .cloned()
                        .unwrap_or_default();
                    conv.messages.push(self.step_item(
                        "paperless.search",
                        &input,
                        &out,
                        &format!("Searching documents for \"{q}\""),
                        Tier::Quick,
                    ));
                    per_query.push(docs);
                }
                Err(e) => conv.messages.push(self.step_item(
                    "paperless.search",
                    &input,
                    &err_json(&e),
                    &format!("Search for \"{q}\" failed"),
                    Tier::Quick,
                )),
            }
            state.calls += 1;
        }
        let mut seen = HashSet::new();
        let mut ranked = Vec::new();
        for rank in 0..5 {
            for docs in &per_query {
                if let Some(d) = docs.get(rank) {
                    let key = d
                        .get("id")
                        .map(|x| x.to_string())
                        .unwrap_or_else(|| d.to_string());
                    if seen.insert(key) {
                        ranked.push(d.clone());
                    }
                }
            }
        }
        if ranked.is_empty() {
            conv.messages.push(self.assistant_item(
                &format!(
                    "I couldn't find a matching document (searched for: {}).",
                    queries.join(", ")
                ),
                vec![],
                Tier::Quick,
                "",
            ));
            return Ok(true);
        }
        let can_read = catalog.iter().any(|d| d.name == "paperless.get_document");
        let mut sources = Vec::new();
        for d in ranked.iter().take(self.opts.max_docs) {
            let title = d
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("document")
                .to_string();
            let mut url = d
                .get("url")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string();
            let mut content = d
                .get("snippet")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string();
            if can_read {
                if let Some(doc_id) = d.get("id") {
                    let input = serde_json::json!({ "id": doc_id, "max_chars": 12000 });
                    self.progress(
                        &conv.id,
                        "calling",
                        &format!("Reading \"{title}\""),
                        serde_json::json!({ "intent": "paperless.get_document" }),
                    );
                    match invoker
                        .invoke(ctx(), "paperless.get_document", input.clone())
                        .await
                    {
                        Ok(out) => {
                            if let Some(c) = out.get("content").and_then(|c| c.as_str()) {
                                content = c.to_string();
                            }
                            if let Some(u) = out
                                .get("url")
                                .and_then(|u| u.as_str())
                                .filter(|u| !u.is_empty())
                            {
                                url = u.to_string();
                            }
                            let shown = truncate_output(&out, 1500);
                            conv.messages.push(self.step_item(
                                "paperless.get_document",
                                &input,
                                &shown,
                                &format!("Reading \"{title}\""),
                                Tier::Work,
                            ));
                            state.docs_read += 1;
                        }
                        Err(e) => conv.messages.push(self.step_item(
                            "paperless.get_document",
                            &input,
                            &err_json(&e),
                            &format!("Could not read \"{title}\""),
                            Tier::Work,
                        )),
                    }
                    state.calls += 1;
                }
            }
            sources.push((title, url, content));
        }
        let mut user = format!("Question: {}\n\nDocuments:\n", state.request);
        for (i, (title, url, content)) in sources.iter().enumerate() {
            user.push_str(&format!(
                "\n[{}] title: {title}\nurl: {url}\ntext:\n{}\n",
                i + 1,
                crate::truncate_chars(content, 6000)
            ));
        }
        let messages = vec![
            ChatMessage::system(prompts::DOC_ANSWER_SYSTEM),
            ChatMessage::user(user),
        ];
        let reply = self
            .ask_model::<DocAnswer>(
                &conv.id,
                &conv.model,
                Purpose::Docs,
                Tier::Work,
                messages,
                &prompts::doc_answer_schema(),
            )
            .await?;
        let (ans, model) = (reply.value, reply.model);
        // Only keep links to documents we actually showed the model.
        let known: Vec<&(String, String, String)> =
            sources.iter().filter(|s| !s.1.is_empty()).collect();
        let mut links: Vec<Link> = ans
            .links
            .into_iter()
            .filter(|l| known.iter().any(|s| s.1 == l.url))
            .collect();
        if links.is_empty() {
            links = known
                .iter()
                .take(1)
                .map(|s| Link {
                    title: s.0.clone(),
                    url: s.1.clone(),
                })
                .collect();
        }
        conv.messages
            .push(self.assistant_item(&ans.answer, links, Tier::Work, &model));
        Ok(true)
    }

    /// One agent-loop step. Returns true when the turn is finished.
    async fn loop_step(
        &self,
        conv: &mut Conversation,
        owner: &str,
        state: &mut TurnState,
        catalog: &[IntentDef],
        history: &[ChatMessage],
    ) -> Result<bool> {
        let tier = if state.escalated {
            Tier::Work
        } else {
            Tier::Quick
        };
        let mut messages = vec![ChatMessage::system(format!(
            "{}\nAvailable intents:\n{}",
            prompts::AGENT_SYSTEM,
            prompts::catalog(catalog)
        ))];
        messages.extend(history.iter().cloned());
        messages.push(ChatMessage::user(state.request.clone()));
        messages.extend(state.transcript.iter().cloned());
        let over_budget = state.steps as usize >= self.opts.max_steps;
        if over_budget {
            messages.push(ChatMessage::user("Step limit reached. Reply now with {\"action\":\"final\", ...} using what you have."));
        }
        let reply = self
            .ask_model::<AgentAction>(
                &conv.id,
                &conv.model,
                Purpose::Step,
                tier,
                messages,
                &prompts::action_schema(),
            )
            .await?;
        let (act, model) = (reply.value, reply.model);
        state.steps += 1;
        if act.action == "final" || over_budget {
            let text = if act.action == "final" && !act.answer.trim().is_empty() {
                act.answer.clone()
            } else {
                format!(
                    "I stopped after {} steps without a complete answer.",
                    self.opts.max_steps
                )
            };
            conv.messages.push(
                self.assistant_item(
                    &text,
                    act.links
                        .into_iter()
                        .filter(|l| !l.url.is_empty())
                        .collect(),
                    tier,
                    &model,
                ),
            );
            return Ok(true);
        }
        let raw = serde_json::to_string(
            &serde_json::json!({"action": "call", "intent": act.intent, "input": act.input, "why": act.why}),
        )?;
        let Some(def) = catalog.iter().find(|d| d.name == act.intent) else {
            state.transcript.push(ChatMessage::assistant(raw));
            state.transcript.push(ChatMessage::user(format!(
                "Error: there is no intent named \"{}\". Use one from the list.",
                act.intent
            )));
            return Ok(false);
        };
        let input = if act.input.is_null() {
            serde_json::json!({})
        } else {
            act.input.clone()
        };
        if def.permission != Permission::Read {
            state.escalated = true;
        }
        let why = if act.why.trim().is_empty() {
            def.title.clone()
        } else {
            act.why.clone()
        };
        let caller = Caller::Assistant {
            device: DeviceId(owner.into()),
            conversation_id: conv.id.clone(),
        };
        self.progress(
            &conv.id,
            "calling",
            &why,
            serde_json::json!({ "intent": def.name }),
        );
        let result = self
            .invoker
            .get()?
            .invoke(
                IntentCtx {
                    caller,
                    approval_id: None,
                },
                &def.name,
                input.clone(),
            )
            .await;
        match result {
            Ok(out) => {
                state.calls += 1;
                if def.name.ends_with("get_document") || def.name.ends_with(".read") {
                    state.docs_read += 1;
                }
                conv.messages
                    .push(self.step_item(&def.name, &input, &out, &why, tier));
                state.transcript.push(ChatMessage::assistant(raw));
                state.transcript.push(ChatMessage::user(format!(
                    "Result of {}:\n{}",
                    def.name,
                    crate::truncate_chars(&out.to_string(), self.opts.max_output_chars)
                )));
            }
            Err(e) if e.code == ErrorCode::ApprovalRequired => {
                let approval_id = e
                    .data
                    .get("approval_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                conv.messages.push(ChatItem {
                    role: "step".into(),
                    text: format!("Waiting for your approval: {why}"),
                    ts_ms: self.clock.now_ms(),
                    intent: def.name.clone(),
                    input: input.clone(),
                    tier: Some(tier),
                    ..Default::default()
                });
                conv.status = "waiting_approval".into();
                conv.pending_approvals = vec![approval_id.clone()];
                state.pending = Some(PendingCall {
                    approval_id,
                    intent: def.name.clone(),
                    input,
                    why,
                    raw,
                });
                return Ok(false);
            }
            Err(e) => {
                conv.messages.push(self.step_item(
                    &def.name,
                    &input,
                    &err_json(&e),
                    &format!("{why} (failed)"),
                    tier,
                ));
                state.transcript.push(ChatMessage::assistant(raw));
                state.transcript.push(ChatMessage::user(format!(
                    "Error from {}: {}: {}",
                    def.name,
                    e.code.as_str(),
                    e.message
                )));
            }
        }
        // Escalation rule: several calls or more than a few documents → work tier.
        if state.calls > 1 || state.docs_read > 2 {
            state.escalated = true;
        }
        Ok(false)
    }

    async fn compile(
        &self,
        conv: &mut Conversation,
        owner: &str,
        state: &mut TurnState,
        catalog: &[IntentDef],
        events: &[EventDef],
    ) -> Result<()> {
        let now = self.clock.now_ms();
        let now_s = chrono::DateTime::from_timestamp_millis(now)
            .map(|d| d.to_rfc3339())
            .unwrap_or_default();
        let mut messages = vec![
            ChatMessage::system(prompts::compiler_system(catalog, events)),
            ChatMessage::user(prompts::compiler_user(&state.request, &now_s)),
        ];
        let schema = prompts::task_schema();
        let mut draft = None;
        let mut model = String::new();
        let mut last_err = String::new();
        for _ in 0..2 {
            let reply = self
                .ask_model::<TaskDraft>(
                    &conv.id,
                    &conv.model,
                    Purpose::Task,
                    Tier::Work,
                    messages.clone(),
                    &schema,
                )
                .await?;
            model = reply.model.clone();
            match validate_draft(&reply.value, catalog, events) {
                Ok(()) => {
                    draft = Some(reply.value);
                    break;
                }
                Err(err) => {
                    last_err = err.clone();
                    messages.push(ChatMessage::assistant(reply.raw));
                    messages.push(ChatMessage::user(format!("That task is not valid: {err}\nFix it and reply with the corrected task JSON only.")));
                }
            }
        }
        let Some(d) = draft else {
            conv.messages.push(self.assistant_item(
                &format!("I couldn't turn this into a standing task ({last_err}). Could you rephrase it?"),
                vec![],
                Tier::Work,
                "",
            ));
            return Ok(());
        };
        let task = TaskSpec {
            id: format!("t_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            title: d.title,
            request: state.request.clone(),
            explanation: d.explanation,
            trigger: d.trigger,
            check: d.check,
            fuzzy: d.fuzzy,
            action: d.action,
            end: d.end,
            state: TaskState::Draft,
            created_ms: now,
            created_by: owner.to_string(),
        };
        let text = format!(
            "{}\n\nThis task is a draft. Arm it to start.",
            task.explanation
        );
        conv.messages
            .push(self.assistant_item(&text, vec![], Tier::Work, &model));
        conv.draft_task = Some(task);
        Ok(())
    }

    // ------------------------------------------------------------ items

    fn assistant_item(&self, text: &str, links: Vec<Link>, tier: Tier, model: &str) -> ChatItem {
        ChatItem {
            role: "assistant".into(),
            text: text.into(),
            ts_ms: self.clock.now_ms(),
            links,
            tier: Some(tier),
            model: model.into(),
            ..Default::default()
        }
    }

    fn step_item(
        &self,
        intent: &str,
        input: &serde_json::Value,
        output: &serde_json::Value,
        why: &str,
        tier: Tier,
    ) -> ChatItem {
        ChatItem {
            role: "step".into(),
            text: why.into(),
            ts_ms: self.clock.now_ms(),
            intent: intent.into(),
            input: input.clone(),
            output: truncate_output(output, 8000),
            links: vec![],
            tier: Some(tier),
            model: String::new(),
        }
    }
}

fn err_json(e: &OrbitError) -> serde_json::Value {
    serde_json::json!({ "error": e.code.as_str(), "message": e.message })
}

/// Keep stored step outputs bounded.
fn truncate_output(v: &serde_json::Value, max: usize) -> serde_json::Value {
    let s = v.to_string();
    if s.len() <= max {
        return v.clone();
    }
    serde_json::json!({ "truncated": crate::truncate_chars(&s, max) })
}

/// Previous turns as chat messages (user/assistant only, recent ones, bounded).
fn history_messages(conv: &Conversation) -> Vec<ChatMessage> {
    let items: Vec<&ChatItem> = conv
        .messages
        .iter()
        .filter(|m| m.role == "user" || m.role == "assistant")
        .collect();
    // The last item is the current request.
    let prev = &items[..items.len().saturating_sub(1)];
    prev.iter()
        .rev()
        .take(6)
        .rev()
        .map(|m| ChatMessage {
            role: m.role.clone(),
            content: crate::truncate_chars(&m.text, 600),
        })
        .collect()
}

/// Semantic checks beyond the JSON schema.
pub fn validate_draft(
    d: &TaskDraft,
    catalog: &[IntentDef],
    events: &[EventDef],
) -> std::result::Result<(), String> {
    let has = |name: &str| catalog.iter().any(|x| x.name == name);
    match &d.trigger {
        Trigger::Interval { every_secs } if *every_secs < 60 => {
            return Err("interval must be at least 60 seconds".into())
        }
        Trigger::Cron { expr, tz } => {
            parse_cron(expr).map_err(|e| format!("invalid cron expression '{expr}': {e}"))?;
            if !tz.is_empty() && tz.parse::<chrono_tz::Tz>().is_err() {
                return Err(format!("unknown time zone '{tz}'"));
            }
        }
        Trigger::Event { name, .. } => {
            if name.trim().is_empty() {
                return Err("event trigger needs an event name".into());
            }
            if !events.is_empty() && !events.iter().any(|e| glob_match(name, &e.name)) {
                return Err(format!(
                    "unknown event '{name}'; use one of: {}",
                    events
                        .iter()
                        .map(|e| e.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        _ => {}
    }
    if d.check.intent.is_empty() {
        if !matches!(d.trigger, Trigger::Event { .. }) {
            return Err("scheduled tasks need a check intent (only event-triggered tasks may leave it empty)".into());
        }
    } else if !has(&d.check.intent) {
        return Err(format!("unknown check intent '{}'", d.check.intent));
    }
    match &d.action {
        Action::Notify { title, body, .. } if title.trim().is_empty() && body.trim().is_empty() => {
            return Err("notification needs a title or body".into())
        }
        Action::Intent { intent, .. } | Action::AskFirst { intent, .. } if !has(intent) => {
            return Err(format!("unknown action intent '{intent}'"))
        }
        _ => {}
    }
    if let End::OnDate { at_ms } = d.end {
        if at_ms <= 0 {
            return Err("on_date end needs at_ms".into());
        }
    }
    Ok(())
}
