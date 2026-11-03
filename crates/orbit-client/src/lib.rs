//! Orbit client library: the engine behind the Apple app (`orbit-ffi`).
//!
//! * [`Client::open`] loads/creates the device key and the local config replica in a
//!   data dir; [`Client::join`] enrolls the device as a `client` with a join token.
//! * A peer set mirrors `config.nodes()`: every node gets a supervisor that connects
//!   lazily, tracks online state + latency (ping RTT), streams metrics
//!   (`WatchMetrics`) and events (`Subscribe`), and reconnects with backoff.
//! * Config is a local replica (works offline), synced with online nodes every ~15 s
//!   and right after local edits.
//! * [`Client::call`] implements the JSON "Client API" of docs/ARCHITECTURE.md
//!   (see [`router`]); [`Client::subscribe`] delivers `orbit_core::Event` JSON
//!   (node events deduplicated by id, plus synthetic `metrics.sample` and
//!   `orbit.node.online` / `orbit.node.offline`).
//!
//! Pure client: depends on orbit-core/proto/net/config only (builds for iOS).

mod peers;
mod replica;
pub mod router;

use orbit_core::{ConfigStore, DeviceId, DeviceKey, DeviceKind, Event, OrbitError, Result};
use orbit_net::OrbitClient;
use peers::PeerSet;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::Notify;

/// Interval of the background config sync.
pub const SYNC_INTERVAL: Duration = Duration::from_secs(15);
/// Metrics stream interval requested from nodes.
pub const METRICS_INTERVAL_MS: u32 = 2000;

pub type EventCallback = Arc<dyn Fn(String) + Send + Sync>;

struct Subscription {
    patterns: Vec<String>,
    callback: EventCallback,
}

pub(crate) struct Inner {
    pub(crate) data_dir: PathBuf,
    pub(crate) key: DeviceKey,
    pub(crate) net: OrbitClient,
    pub(crate) rt: Handle,
    pub(crate) replica: RwLock<Option<Arc<dyn ConfigStore>>>,
    pub(crate) peers: PeerSet,
    subs: Mutex<HashMap<u64, Subscription>>,
    next_sub: AtomicU64,
    seen: Mutex<(HashSet<String>, VecDeque<String>)>,
    pub(crate) sync_now: Arc<Notify>,
    /// intent name → node names listing it (refreshed on every intents fan-out).
    pub(crate) intent_nodes: Mutex<HashMap<String, Vec<String>>>,
    started: Mutex<bool>,
}

/// The client. Cheap to clone; background tasks stop when the last clone drops.
#[derive(Clone)]
pub struct Client {
    pub(crate) inner: Arc<Inner>,
}

impl Client {
    /// Opens (or creates) the client state in `data_dir`: `device.key` and `config/`.
    /// Must be called inside a tokio runtime (tasks are spawned on it).
    pub fn open(data_dir: impl AsRef<Path>) -> anyhow::Result<Client> {
        let rt = Handle::try_current()
            .map_err(|_| anyhow::anyhow!("Client::open needs a tokio runtime"))?;
        let data_dir = data_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&data_dir)?;
        let key = DeviceKey::load_or_create(&data_dir.join("device.key"))?;
        let net = OrbitClient::new(&key)?;
        let replica = replica::open_existing(&data_dir.join("config"), &key)?;
        let client = Client {
            inner: Arc::new(Inner {
                data_dir,
                key,
                net: net.clone(),
                rt,
                replica: RwLock::new(replica),
                peers: PeerSet::new(net),
                subs: Mutex::new(HashMap::new()),
                next_sub: AtomicU64::new(1),
                seen: Mutex::new((HashSet::new(), VecDeque::new())),
                sync_now: Arc::new(Notify::new()),
                intent_nodes: Mutex::new(HashMap::new()),
                started: Mutex::new(false),
            }),
        };
        if client.is_enrolled() {
            client.start();
        }
        Ok(client)
    }

    pub fn device_id(&self) -> DeviceId {
        self.inner.key.id()
    }

    pub fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }

    pub(crate) fn replica(&self) -> Option<Arc<dyn ConfigStore>> {
        self.inner.replica.read().unwrap().clone()
    }

    /// Enrolled = the local replica lists this device (not revoked).
    pub fn is_enrolled(&self) -> bool {
        self.replica()
            .map(|r| r.snapshot().is_enrolled(&self.device_id()))
            .unwrap_or(false)
    }

    /// Enroll this device as a `client` with a join token (see `orbit enroll --client`).
    pub async fn join(&self, token: &str, device_name: &str) -> Result<()> {
        if self.is_enrolled() {
            return Ok(());
        }
        let t = orbit_config::enroll::JoinToken::decode(token)
            .map_err(|e| OrbitError::invalid(e.to_string()))?;
        if t.is_expired() {
            return Err(OrbitError::invalid("join token expired"));
        }
        let name = if device_name.trim().is_empty() {
            t.name.clone()
        } else {
            device_name.trim().to_string()
        };
        let conn = self
            .inner
            .net
            .connect(&t.addr, Some(&DeviceId(t.node_device_id.clone())))
            .await?;
        let r = conn
            .rpc(
                "enroll.join",
                json!({ "token": token.trim(), "name": name, "kind": DeviceKind::Client, "addrs": [], "os": os_name() }),
            )
            .await?;
        if r["owner_key"].as_str() != Some(t.owner_key.as_str()) {
            return Err(OrbitError::new(
                orbit_core::ErrorCode::Unauthenticated,
                "node answered with a different owner key",
            ));
        }
        let changes = conn.config_pull(vec![]).await?;
        let dir = self.inner.data_dir.join("config");
        let log = replica::create_joining(&dir, &self.inner.key, &t.owner_key)
            .map_err(OrbitError::from)?;
        let rep = log.merge(changes)?;
        conn.close();
        if !log.snapshot().is_enrolled(&self.device_id()) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(OrbitError::internal(format!(
                "enrollment not visible after config pull ({} rejected: {:?})",
                rep.rejected, rep.reasons
            )));
        }
        *self.inner.replica.write().unwrap() = Some(log);
        self.start();
        Ok(())
    }

    /// Starts background work (peer supervisors, sync, config watch). Idempotent.
    fn start(&self) {
        let mut started = self.inner.started.lock().unwrap();
        if *started {
            return;
        }
        let Some(replica) = self.replica() else {
            return;
        };
        *started = true;
        let weak = Arc::downgrade(&self.inner);
        // Peer set follows the config.
        let mut watch = replica.watch();
        self.inner.peers.reconcile(self, &replica.snapshot());
        let w = weak.clone();
        self.inner.rt.spawn(async move {
            while watch.changed().await.is_ok() {
                let Some(inner) = w.upgrade() else { return };
                let c = Client { inner };
                let snap = watch.borrow_and_update().clone();
                c.inner.peers.reconcile(&c, &snap);
            }
        });
        // Config sync loop.
        let kick = self.inner.sync_now.clone();
        self.inner.rt.spawn(async move {
            loop {
                {
                    let Some(inner) = weak.upgrade() else { return };
                    let _ = Client { inner }.sync().await;
                }
                tokio::select! {
                    _ = tokio::time::sleep(SYNC_INTERVAL) => {}
                    _ = kick.notified() => { tokio::time::sleep(Duration::from_millis(150)).await; }
                }
            }
        });
    }

    /// Pull + push with every online node. Returns `(pulled, pushed)` change counts.
    pub async fn sync(&self) -> Result<(u32, u32)> {
        let replica = self.replica().ok_or_else(|| {
            OrbitError::new(orbit_core::ErrorCode::Unauthenticated, "not enrolled")
        })?;
        let conns = self.inner.peers.online_conns();
        if conns.is_empty() {
            return Err(OrbitError::unavailable("no node is online"));
        }
        let (mut pulled, mut pushed) = (0u32, 0u32);
        let mut any_ok = false;
        for (_, conn) in conns {
            let pull = async {
                let changes = conn.config_pull(replica.known_hashes()).await?;
                let rep = replica.merge(changes)?;
                Ok::<u32, OrbitError>(rep.accepted)
            };
            match pull.await {
                Ok(n) => {
                    pulled += n;
                    any_ok = true;
                }
                Err(e) => tracing::debug!("config pull from {}: {e}", conn.addr()),
            }
            let push = async {
                let known: Vec<Vec<u8>> = conn
                    .rpc("config.known", json!({}))
                    .await?
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|h| h.as_str().and_then(|s| hex::decode(s).ok()))
                            .collect()
                    })
                    .unwrap_or_default();
                let missing = replica.missing_for(&known);
                if missing.is_empty() {
                    return Ok::<u32, OrbitError>(0);
                }
                let n = missing.len() as u32;
                conn.config_push(missing).await?;
                Ok(n)
            };
            match push.await {
                Ok(n) => pushed += n,
                Err(e) => tracing::debug!("config push to {}: {e}", conn.addr()),
            }
        }
        if !any_ok {
            return Err(OrbitError::unavailable(
                "config sync failed with every node",
            ));
        }
        Ok((pulled, pushed))
    }

    /// `method` + JSON params → JSON result (the Client API).
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        router::call(self, method, params).await
    }

    /// Same as [`call`](Self::call) with JSON strings.
    pub async fn call_json(&self, method: &str, params_json: &str) -> Result<String> {
        let params = if params_json.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(params_json)?
        };
        Ok(self.call(method, params).await?.to_string())
    }

    /// Subscribe to events by glob patterns; `callback` gets `orbit_core::Event` JSON.
    pub fn subscribe(&self, patterns: Vec<String>, callback: EventCallback) -> u64 {
        let id = self.inner.next_sub.fetch_add(1, Ordering::Relaxed);
        self.inner
            .subs
            .lock()
            .unwrap()
            .insert(id, Subscription { patterns, callback });
        id
    }

    pub fn unsubscribe(&self, id: u64) {
        self.inner.subs.lock().unwrap().remove(&id);
    }

    /// Deliver an event to matching subscribers (deduplicated by event id).
    pub(crate) fn dispatch(&self, ev: &Event) {
        {
            let mut seen = self.inner.seen.lock().unwrap();
            if !seen.0.insert(ev.id.clone()) {
                return;
            }
            seen.1.push_back(ev.id.clone());
            if seen.1.len() > 4096 {
                if let Some(old) = seen.1.pop_front() {
                    seen.0.remove(&old);
                }
            }
        }
        let targets: Vec<EventCallback> = self
            .inner
            .subs
            .lock()
            .unwrap()
            .values()
            .filter(|s| {
                s.patterns
                    .iter()
                    .any(|p| orbit_core::glob_match(p, &ev.name))
            })
            .map(|s| s.callback.clone())
            .collect();
        if targets.is_empty() {
            return;
        }
        let Ok(json) = serde_json::to_string(ev) else {
            return;
        };
        for cb in targets {
            cb(json.clone());
        }
    }

    /// Stops all background work and closes connections.
    pub fn shutdown(&self) {
        self.inner.peers.shutdown();
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.peers.shutdown();
    }
}

pub(crate) fn os_name() -> String {
    format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH)
}
