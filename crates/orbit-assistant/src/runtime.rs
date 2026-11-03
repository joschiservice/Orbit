//! Composition root for the assistant on the anchor.

use crate::approvals::Approvals;
use crate::assistant::{Assistant, AssistantOptions};
use crate::clock::{Clock, SystemClock};
use crate::db::Db;
use crate::gate::AssistantGate;
use crate::llm::InvokerCell;
use crate::rpc::AssistantRpc;
use crate::scheduler::{Scheduler, SchedulerOptions};
use orbit_core::{ConfigStore, EventBus, IntentInvoker, Notifier, PermissionGate, RpcHandler};
use orbit_store::Store;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub struct AssistantDeps {
    pub node_name: String,
    /// May be `None` at construction: the agent's router needs the gate first. Call
    /// [`AssistantRuntime::set_invoker`] once the router exists.
    pub invoker: Option<Arc<dyn IntentInvoker>>,
    pub config: Arc<dyn ConfigStore>,
    pub store: Store,
    pub events: EventBus,
    /// Used for "Orbit wants to …" approval pushes (task notifications go through `orbit.notify`).
    pub notifier: Option<Arc<dyn Notifier>>,
}

#[derive(Clone)]
pub struct RuntimeOptions {
    pub clock: Arc<dyn Clock>,
    pub assistant: AssistantOptions,
    pub scheduler: SchedulerOptions,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        RuntimeOptions {
            clock: Arc::new(SystemClock),
            assistant: AssistantOptions::default(),
            scheduler: SchedulerOptions::default(),
        }
    }
}

pub struct AssistantRuntime {
    config: Arc<dyn ConfigStore>,
    db: Db,
    invoker: InvokerCell,
    gate: Arc<AssistantGate>,
    assistant: Arc<Assistant>,
    scheduler: Arc<Scheduler>,
    approvals: Approvals,
    scheduler_started: AtomicBool,
}

impl AssistantRuntime {
    pub fn new(deps: AssistantDeps) -> anyhow::Result<Arc<Self>> {
        Self::with_options(deps, RuntimeOptions::default())
    }

    pub fn with_options(deps: AssistantDeps, opts: RuntimeOptions) -> anyhow::Result<Arc<Self>> {
        let db = Db::new(deps.store)?;
        let invoker = InvokerCell::new();
        if let Some(inv) = deps.invoker {
            invoker.set(inv);
        }
        let gate = Arc::new(AssistantGate::new(
            deps.node_name.clone(),
            db.clone(),
            deps.config.clone(),
            deps.events.clone(),
            deps.notifier,
            opts.clock.clone(),
        ));
        let assistant = Arc::new(Assistant::new(
            deps.node_name.clone(),
            invoker.clone(),
            db.clone(),
            deps.events.clone(),
            opts.clock.clone(),
            opts.assistant,
        ));
        let scheduler = Arc::new(Scheduler::new(
            deps.node_name,
            invoker.clone(),
            deps.config.clone(),
            db.clone(),
            deps.events,
            gate.clone(),
            opts.clock.clone(),
            opts.scheduler,
        ));
        let approvals = Approvals::new(
            db.clone(),
            deps.config.clone(),
            assistant.clone(),
            scheduler.clone(),
            opts.clock,
        );
        Ok(Arc::new(AssistantRuntime {
            config: deps.config,
            db,
            invoker,
            gate,
            assistant,
            scheduler,
            approvals,
            scheduler_started: AtomicBool::new(false),
        }))
    }

    /// Wire the intent router. Returns false if an invoker was already set.
    pub fn set_invoker(&self, invoker: Arc<dyn IntentInvoker>) -> bool {
        self.invoker.set(invoker)
    }

    /// The permission gate for the agent's intent router.
    pub fn gate(&self) -> Arc<dyn PermissionGate> {
        self.gate.clone()
    }
    /// Concrete gate (create approvals, inspect grants).
    pub fn assistant_gate(&self) -> Arc<AssistantGate> {
        self.gate.clone()
    }

    pub fn rpc(self: &Arc<Self>) -> Arc<dyn RpcHandler> {
        Arc::new(AssistantRpc::new(self.clone()))
    }

    pub fn assistant(&self) -> Arc<Assistant> {
        self.assistant.clone()
    }
    pub fn scheduler(&self) -> Arc<Scheduler> {
        self.scheduler.clone()
    }
    pub fn approvals(&self) -> &Approvals {
        &self.approvals
    }
    pub fn config(&self) -> &Arc<dyn ConfigStore> {
        &self.config
    }
    pub(crate) fn db(&self) -> &Db {
        &self.db
    }

    /// For model pickers: what Auto uses (`{quick, work}` model names) and the chat models
    /// Local AI can run (`llm.models`; empty with `error` when it is unreachable).
    pub async fn models(&self) -> serde_json::Value {
        let cfg = self.config.snapshot();
        let auto =
            serde_json::json!({ "quick": cfg.models.quick.model, "work": cfg.models.work.model });
        let listed = match self.invoker.get() {
            Ok(inv) => {
                inv.invoke(
                    orbit_core::IntentCtx::system(),
                    "llm.models",
                    serde_json::json!({}),
                )
                .await
            }
            Err(e) => Err(e),
        };
        match listed {
            Ok(v) => serde_json::json!({ "auto": auto, "models": v["models"], "error": null }),
            Err(e) => serde_json::json!({ "auto": auto, "models": [], "error": e.message }),
        }
    }

    /// When the scheduler will next run a time-triggered task (never before `now_ms`;
    /// `None` for event triggers or an invalid cron). Used by `ambient.feed`.
    pub async fn next_run_ms(&self, task: &orbit_core::TaskSpec, now_ms: i64) -> Option<i64> {
        let st = self.db.task_state(&task.id).await.unwrap_or_default();
        crate::scheduler::next_run_after(task, &st, now_ms)
    }

    /// Spawn the standing-task scheduler (anchor only) and resume interrupted
    /// conversations. Idempotent: returns `None` if already started.
    pub fn start_scheduler(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        if self.scheduler_started.swap(true, Ordering::SeqCst) {
            return None;
        }
        let assistant = self.assistant.clone();
        tokio::spawn(async move { assistant.recover().await });
        Some(tokio::spawn(self.scheduler.clone().run()))
    }
}
