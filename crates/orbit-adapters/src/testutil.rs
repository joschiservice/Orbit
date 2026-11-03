//! Test doubles for building an [`AdapterContext`] without an agent: an in-memory
//! [`KvStore`] and a scriptable fake [`IntentInvoker`].

use async_trait::async_trait;
use orbit_core::paths::Secrets;
use orbit_core::{
    AdapterConfig, AdapterContext, EventBus, IntentCtx, IntentDef, IntentInvoker, KvStore,
    OrbitConfig, OrbitError, Result,
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// In-memory `KvStore`.
#[derive(Default)]
pub struct MemoryKv {
    map: Mutex<HashMap<(String, String), Value>>,
}

impl MemoryKv {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    pub fn len(&self) -> usize {
        self.map.lock().unwrap().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl KvStore for MemoryKv {
    async fn get(&self, namespace: &str, key: &str) -> Option<Value> {
        self.map
            .lock()
            .unwrap()
            .get(&(namespace.to_string(), key.to_string()))
            .cloned()
    }
    async fn put(&self, namespace: &str, key: &str, value: Value) {
        self.map
            .lock()
            .unwrap()
            .insert((namespace.to_string(), key.to_string()), value);
    }
    async fn delete(&self, namespace: &str, key: &str) {
        self.map
            .lock()
            .unwrap()
            .remove(&(namespace.to_string(), key.to_string()));
    }
}

type Handler = Box<dyn Fn(&str, &Value) -> Option<Result<Value>> + Send + Sync>;

/// Fake `IntentInvoker`: records calls and answers through an optional handler;
/// unknown intents return `not_found`.
#[derive(Default)]
pub struct FakeInvoker {
    pub calls: Mutex<Vec<(String, Value)>>,
    handler: Option<Handler>,
}

impl FakeInvoker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    pub fn with_handler(
        f: impl Fn(&str, &Value) -> Option<Result<Value>> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(FakeInvoker {
            calls: Mutex::new(vec![]),
            handler: Some(Box::new(f)),
        })
    }
}

#[async_trait]
impl IntentInvoker for FakeInvoker {
    async fn invoke(&self, _ctx: IntentCtx, intent: &str, input: Value) -> Result<Value> {
        self.calls
            .lock()
            .unwrap()
            .push((intent.to_string(), input.clone()));
        if let Some(h) = &self.handler {
            if let Some(r) = h(intent, &input) {
                return r;
            }
        }
        Err(OrbitError::not_found(format!("no such intent: {intent}")))
    }
    async fn list(&self) -> Vec<IntentDef> {
        vec![]
    }
}

/// Builder for an `AdapterContext` used in tests.
pub struct TestContext {
    pub id: String,
    pub kind: String,
    pub settings: Value,
    pub secrets: Secrets,
    pub kv: Arc<MemoryKv>,
    pub events: EventBus,
    pub config: OrbitConfig,
    pub invoker: Arc<dyn IntentInvoker>,
    /// `AdapterContext::cache_dir`: a fresh directory under the system temp dir.
    pub cache_dir: std::path::PathBuf,
}

/// A unique, not yet created directory under the system temp dir.
pub fn temp_cache_dir() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "orbit-adapter-test-{}-{}-{nanos}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ))
}

impl TestContext {
    pub fn new(kind: &str, settings: Value) -> Self {
        TestContext {
            id: kind.to_string(),
            kind: kind.to_string(),
            settings,
            secrets: Secrets::default(),
            kv: MemoryKv::new(),
            events: EventBus::new(),
            config: OrbitConfig::default(),
            invoker: FakeInvoker::new(),
            cache_dir: temp_cache_dir(),
        }
    }
    pub fn invoker(mut self, invoker: Arc<dyn IntentInvoker>) -> Self {
        self.invoker = invoker;
        self
    }
    pub fn secret(mut self, name: &str, value: &str) -> Self {
        self.secrets.insert(name, value);
        self
    }
    pub fn config(mut self, config: OrbitConfig) -> Self {
        self.config = config;
        self
    }
    pub fn build(&self) -> AdapterContext {
        let cfg = Arc::new(self.config.clone());
        AdapterContext {
            id: self.id.clone(),
            config: AdapterConfig {
                kind: self.kind.clone(),
                settings: self.settings.clone(),
                ..Default::default()
            },
            service: None,
            node_name: "test-node".into(),
            secrets: Arc::new(self.secrets.clone()),
            events: self.events.clone(),
            invoker: self.invoker.clone(),
            kv: self.kv.clone(),
            config_snapshot: Arc::new(move || cfg.clone()),
            cache_dir: self.cache_dir.clone(),
        }
    }
}
