//! Test doubles: in-memory `ConfigStore`, scripted `IntentInvoker` that routes through
//! the gate exactly like the agent's router (authorize → execute → record).
#![allow(dead_code)]

use async_trait::async_trait;
use orbit_assistant::{
    AssistantDeps, AssistantOptions, AssistantRuntime, ManualClock, RuntimeOptions,
    SchedulerOptions,
};
use orbit_core::*;
use orbit_push::LogNotifier;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---------------------------------------------------------------- config

pub struct MemConfig {
    doc: Mutex<Value>,
    tx: tokio::sync::watch::Sender<Arc<OrbitConfig>>,
    pub edits: Mutex<Vec<ConfigEdit>>,
}

impl MemConfig {
    pub fn new(cfg: OrbitConfig) -> Arc<Self> {
        let doc = serde_json::to_value(&cfg).unwrap();
        let (tx, _) = tokio::sync::watch::channel(Arc::new(cfg));
        Arc::new(MemConfig {
            doc: Mutex::new(doc),
            tx,
            edits: Mutex::new(vec![]),
        })
    }
}

fn set_path(doc: &mut Value, path: &[String], value: Value) {
    let mut cur = doc;
    for (i, seg) in path.iter().enumerate() {
        if !cur.is_object() {
            *cur = json!({});
        }
        let m = cur.as_object_mut().unwrap();
        if i == path.len() - 1 {
            m.insert(seg.clone(), value);
            return;
        }
        cur = m.entry(seg.clone()).or_insert_with(|| json!({}));
    }
}

fn delete_path(doc: &mut Value, path: &[String]) {
    let mut cur = doc;
    for (i, seg) in path.iter().enumerate() {
        let Some(m) = cur.as_object_mut() else { return };
        if i == path.len() - 1 {
            m.remove(seg);
            return;
        }
        match m.get_mut(seg) {
            Some(n) => cur = n,
            None => return,
        }
    }
}

impl ConfigStore for MemConfig {
    fn snapshot(&self) -> Arc<OrbitConfig> {
        self.tx.borrow().clone()
    }
    fn watch(&self) -> tokio::sync::watch::Receiver<Arc<OrbitConfig>> {
        self.tx.subscribe()
    }
    fn edit(&self, edit: ConfigEdit) -> Result<()> {
        let mut doc = self.doc.lock().unwrap();
        let mut next = doc.clone();
        for op in &edit.ops {
            match op {
                EditOp::Set { path, value } => set_path(&mut next, path, value.clone()),
                EditOp::Delete { path } => delete_path(&mut next, path),
            }
        }
        let cfg: OrbitConfig = serde_json::from_value(next.clone())
            .map_err(|e| OrbitError::invalid(format!("edit breaks config: {e}")))?;
        *doc = next;
        self.edits.lock().unwrap().push(edit);
        self.tx.send_replace(Arc::new(cfg));
        Ok(())
    }
    fn known_hashes(&self) -> Vec<Vec<u8>> {
        vec![]
    }
    fn missing_for(&self, _known: &[Vec<u8>]) -> Vec<SignedChange> {
        vec![]
    }
    fn merge(&self, _changes: Vec<SignedChange>) -> Result<MergeReport> {
        Ok(MergeReport::default())
    }
    fn conflicts(&self) -> Vec<Conflict> {
        vec![]
    }
    fn history(&self, _limit: usize) -> Vec<ChangeInfo> {
        vec![]
    }
    fn device_id(&self) -> DeviceId {
        DeviceId("anchor-device".into())
    }
}

// ---------------------------------------------------------------- invoker

pub type Handler = Box<dyn Fn(Value) -> Result<Value> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct Call {
    pub caller: Caller,
    pub intent: String,
    pub input: Value,
    pub approval_id: Option<String>,
}

pub struct FakeInvoker {
    pub defs: Vec<IntentDef>,
    pub events: Vec<EventDef>,
    handlers: Mutex<HashMap<String, Handler>>,
    llm: Mutex<VecDeque<Value>>,
    pub llm_offline: AtomicBool,
    pub llm_requests: Mutex<Vec<ChatRequest>>,
    pub calls: Mutex<Vec<Call>>,
    gate: Mutex<Option<Arc<dyn PermissionGate>>>,
    /// Receives `orbit.notify` (the anchor's Notifier).
    pub notifier: Arc<LogNotifier>,
    /// Where streamed llm.chat calls emit `llm.progress` (the harness's bus).
    pub bus: Mutex<Option<EventBus>>,
    /// Streamed llm.chat calls stop before the end of the reply and never finish.
    pub llm_hang: AtomicBool,
}

pub fn def(name: &str, perm: Permission, desc: &str, input: Value) -> IntentDef {
    IntentDef {
        name: name.into(),
        title: name.rsplit('.').next().unwrap().replace('_', " "),
        description: desc.into(),
        permission: perm,
        input_schema: input,
        output_schema: json!({}),
        node: "vps".into(),
        adapter: String::new(),
        internal: false,
    }
}

pub fn catalog() -> Vec<IntentDef> {
    let obj = |props: Value, req: &[&str]| json!({"type": "object", "properties": props, "required": req});
    let mut restart = def(
        "orbit.service.restart",
        Permission::Write,
        "Restart a service",
        obj(json!({"service": {"type": "string"}}), &["service"]),
    );
    restart.title = "Restart service".into();
    let mut llm = def("llm.chat", Permission::Read, "internal", json!({}));
    llm.internal = true;
    let mut llm_models = def("llm.models", Permission::Read, "internal", json!({}));
    llm_models.internal = true;
    vec![
        def(
            "web.fetch",
            Permission::Read,
            "Fetch a web page",
            obj(
                json!({"url": {"type": "string"}, "selector": {"type": "string"}}),
                &["url"],
            ),
        ),
        def(
            "paperless.search",
            Permission::Read,
            "Search documents",
            obj(
                json!({"query": {"type": "string"}, "limit": {"type": "integer"}}),
                &["query"],
            ),
        ),
        def(
            "paperless.get_document",
            Permission::Read,
            "Get a document's OCR text",
            obj(
                json!({"id": {"type": "integer"}, "max_chars": {"type": "integer"}}),
                &["id"],
            ),
        ),
        def(
            "paperless.tag_document",
            Permission::Write,
            "Tag a document",
            obj(
                json!({"id": {"type": "integer"}, "tags": {"type": "array"}}),
                &["id", "tags"],
            ),
        ),
        def(
            "paperless.delete_document",
            Permission::Destructive,
            "Delete a document",
            obj(json!({"id": {"type": "integer"}}), &["id"]),
        ),
        restart,
        def(
            "orbit.notify",
            Permission::Read,
            "Send a push notification",
            json!({}),
        ),
        llm,
        llm_models,
    ]
}

impl FakeInvoker {
    pub fn new() -> Arc<Self> {
        Arc::new(FakeInvoker {
            defs: catalog(),
            events: vec![EventDef {
                name: "paperless.document_added".into(),
                description: "A document was added to paperless".into(),
                payload_schema: json!({"type": "object", "properties": {"id": {"type": "integer"}, "title": {"type": "string"}, "url": {"type": "string"},
                    "correspondent": {"type": "string"}, "content_excerpt": {"type": "string"}}}),
                node: "vps".into(),
            }],
            handlers: Mutex::new(HashMap::new()),
            llm: Mutex::new(VecDeque::new()),
            llm_offline: AtomicBool::new(false),
            llm_requests: Mutex::new(vec![]),
            calls: Mutex::new(vec![]),
            gate: Mutex::new(None),
            notifier: Arc::new(LogNotifier::new(100)),
            bus: Mutex::new(None),
            llm_hang: AtomicBool::new(false),
        })
    }

    pub fn set_gate(&self, g: Arc<dyn PermissionGate>) {
        *self.gate.lock().unwrap() = Some(g);
    }

    pub fn handle(&self, intent: &str, f: impl Fn(Value) -> Result<Value> + Send + Sync + 'static) {
        self.handlers
            .lock()
            .unwrap()
            .insert(intent.into(), Box::new(f));
    }

    /// Queue a structured llm.chat reply (content = JSON text).
    pub fn llm_json(&self, v: Value) {
        self.llm
            .lock()
            .unwrap()
            .push_back(Value::String(v.to_string()));
    }
    /// Queue a raw text reply.
    pub fn llm_text(&self, s: &str) {
        self.llm.lock().unwrap().push_back(Value::String(s.into()));
    }
    pub fn set_offline(&self, off: bool) {
        self.llm_offline.store(off, Ordering::SeqCst);
    }
    pub fn llm_pending(&self) -> usize {
        self.llm.lock().unwrap().len()
    }

    pub fn calls_to(&self, intent: &str) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.intent == intent)
            .cloned()
            .collect()
    }
    pub fn llm_tiers(&self) -> Vec<Tier> {
        self.llm_requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.tier.unwrap())
            .collect()
    }
}

#[async_trait]
impl IntentInvoker for FakeInvoker {
    async fn invoke(&self, ctx: IntentCtx, intent: &str, input: Value) -> Result<Value> {
        if intent == "llm.chat" {
            let req: ChatRequest = serde_json::from_value(input)?;
            self.llm_requests.lock().unwrap().push(req.clone());
            if self.llm_offline.load(Ordering::SeqCst) {
                return Err(OrbitError::unavailable("no node serves this tier"));
            }
            let next = self.llm.lock().unwrap().pop_front();
            let bus = self.bus.lock().unwrap().clone();
            if let (Some(sid), Some(bus), Some(Value::String(content))) =
                (&req.stream_id, bus, &next)
            {
                let emit = |stage: &str, text: &str| {
                    let p = orbit_core::LlmProgress {
                        stream_id: sid.clone(),
                        stage: stage.into(),
                        model: "org/fake-model".into(),
                        text: text.into(),
                        ..Default::default()
                    };
                    bus.emit(orbit_core::Event::new(
                        orbit_core::LLM_PROGRESS,
                        "mac",
                        serde_json::to_value(p).unwrap(),
                    ));
                };
                emit("loading", "");
                emit("reading", "");
                // Most of the reply: the answer is still open.
                let most: String = content
                    .chars()
                    .take(content.chars().count().saturating_sub(12))
                    .collect();
                emit("writing", &most);
                if self.llm_hang.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
            }
            return match next {
                Some(Value::String(content)) => Ok(serde_json::to_value(ChatResponse {
                    content,
                    model: "fake".into(),
                    tier: req.tier,
                    ..Default::default()
                })?),
                _ => Err(OrbitError::unavailable("no scripted llm reply")),
            };
        }
        let def = self
            .defs
            .iter()
            .find(|d| d.name == intent)
            .cloned()
            .ok_or_else(|| OrbitError::not_found(format!("intent {intent}")))?;
        let gate = self.gate.lock().unwrap().clone();
        if let Some(g) = &gate {
            if let Err(e) = g.authorize(&ctx, &def, &input).await {
                g.record(&ctx, &def, &input, &Err(e.clone())).await;
                return Err(e);
            }
        }
        self.calls.lock().unwrap().push(Call {
            caller: ctx.caller.clone(),
            intent: intent.into(),
            input: input.clone(),
            approval_id: ctx.approval_id.clone(),
        });
        let out = if intent == "orbit.notify" {
            let n: Notification = serde_json::from_value(input.clone())?;
            self.notifier
                .notify(n)
                .await
                .map(|r| serde_json::to_value(r).unwrap())
        } else {
            let h = self.handlers.lock().unwrap();
            match h.get(intent) {
                Some(f) => f(input.clone()),
                None => Ok(json!({"ok": true})),
            }
        };
        if let Some(g) = &gate {
            g.record(&ctx, &def, &input, &out).await;
        }
        out
    }
    async fn list(&self) -> Vec<IntentDef> {
        self.defs.clone()
    }
    async fn list_events(&self) -> Vec<EventDef> {
        self.events.clone()
    }
}

// ---------------------------------------------------------------- harness

pub struct Harness {
    pub rt: Arc<AssistantRuntime>,
    pub inv: Arc<FakeInvoker>,
    pub cfg: Arc<MemConfig>,
    pub clock: Arc<ManualClock>,
    /// Gate's notifier (approval pushes).
    pub approval_push: Arc<LogNotifier>,
    pub events: EventBus,
}

/// 2026-10-26T07:33:20Z (a Monday)
pub const T0: i64 = 1_793_000_000_000;

pub fn harness() -> Harness {
    harness_with(OrbitConfig::default())
}

pub fn harness_with(cfg: OrbitConfig) -> Harness {
    let cfg = MemConfig::new(cfg);
    let inv = FakeInvoker::new();
    let clock = Arc::new(ManualClock::new(T0));
    let approval_push = Arc::new(LogNotifier::new(100));
    let events = EventBus::new();
    let opts = RuntimeOptions {
        clock: clock.clone(),
        assistant: AssistantOptions {
            model_backoff: Duration::from_millis(20),
            model_backoff_max: Duration::from_millis(40),
            ..Default::default()
        },
        scheduler: SchedulerOptions {
            tick: Duration::from_millis(20),
            ..Default::default()
        },
    };
    let rt = AssistantRuntime::with_options(
        AssistantDeps {
            node_name: "vps".into(),
            invoker: None,
            config: cfg.clone(),
            store: orbit_store::Store::open_in_memory().unwrap(),
            events: events.clone(),
            notifier: Some(approval_push.clone()),
        },
        opts,
    )
    .unwrap();
    // Same order as the agent: gate → router(gate) → set_invoker(router).
    inv.set_gate(rt.gate());
    *inv.bus.lock().unwrap() = Some(events.clone());
    assert!(rt.set_invoker(inv.clone()));
    Harness {
        rt,
        inv,
        cfg,
        clock,
        approval_push,
        events,
    }
}

pub fn user() -> DeviceId {
    DeviceId("iphone-device-id".into())
}

pub fn rpc_ctx() -> RpcCtx {
    RpcCtx {
        peer: user(),
        enrolled: true,
    }
}

impl Harness {
    pub async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        self.rt.rpc().call(&rpc_ctx(), method, params).await
    }

    /// Wait until the conversation reaches one of `statuses`.
    pub async fn wait_status(&self, id: &str, statuses: &[&str]) -> Conversation {
        for _ in 0..500 {
            let c = self.rt.assistant().get(id).await.unwrap();
            if statuses.contains(&c.status.as_str()) {
                return c;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let c = self.rt.assistant().get(id).await.unwrap();
        panic!(
            "conversation {id} stuck in {} (wanted {statuses:?}): {:#?}",
            c.status, c.messages
        );
    }

    pub async fn runs(&self, task_id: &str) -> Vec<TaskRun> {
        let v = self
            .rpc("tasks.runs", json!({"id": task_id, "limit": 100}))
            .await
            .unwrap();
        let mut runs: Vec<TaskRun> = serde_json::from_value(v).unwrap();
        runs.reverse(); // oldest first
        runs
    }

    pub fn task(&self, id: &str) -> TaskSpec {
        self.cfg
            .snapshot()
            .tasks
            .get(id)
            .cloned()
            .expect("task in config")
    }

    pub async fn audit(&self) -> Vec<AuditEntry> {
        let mut v: Vec<AuditEntry> =
            serde_json::from_value(self.rpc("audit.list", json!({"limit": 100})).await.unwrap())
                .unwrap();
        v.reverse();
        v
    }

    pub fn put_task(&self, task: Value) -> TaskSpec {
        let t: TaskSpec = serde_json::from_value(task).unwrap();
        self.cfg
            .edit(ConfigEdit {
                ops: vec![EditOp::Set {
                    path: vec!["tasks".into(), t.id.clone()],
                    value: serde_json::to_value(&t).unwrap(),
                }],
                message: String::new(),
            })
            .unwrap();
        t
    }
}

pub fn route(
    kind: &str,
    intents: &[&str],
    queries: &[&str],
    expected_calls: u32,
    writes: bool,
) -> Value {
    json!({"kind": kind, "intents": intents, "search_queries": queries, "expected_calls": expected_calls, "writes": writes, "reason": "test"})
}
