//! Agent composition: builder, shared state ([`Core`]) and the background loops
//! (reconcile, metrics, adapters).

use crate::ambient::AnchorRpc;
use crate::context::AgentContext;
use crate::gate::BasicGate;
use crate::handler::AgentHandler;
use crate::mesh::Mesh;
use crate::notify::{AgentNotifier, HistoryNotifier};
use crate::router::Router;
use crate::transport;
use futures::future::BoxFuture;
use futures::StreamExt;
use orbit_assistant::{AssistantDeps, AssistantRuntime};
use orbit_config::ConfigLog;
use orbit_core::paths::{AgentSettings, Paths, Secrets};
use orbit_core::{
    Adapter, AdapterContext, AdapterFactory, ConfigEdit, ConfigStore, Desired, DeviceKey, EditOp,
    Event, EventBus, Notifier, OrbitConfig, OrbitError, PermissionGate, Result, RpcHandler,
    RunState, ServiceSpec, ServiceState,
};
use orbit_net::{OrbitClient, Server};
use orbit_proto::{LogLine, MetricsSample};
use orbit_push::LogNotifier;
use orbit_services::{NodeSampler, ServiceManager};
use orbit_store::Store;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// SQLite schema owned by the agent (namespace `agent`).
const MIGRATIONS: &[&str] = &["CREATE TABLE agent_enroll_tokens (
        secret_hash TEXT PRIMARY KEY, name TEXT NOT NULL, kind TEXT NOT NULL,
        expires_ms INTEGER NOT NULL, created_ms INTEGER NOT NULL,
        used_ms INTEGER NOT NULL DEFAULT 0, device_id TEXT NOT NULL DEFAULT '');
     CREATE TABLE agent_metrics (ts_ms INTEGER NOT NULL, sample TEXT NOT NULL);
     CREATE INDEX agent_metrics_ts ON agent_metrics(ts_ms);"];

/// Metrics history kept in SQLite.
const METRICS_RETENTION_MS: i64 = 24 * 3600 * 1000;

type CtxFn<T> = Box<dyn FnOnce(&AgentContext) -> T + Send>;
type StartHook = Box<dyn FnOnce(AgentContext) -> BoxFuture<'static, ()> + Send>;

pub struct Agent;

impl Agent {
    /// Bare agent: built-in intents only, [`BasicGate`], no notifier, no assistant.
    pub fn builder(paths: Paths) -> AgentBuilder {
        AgentBuilder {
            paths,
            settings: None,
            adapter_factories: vec![],
            rpc_handlers: vec![],
            gate: None,
            notifier: None,
            on_start: vec![],
            assistant: false,
            default_notifier: false,
        }
    }

    /// The production composition: all `orbit_adapters::factories()`, the assistant
    /// (its gate guards the router; RPCs and scheduler on the anchor) and the default
    /// notifier (APNs when configured + log).
    pub fn standard(paths: Paths) -> AgentBuilder {
        let mut b = Self::builder(paths)
            .with_assistant()
            .with_default_notifier();
        for f in orbit_adapters::factories() {
            b = b.adapter_factory(f);
        }
        b
    }
}

/// Configures plugins before the agent starts.
pub struct AgentBuilder {
    paths: Paths,
    settings: Option<AgentSettings>,
    adapter_factories: Vec<Arc<dyn AdapterFactory>>,
    rpc_handlers: Vec<CtxFn<Arc<dyn RpcHandler>>>,
    gate: Option<CtxFn<Arc<dyn PermissionGate>>>,
    notifier: Option<CtxFn<Arc<dyn Notifier>>>,
    on_start: Vec<StartHook>,
    assistant: bool,
    default_notifier: bool,
}

impl AgentBuilder {
    /// Override `agent.toml`.
    pub fn settings(mut self, s: AgentSettings) -> Self {
        self.settings = Some(s);
        self
    }
    pub fn adapter_factory(mut self, f: Arc<dyn AdapterFactory>) -> Self {
        self.adapter_factories.push(f);
        self
    }
    pub fn rpc_handler(mut self, h: Arc<dyn RpcHandler>) -> Self {
        self.rpc_handlers.push(Box::new(move |_| h));
        self
    }
    /// Build an RpcHandler from the agent context (invoker, store, config...).
    pub fn rpc_handler_with(
        mut self,
        f: impl FnOnce(&AgentContext) -> Arc<dyn RpcHandler> + Send + 'static,
    ) -> Self {
        self.rpc_handlers.push(Box::new(f));
        self
    }
    pub fn gate(mut self, g: Arc<dyn PermissionGate>) -> Self {
        self.gate = Some(Box::new(move |_| g));
        self
    }
    pub fn gate_with(
        mut self,
        f: impl FnOnce(&AgentContext) -> Arc<dyn PermissionGate> + Send + 'static,
    ) -> Self {
        self.gate = Some(Box::new(f));
        self
    }
    pub fn notifier(mut self, n: Arc<dyn Notifier>) -> Self {
        self.notifier = Some(Box::new(move |_| n));
        self
    }
    pub fn notifier_with(
        mut self,
        f: impl FnOnce(&AgentContext) -> Arc<dyn Notifier> + Send + 'static,
    ) -> Self {
        self.notifier = Some(Box::new(f));
        self
    }
    /// Wire `orbit_assistant::AssistantRuntime`: its gate replaces the router's gate
    /// (unless `gate()` was set); on the anchor its RPCs are registered and the
    /// standing-task scheduler runs.
    pub fn with_assistant(mut self) -> Self {
        self.assistant = true;
        self
    }
    /// Use [`AgentNotifier`] (APNs when configured, plus an in-memory log) unless
    /// `notifier()` was set.
    pub fn with_default_notifier(mut self) -> Self {
        self.default_notifier = true;
        self
    }
    /// Run a background task once the agent is up (e.g. the scheduler). It should
    /// return when `ctx.shutdown` is cancelled; it is aborted on shutdown otherwise.
    pub fn on_start<F, Fut>(mut self, f: F) -> Self
    where
        F: FnOnce(AgentContext) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        self.on_start.push(Box::new(move |ctx| Box::pin(f(ctx))));
        self
    }

    pub async fn start(self) -> anyhow::Result<RunningAgent> {
        let paths = self.paths;
        let settings = match self.settings {
            Some(s) => s,
            None => AgentSettings::load(&paths.agent_toml())?,
        };
        let key = DeviceKey::load_or_create(&paths.device_key())?;
        let owner = if paths.owner_key().exists() {
            Some(DeviceKey::load_or_create(&paths.owner_key())?)
        } else {
            None
        };
        let secrets = Secrets::load(&paths.secrets_toml())?;
        if !ConfigLog::exists(&paths.config_dir()) {
            anyhow::bail!(
                "{} is not initialized: run `orbit init` (first node) or `orbit join <token>`",
                paths.home.display()
            );
        }
        let log = Arc::new(ConfigLog::open(&paths.config_dir(), key.clone())?);
        let store = Store::open(&paths.db())?;
        store.migrate("agent", MIGRATIONS)?;
        store.migrate("notifications", crate::notify::MIGRATIONS)?;
        let services = ServiceManager::new(&settings.docker_host);
        let advertise = transport::advertise_addrs(&settings);
        let client = OrbitClient::new(&key)?;
        let node_name = settings.node_name.clone();
        let mesh = Arc::new(Mesh::new(client, node_name.clone(), key.id()));
        let shutdown = CancellationToken::new();
        let listen: SocketAddr = settings
            .listen
            .parse()
            .map_err(|e| anyhow::anyhow!("bad listen address {}: {e}", settings.listen))?;

        let core = Arc::new_cyclic(|weak| Core {
            paths: paths.clone(),
            settings: Arc::new(settings),
            node_name,
            key: key.clone(),
            owner,
            secrets: RwLock::new(Arc::new(secrets)),
            config: log.clone(),
            log,
            store,
            events: EventBus::new(),
            services,
            router: Arc::new(Router { core: weak.clone() }),
            mesh,
            adapters: RwLock::new(vec![]),
            adapter_runs: Mutex::new(vec![]),
            adapter_fingerprint: Mutex::new(String::new()),
            adapter_factories: self.adapter_factories,
            rpc_handlers: RwLock::new(vec![]),
            gate: RwLock::new(Arc::new(BasicGate)),
            notifier: RwLock::new(None),
            advertise,
            started: Instant::now(),
            latest_metrics: RwLock::new(None),
            sampler: Arc::new(Mutex::new(NodeSampler::new())),
            shutdown: shutdown.clone(),
            llm_cache: Mutex::new(HashMap::new()),
            known_states: Mutex::new(HashMap::new()),
            action_locks: Mutex::new(HashMap::new()),
            assistant: OnceLock::new(),
            notification_log: OnceLock::new(),
            secrets_stamp: Mutex::new(None),
            apps: Default::default(),
        });

        let ctx = core.context();
        if let Some(f) = self.notifier {
            *core.notifier.write().unwrap() = Some(f(&ctx));
        } else if self.default_notifier {
            let n = Arc::new(AgentNotifier::new(paths.clone(), core.config.clone()));
            let _ = core.notification_log.set(n.log());
            *core.notifier.write().unwrap() = Some(n);
        }
        // Persist every notification this node sends (notifications.list, ambient.feed).
        let wrapped = core
            .notifier()
            .map(|n| Arc::new(HistoryNotifier::new(n, core.store.clone())) as Arc<dyn Notifier>);
        *core.notifier.write().unwrap() = wrapped;
        let mut scheduler = false;
        if self.assistant {
            let rt = AssistantRuntime::new(AssistantDeps {
                node_name: core.node_name.clone(),
                invoker: None,
                config: core.config.clone(),
                store: core.store.clone(),
                events: core.events.clone(),
                notifier: core.notifier(),
            })?;
            *core.gate.write().unwrap() = rt.gate();
            rt.set_invoker(core.router.clone());
            if core.is_anchor() {
                core.rpc_handlers.write().unwrap().push(rt.rpc());
                scheduler = true;
            }
            let _ = core.assistant.set(rt);
        }
        if core.is_anchor() {
            core.rpc_handlers
                .write()
                .unwrap()
                .push(Arc::new(AnchorRpc::new(Arc::downgrade(&core))));
        }
        let ctx = core.context();
        if let Some(f) = self.gate {
            *core.gate.write().unwrap() = f(&ctx);
        }
        for f in self.rpc_handlers {
            let h = f(&ctx);
            core.rpc_handlers.write().unwrap().push(h);
        }

        let server = Arc::new(Server::bind(&key, listen)?);
        let local_addr = server.local_addr();
        tracing::info!(node = %core.node_name, device = %key.id().short(), %local_addr, advertise = ?core.advertise, "orbit-agent listening");

        let mut tasks = Vec::new();
        {
            let server = server.clone();
            let handler = Arc::new(AgentHandler { core: core.clone() });
            let cfg = core.config.clone();
            tasks.push(tokio::spawn(async move {
                server
                    .serve(handler, Arc::new(move |id| cfg.snapshot().is_enrolled(id)))
                    .await;
            }));
        }

        core.publish_self();
        core.rebuild_adapters(&core.config.snapshot());
        tasks.push(tokio::spawn(core.clone().adapters_loop()));
        tasks.push(tokio::spawn(core.clone().reconcile_loop()));
        tasks.push(tokio::spawn(core.clone().metrics_loop()));
        tasks.push(tokio::spawn(crate::mesh::run(core.clone())));
        tasks.push(tokio::spawn(crate::local_join::run(
            core.clone(),
            local_addr,
        )));
        tasks.push(tokio::spawn(crate::llm_gateway::run(core.clone())));
        if scheduler {
            if let Some(h) = core.assistant.get().and_then(|rt| rt.start_scheduler()) {
                tracing::info!("standing-task scheduler started (anchor)");
                tasks.push(h);
            }
        }
        for hook in self.on_start {
            tasks.push(tokio::spawn(hook(core.context())));
        }
        Ok(RunningAgent {
            core,
            server,
            tasks,
            local_addr,
        })
    }
}

/// A started agent.
pub struct RunningAgent {
    core: Arc<Core>,
    server: Arc<Server>,
    tasks: Vec<JoinHandle<()>>,
    local_addr: SocketAddr,
}

impl RunningAgent {
    pub fn context(&self) -> AgentContext {
        self.core.context()
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
    /// The assistant runtime (when built with `with_assistant`).
    pub fn assistant(&self) -> Option<Arc<AssistantRuntime>> {
        self.core.assistant.get().cloned()
    }
    /// Notifications seen by the default notifier (when built with `with_default_notifier`).
    pub fn notification_log(&self) -> Option<Arc<LogNotifier>> {
        self.core.notification_log.get().cloned()
    }

    pub async fn shutdown(self) {
        tracing::info!("shutting down");
        self.core.shutdown.cancel();
        self.server.close();
        self.core.mesh.disconnect_all();
        for h in self.core.adapter_runs.lock().unwrap().drain(..) {
            h.abort();
        }
        // Give loops a moment to observe cancellation, then abort the rest.
        tokio::time::sleep(Duration::from_millis(100)).await;
        for t in &self.tasks {
            t.abort();
        }
        if self.core.owner.is_some() {
            let _ = std::fs::remove_file(crate::local_join::path(&self.core.paths.home));
        }
        self.server.endpoint().wait_idle().await;
    }

    /// Run until SIGINT/SIGTERM, then shut down gracefully.
    pub async fn run_until_signal(self) {
        wait_for_signal().await;
        self.shutdown().await;
    }
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Shared agent state.
pub struct Core {
    pub(crate) paths: Paths,
    pub(crate) settings: Arc<AgentSettings>,
    pub(crate) node_name: String,
    pub(crate) key: DeviceKey,
    pub(crate) owner: Option<DeviceKey>,
    pub(crate) secrets: RwLock<Arc<Secrets>>,
    pub(crate) log: Arc<ConfigLog>,
    pub(crate) config: Arc<dyn ConfigStore>,
    pub(crate) store: Store,
    pub(crate) events: EventBus,
    pub(crate) services: ServiceManager,
    pub(crate) router: Arc<Router>,
    pub(crate) mesh: Arc<Mesh>,
    pub(crate) adapters: RwLock<Vec<Arc<dyn Adapter>>>,
    adapter_runs: Mutex<Vec<JoinHandle<()>>>,
    adapter_fingerprint: Mutex<String>,
    adapter_factories: Vec<Arc<dyn AdapterFactory>>,
    pub(crate) rpc_handlers: RwLock<Vec<Arc<dyn RpcHandler>>>,
    pub(crate) gate: RwLock<Arc<dyn PermissionGate>>,
    pub(crate) notifier: RwLock<Option<Arc<dyn Notifier>>>,
    pub(crate) advertise: Vec<String>,
    pub(crate) started: Instant,
    latest_metrics: RwLock<Option<MetricsSample>>,
    sampler: Arc<Mutex<NodeSampler>>,
    pub(crate) shutdown: CancellationToken,
    /// `llm.status` per node name, cached briefly.
    pub(crate) llm_cache: Mutex<HashMap<String, (Instant, Value)>>,
    known_states: Mutex<HashMap<String, RunState>>,
    action_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(crate) assistant: OnceLock<Arc<AssistantRuntime>>,
    notification_log: OnceLock<Arc<LogNotifier>>,
    /// secrets.toml modification time last loaded (adapters rebuild on change).
    secrets_stamp: Mutex<Option<std::time::SystemTime>>,
    /// Install jobs (`apps.*`).
    pub(crate) apps: crate::apps::Jobs,
}

impl Core {
    pub fn context(&self) -> AgentContext {
        AgentContext {
            node_name: self.node_name.clone(),
            device_id: self.key.id(),
            device_key: self.key.clone(),
            owner_key: self.owner.clone(),
            paths: self.paths.clone(),
            settings: self.settings.clone(),
            secrets: self.secrets.read().unwrap().clone(),
            config: self.config.clone(),
            invoker: self.router.clone(),
            events: self.events.clone(),
            store: self.store.clone(),
            kv: Arc::new(self.store.clone()),
            services: self.services.clone(),
            mesh: self.mesh.clone(),
            shutdown: self.shutdown.clone(),
            assistant: self.assistant.get().cloned(),
        }
    }

    pub(crate) fn is_anchor(&self) -> bool {
        self.settings.anchor
            || self
                .config
                .snapshot()
                .device(&self.key.id())
                .map(|d| d.anchor)
                .unwrap_or(false)
    }

    pub(crate) fn emit(&self, name: &str, payload: Value) {
        self.events
            .emit(Event::new(name, self.node_name.clone(), payload));
    }

    /// Keep this node's device record (addresses, anchor flag, os) current.
    fn publish_self(&self) {
        let cfg = self.config.snapshot();
        let id = self.key.id();
        let Some(d) = cfg.device(&id) else {
            tracing::warn!("this device is not enrolled in the config yet");
            return;
        };
        let base = vec!["devices".to_string(), id.0.clone()];
        let path = |k: &str| {
            let mut p = base.clone();
            p.push(k.to_string());
            p
        };
        let mut ops = vec![];
        if d.addrs != self.advertise {
            ops.push(EditOp::Set {
                path: path("addrs"),
                value: json!(self.advertise),
            });
        }
        if self.settings.anchor && !d.anchor {
            ops.push(EditOp::Set {
                path: path("anchor"),
                value: json!(true),
            });
        }
        let os = transport::os_name();
        if d.os != os {
            ops.push(EditOp::Set {
                path: path("os"),
                value: json!(os),
            });
        }
        if !ops.is_empty() {
            if let Err(e) = self.config.edit(ConfigEdit {
                ops,
                message: format!("{} addresses", self.node_name),
            }) {
                tracing::warn!("could not update own device record: {e}");
            }
        }
    }

    // ------------------------------------------------------------ services

    pub(crate) fn service_spec(&self, name: &str) -> Result<ServiceSpec> {
        self.config
            .snapshot()
            .services
            .get(name)
            .cloned()
            .ok_or_else(|| OrbitError::not_found(format!("no service named {name}")))
    }

    fn action_lock(&self, service: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.action_locks
            .lock()
            .unwrap()
            .entry(service.to_string())
            .or_default()
            .clone()
    }

    /// Record a newly observed state; emits `orbit.service.state_changed` on change.
    pub(crate) fn note_state(&self, st: &ServiceState) {
        let prev = self
            .known_states
            .lock()
            .unwrap()
            .insert(st.name.clone(), st.state);
        if let Some(prev) = prev {
            if prev != st.state {
                self.emit(
                    "orbit.service.state_changed",
                    json!({ "service": st.name, "node": st.node, "state": st.state, "previous": prev, "desired": st.desired, "detail": st.detail }),
                );
            }
        }
    }

    pub(crate) async fn local_status(
        &self,
        spec: &ServiceSpec,
        with_metrics: bool,
    ) -> ServiceState {
        let mut st = self.services.status(spec).await;
        if with_metrics && st.state == RunState::Running {
            if let Ok(Some(m)) =
                tokio::time::timeout(Duration::from_secs(3), self.services.metrics(spec)).await
            {
                st.cpu_pct = m.cpu_pct;
                st.mem_bytes = m.mem_bytes;
            }
        }
        self.note_state(&st);
        st.web_ui = st.web_ui.replace("{host}", &self.host());
        st
    }

    pub(crate) async fn list_local_services(&self) -> Vec<ServiceState> {
        let cfg = self.config.snapshot();
        let specs: Vec<ServiceSpec> = cfg.services_on(&self.node_name).cloned().collect();
        futures::future::join_all(specs.iter().map(|s| self.local_status(s, true))).await
    }

    /// Execute an action on a service pinned to this node, recording the desired state.
    pub(crate) async fn local_service_action(
        &self,
        spec: &ServiceSpec,
        action: &str,
    ) -> Result<String> {
        let desired = match action {
            "start" | "restart" | "update" => Desired::Running,
            "stop" => Desired::Stopped,
            other => return Err(OrbitError::invalid(format!("unknown action {other}"))),
        };
        let lock = self.action_lock(&spec.name);
        let _g = lock.lock().await;
        // Record intent first so the reconcile loop doesn't fight the action.
        if spec.desired != desired {
            self.config.edit(ConfigEdit {
                ops: vec![EditOp::Set {
                    path: vec!["services".into(), spec.name.clone(), "desired".into()],
                    value: serde_json::to_value(desired)?,
                }],
                message: format!("{action} {}", spec.name),
            })?;
        }
        let mut spec = spec.clone();
        spec.desired = desired;
        let result = self.services.action(&spec, action).await;
        let st = self.services.status(&spec).await;
        self.note_state(&st);
        result.map_err(|e| OrbitError::internal(format!("{action} {}: {e:#}", spec.name)))
    }

    /// Run a service action wherever the service lives.
    pub(crate) async fn service_action(&self, name: &str, action: &str) -> Result<String> {
        let spec = self.service_spec(name)?;
        if spec.node == self.node_name {
            return self.local_service_action(&spec, action).await;
        }
        let conn = self.mesh.conn(&spec.node).await?;
        let r = conn.service_action(name, action).await?;
        if r.ok {
            Ok(r.message)
        } else {
            Err(OrbitError::internal(r.message))
        }
    }

    /// Services of every reachable node.
    pub(crate) async fn list_all_services(&self) -> Vec<ServiceState> {
        let mut out = self.list_local_services().await;
        let conns = self.mesh.online_conns();
        let remote = futures::future::join_all(conns.into_iter().map(|c| async move {
            tokio::time::timeout(Duration::from_secs(10), c.list_service_states())
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default()
        }))
        .await;
        for r in remote {
            out.extend(r);
        }
        out
    }

    /// Last `lines` log lines of a service on any node.
    pub(crate) async fn collect_logs(&self, name: &str, lines: u32) -> Result<Vec<LogLine>> {
        let spec = self.service_spec(name)?;
        if spec.node == self.node_name {
            return Ok(self.services.logs(&spec, lines, false).collect().await);
        }
        let conn = self.mesh.conn(&spec.node).await?;
        let s = conn.tail_logs(name, lines, false).await?;
        let items: Vec<Result<LogLine>> = s.collect().await;
        items.into_iter().collect()
    }

    // ------------------------------------------------------------ metrics

    pub(crate) async fn sample_now(&self) -> MetricsSample {
        let sampler = self.sampler.clone();
        let name = self.node_name.clone();
        tokio::task::spawn_blocking(move || sampler.lock().unwrap().sample(&name))
            .await
            .unwrap_or_default()
    }

    /// Latest node sample (with per-service metrics), sampling now if none is fresh.
    pub(crate) async fn node_metrics(&self) -> MetricsSample {
        let max_age = (self.settings.metrics_interval_secs.max(1) * 2 * 1000) as i64;
        if let Some(m) = self.latest_metrics.read().unwrap().clone() {
            if orbit_core::now_ms() - m.ts_unix_ms < max_age {
                return m;
            }
        }
        self.sample_now().await
    }

    async fn metrics_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(
            self.settings.metrics_interval_secs.max(1),
        ));
        let mut last_prune = Instant::now() - Duration::from_secs(3600);
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => return,
                _ = tick.tick() => {}
            }
            let mut sample = self.sample_now().await;
            let cfg = self.config.snapshot();
            let specs: Vec<ServiceSpec> = cfg.services_on(&self.node_name).cloned().collect();
            let services = &self.services;
            let per = futures::future::join_all(specs.iter().map(|s| async move {
                tokio::time::timeout(Duration::from_secs(5), services.metrics(s))
                    .await
                    .ok()
                    .flatten()
                    .map(|mut m| {
                        m.name = s.name.clone();
                        m
                    })
            }))
            .await;
            sample.services = per.into_iter().flatten().collect();
            *self.latest_metrics.write().unwrap() = Some(sample.clone());
            let json = crate::metrics_json(&sample).to_string();
            let ts = sample.ts_unix_ms;
            let prune = last_prune.elapsed() > Duration::from_secs(600);
            if prune {
                last_prune = Instant::now();
            }
            let r = self
                .store
                .with(move |c| {
                    c.execute(
                        "INSERT INTO agent_metrics(ts_ms, sample) VALUES (?1, ?2)",
                        rusqlite::params![ts, json],
                    )?;
                    if prune {
                        c.execute(
                            "DELETE FROM agent_metrics WHERE ts_ms < ?1",
                            [ts - METRICS_RETENTION_MS],
                        )?;
                    }
                    Ok(())
                })
                .await;
            if let Err(e) = r {
                tracing::warn!("metrics insert failed: {e:#}");
            }
        }
    }

    /// Stored samples since `since_ms` (oldest first), at most `limit`.
    pub(crate) async fn metrics_history(&self, since_ms: i64, limit: usize) -> Vec<Value> {
        self.store
            .with(move |c| {
                let mut st = c.prepare("SELECT sample FROM agent_metrics WHERE ts_ms >= ?1 ORDER BY ts_ms DESC LIMIT ?2")?;
                let rows = st.query_map(rusqlite::params![since_ms, limit as i64], |r| r.get::<_, String>(0))?;
                let mut v: Vec<Value> = rows.filter_map(|r| r.ok()).filter_map(|s| serde_json::from_str(&s).ok()).collect();
                v.reverse();
                Ok(v)
            })
            .await
            .unwrap_or_default()
    }

    // ------------------------------------------------------------ reconcile

    async fn reconcile_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(
            self.settings.reconcile_interval_secs.max(1),
        ));
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => return,
                _ = tick.tick() => {}
            }
            self.reconcile_once().await;
        }
    }

    /// Converge services on this node toward their desired state.
    pub(crate) async fn reconcile_once(&self) {
        let cfg = self.config.snapshot();
        let specs: Vec<ServiceSpec> = cfg.services_on(&self.node_name).cloned().collect();
        for spec in specs {
            let lock = self.action_lock(&spec.name);
            let Ok(_g) = lock.try_lock() else { continue }; // an action is in flight
            let st = self.services.status(&spec).await;
            self.note_state(&st);
            let action = match (spec.desired, st.state) {
                (Desired::Running, RunState::Stopped | RunState::Failed) => "start",
                (Desired::Stopped, RunState::Running | RunState::Starting) => "stop",
                _ => continue,
            };
            tracing::info!(service = %spec.name, state = st.state.as_str(), "reconcile: {action}");
            if let Err(e) = self.services.action(&spec, action).await {
                tracing::warn!(service = %spec.name, "reconcile {action} failed: {e:#}");
            }
            let st = self.services.status(&spec).await;
            self.note_state(&st);
        }
    }

    // ------------------------------------------------------------ adapters

    async fn adapters_loop(self: Arc<Self>) {
        let mut rx = self.config.watch();
        let mut tick = tokio::time::interval(Duration::from_secs(3));
        *self.secrets_stamp.lock().unwrap() = self.secrets_mtime();
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => return,
                r = rx.changed() => {
                    if r.is_err() { return }
                    let cfg = rx.borrow_and_update().clone();
                    self.rebuild_adapters(&cfg);
                    self.emit("config.changed", json!({}));
                }
                _ = tick.tick() => {
                    // `orbit secret set` edits secrets.toml: rebuild adapters with the new values.
                    let m = self.secrets_mtime();
                    let changed = {
                        let mut g = self.secrets_stamp.lock().unwrap();
                        let c = *g != m;
                        *g = m;
                        c
                    };
                    if changed {
                        tracing::info!("secrets.toml changed: rebuilding adapters");
                        self.adapter_fingerprint.lock().unwrap().clear();
                        self.rebuild_adapters(&self.config.snapshot());
                    }
                }
            }
        }
    }

    fn secrets_mtime(&self) -> Option<std::time::SystemTime> {
        std::fs::metadata(self.paths.secrets_toml())
            .and_then(|m| m.modified())
            .ok()
    }

    /// (Re)build adapter instances that run on this node when their config changed.
    fn rebuild_adapters(self: &Arc<Self>, cfg: &OrbitConfig) {
        let anchor = self.is_anchor();
        let wanted: Vec<(String, orbit_core::AdapterConfig, Option<ServiceSpec>)> = cfg
            .adapters
            .iter()
            .filter_map(|(id, ac)| {
                let service = cfg.services.get(&ac.service).cloned();
                let node = if !ac.node.is_empty() {
                    ac.node.clone()
                } else {
                    service.as_ref().map(|s| s.node.clone()).unwrap_or_default()
                };
                let here = if node.is_empty() {
                    anchor
                } else {
                    node == self.node_name
                };
                here.then(|| (id.clone(), ac.clone(), service))
            })
            .collect();
        let fp = serde_json::to_string(
            &wanted
                .iter()
                .map(|(id, ac, s)| (id, ac, s))
                .collect::<Vec<_>>(),
        )
        .unwrap_or_default();
        {
            let mut cur = self.adapter_fingerprint.lock().unwrap();
            if *cur == fp {
                return;
            }
            *cur = fp;
        }
        for h in self.adapter_runs.lock().unwrap().drain(..) {
            h.abort();
        }
        if let Ok(s) = Secrets::load(&self.paths.secrets_toml()) {
            *self.secrets.write().unwrap() = Arc::new(s);
        }
        let secrets = self.secrets.read().unwrap().clone();
        let mut built: Vec<Arc<dyn Adapter>> = vec![];
        for (id, ac, service) in wanted {
            let Some(factory) = self.adapter_factories.iter().find(|f| f.kind() == ac.kind) else {
                tracing::warn!(adapter = %id, kind = %ac.kind, "no adapter factory for kind");
                continue;
            };
            let config = self.config.clone();
            let actx = AdapterContext {
                id: id.clone(),
                config: ac.clone(),
                service,
                node_name: self.node_name.clone(),
                secrets: secrets.clone(),
                events: self.events.clone(),
                invoker: self.router.clone(),
                kv: Arc::new(self.store.clone()),
                config_snapshot: Arc::new(move || config.snapshot()),
                cache_dir: self.paths.cache_dir(),
            };
            match factory.build(actx) {
                Ok(a) => {
                    tracing::info!(adapter = %id, kind = %ac.kind, "adapter started");
                    built.push(a);
                }
                Err(e) => tracing::warn!(adapter = %id, "adapter build failed: {e:#}"),
            }
        }
        let runs: Vec<JoinHandle<()>> = built
            .iter()
            .map(|a| tokio::spawn(a.clone().run()))
            .collect();
        *self.adapter_runs.lock().unwrap() = runs;
        *self.adapters.write().unwrap() = built;
    }

    pub(crate) fn adapters(&self) -> Vec<Arc<dyn Adapter>> {
        self.adapters.read().unwrap().clone()
    }

    pub(crate) fn notifier(&self) -> Option<Arc<dyn Notifier>> {
        self.notifier.read().unwrap().clone()
    }

    pub(crate) fn gate(&self) -> Arc<dyn PermissionGate> {
        self.gate.read().unwrap().clone()
    }
}
