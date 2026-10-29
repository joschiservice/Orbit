//! Peer mesh: connections to every other enrolled node, online/offline tracking,
//! cached intent lists, periodic config sync and (on the anchor) event relay.

use crate::agent::Core;
use futures::StreamExt;
use orbit_core::{DeviceId, EventDef, IntentDef, OrbitError, Result};
use orbit_net::{NodeConn, OrbitClient, Peer};
use orbit_proto::Pong;
use serde::Serialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

const TICK: Duration = Duration::from_secs(2);
const SYNC_EVERY: Duration = Duration::from_secs(15);
const INTENTS_EVERY: Duration = Duration::from_secs(60);
const MAX_BACKOFF_SECS: u64 = 30;

/// Status of one node as seen from this agent.
#[derive(Debug, Clone, Serialize)]
pub struct NodeStatus {
    pub device_id: String,
    pub name: String,
    pub online: bool,
    pub anchor: bool,
    pub addrs: Vec<String>,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub rtt_ms: Option<f64>,
    pub is_self: bool,
}

#[derive(Default)]
pub(crate) struct PeerState {
    pub online: bool,
    pub intents: Vec<IntentDef>,
    pub events: Vec<EventDef>,
    pub pong: Option<Pong>,
    relay: Option<JoinHandle<()>>,
    next_attempt: Option<Instant>,
    backoff_secs: u64,
}

pub(crate) struct PeerEntry {
    pub device_id: DeviceId,
    pub name: RwLock<String>,
    pub anchor: AtomicBool,
    pub peer: Peer,
    pub state: Mutex<PeerState>,
    connecting: AtomicBool,
}

impl PeerEntry {
    pub fn name(&self) -> String {
        self.name.read().unwrap().clone()
    }
    pub fn online(&self) -> bool {
        self.state.lock().unwrap().online && self.peer.is_connected()
    }
}

/// Connections to the other nodes of this Orbit.
pub struct Mesh {
    client: OrbitClient,
    self_name: String,
    self_id: DeviceId,
    peers: RwLock<BTreeMap<String, Arc<PeerEntry>>>,
}

impl Mesh {
    pub fn new(client: OrbitClient, self_name: String, self_id: DeviceId) -> Self {
        Mesh {
            client,
            self_name,
            self_id,
            peers: RwLock::new(BTreeMap::new()),
        }
    }

    pub fn client(&self) -> &OrbitClient {
        &self.client
    }

    pub(crate) fn entries(&self) -> Vec<Arc<PeerEntry>> {
        self.peers.read().unwrap().values().cloned().collect()
    }

    fn entry_by_name(&self, name: &str) -> Option<Arc<PeerEntry>> {
        self.entries().into_iter().find(|e| e.name() == name)
    }

    /// Other nodes (not including this one).
    pub fn nodes(&self) -> Vec<NodeStatus> {
        self.entries()
            .into_iter()
            .map(|e| {
                let st = e.state.lock().unwrap();
                let conn = e.peer.current();
                let online = st.online && conn.is_some();
                NodeStatus {
                    device_id: e.device_id.0.clone(),
                    name: e.name(),
                    online,
                    anchor: e.anchor.load(Ordering::Relaxed),
                    addrs: e.peer.addrs(),
                    version: st
                        .pong
                        .as_ref()
                        .map(|p| p.version.clone())
                        .unwrap_or_default(),
                    os: st.pong.as_ref().map(|p| p.os.clone()).unwrap_or_default(),
                    arch: st.pong.as_ref().map(|p| p.arch.clone()).unwrap_or_default(),
                    rtt_ms: conn
                        .filter(|_| online)
                        .map(|c| c.rtt().as_secs_f64() * 1000.0),
                    is_self: false,
                }
            })
            .collect()
    }

    pub fn is_online(&self, name: &str) -> bool {
        self.entry_by_name(name)
            .map(|e| e.online())
            .unwrap_or(false)
    }

    /// Connection to the node named `name` (connects if needed).
    pub async fn conn(&self, name: &str) -> Result<NodeConn> {
        if name == self.self_name {
            return Err(OrbitError::invalid("that is this node"));
        }
        let e = self
            .entry_by_name(name)
            .ok_or_else(|| OrbitError::not_found(format!("unknown node {name}")))?;
        e.peer.conn().await.map_err(|err| {
            OrbitError::unavailable(format!("node {name} is offline: {}", err.message))
        })
    }

    /// Connection to the anchor node (if it is another node).
    pub async fn anchor_conn(&self) -> Result<NodeConn> {
        let e = self
            .entries()
            .into_iter()
            .find(|e| e.anchor.load(Ordering::Relaxed))
            .ok_or_else(|| OrbitError::unavailable("no anchor node known"))?;
        e.peer.conn().await
    }

    pub fn anchor_name(&self) -> Option<String> {
        self.entries()
            .into_iter()
            .find(|e| e.anchor.load(Ordering::Relaxed))
            .map(|e| e.name())
    }

    pub fn online_conns(&self) -> Vec<NodeConn> {
        self.entries()
            .into_iter()
            .filter(|e| e.online())
            .filter_map(|e| e.peer.current())
            .collect()
    }

    /// (node name, intents) of each online peer.
    pub(crate) fn online_intents(&self) -> Vec<(String, Vec<IntentDef>, Vec<EventDef>)> {
        self.entries()
            .into_iter()
            .filter(|e| e.online())
            .map(|e| {
                let st = e.state.lock().unwrap();
                (e.name(), st.intents.clone(), st.events.clone())
            })
            .collect()
    }

    pub fn disconnect_all(&self) {
        for e in self.entries() {
            if let Some(h) = e.state.lock().unwrap().relay.take() {
                h.abort();
            }
            e.peer.disconnect();
        }
    }

    /// Align the peer set with the enrolled nodes in config.
    fn update_peers(&self, cfg: &orbit_core::OrbitConfig) {
        let mut peers = self.peers.write().unwrap();
        let wanted: BTreeMap<String, orbit_core::Device> = cfg
            .nodes()
            .filter(|(id, _)| id.as_str() != self.self_id.as_str())
            .map(|(id, d)| (id.clone(), d.clone()))
            .collect();
        peers.retain(|id, e| {
            let keep = wanted.contains_key(id);
            if !keep {
                e.peer.disconnect();
                if let Some(h) = e.state.lock().unwrap().relay.take() {
                    h.abort();
                }
            }
            keep
        });
        for (id, d) in wanted {
            match peers.get(&id) {
                Some(e) => {
                    if e.peer.addrs() != d.addrs {
                        e.peer.set_addrs(d.addrs.clone());
                    }
                    *e.name.write().unwrap() = d.name.clone();
                    e.anchor.store(d.anchor, Ordering::Relaxed);
                }
                None => {
                    let device_id = DeviceId(id.clone());
                    let e = PeerEntry {
                        device_id: device_id.clone(),
                        name: RwLock::new(d.name.clone()),
                        anchor: AtomicBool::new(d.anchor),
                        peer: Peer::new(self.client.clone(), d.addrs.clone(), Some(device_id)),
                        state: Mutex::new(PeerState::default()),
                        connecting: AtomicBool::new(false),
                    };
                    peers.insert(id, Arc::new(e));
                }
            }
        }
    }
}

/// The mesh supervisor loop.
pub(crate) async fn run(core: Arc<Core>) {
    let mut cfg_rx = core.config.watch();
    core.mesh.update_peers(&core.config.snapshot());
    let mut tick = tokio::time::interval(TICK);
    let mut sync_tick = tokio::time::interval(SYNC_EVERY);
    let mut intents_tick = tokio::time::interval(INTENTS_EVERY);
    loop {
        tokio::select! {
            _ = core.shutdown.cancelled() => return,
            _ = tick.tick() => {
                core.mesh.update_peers(&core.config.snapshot());
                for e in core.mesh.entries() {
                    let due = {
                        let st = e.state.lock().unwrap();
                        !st.online && st.next_attempt.map(|t| Instant::now() >= t).unwrap_or(true)
                    };
                    if due && !e.connecting.swap(true, Ordering::SeqCst) {
                        tokio::spawn(connect_peer(core.clone(), e));
                    }
                }
            }
            _ = sync_tick.tick() => {
                for e in core.mesh.entries().into_iter().filter(|e| e.online()) {
                    let core = core.clone();
                    tokio::spawn(async move { if let Some(c) = e.peer.current() { sync_config(&core, &e, &c).await; } });
                }
            }
            _ = intents_tick.tick() => {
                for e in core.mesh.entries().into_iter().filter(|e| e.online()) {
                    let core = core.clone();
                    tokio::spawn(async move { if let Some(c) = e.peer.current() { refresh_intents(&core, &e, &c).await; } });
                }
            }
            r = cfg_rx.changed() => {
                if r.is_err() { return; }
                let cfg = cfg_rx.borrow_and_update().clone();
                core.mesh.update_peers(&cfg);
                // Adapters on peers may have changed: refresh their intents shortly.
                {
                    let core = core.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        refresh_all_intents(&core).await;
                    });
                }
                // Push local edits (and merges) right away.
                for e in core.mesh.entries().into_iter().filter(|e| e.online()) {
                    let core = core.clone();
                    tokio::spawn(async move { if let Some(c) = e.peer.current() { sync_config(&core, &e, &c).await; } });
                }
            }
        }
    }
}

async fn connect_peer(core: Arc<Core>, e: Arc<PeerEntry>) {
    let result = async {
        let conn = e.peer.conn().await?;
        let pong = tokio::time::timeout(Duration::from_secs(5), conn.ping())
            .await
            .map_err(|_| OrbitError::unavailable("ping timed out"))??;
        Ok::<_, OrbitError>((conn, pong))
    }
    .await;
    match result {
        Ok((conn, pong)) => {
            {
                let mut st = e.state.lock().unwrap();
                st.online = true;
                st.pong = Some(pong);
                st.backoff_secs = 0;
                st.next_attempt = None;
            }
            let name = e.name();
            tracing::info!(node = %name, addr = %conn.addr(), "peer online");
            core.emit(
                "orbit.node.online",
                json!({ "device_id": e.device_id.0, "name": name }),
            );
            refresh_intents(&core, &e, &conn).await;
            sync_config(&core, &e, &conn).await;
            if core.is_anchor() {
                let relay = tokio::spawn(relay_events(core.clone(), conn.clone(), name.clone()));
                if let Some(old) = e.state.lock().unwrap().relay.replace(relay) {
                    old.abort();
                }
            }
            e.connecting.store(false, Ordering::SeqCst);
            // Watch for disconnect.
            conn.closed().await;
            let was_online = {
                let mut st = e.state.lock().unwrap();
                let was = st.online;
                st.online = false;
                if let Some(h) = st.relay.take() {
                    h.abort();
                }
                st.next_attempt = Some(Instant::now() + TICK);
                was
            };
            if was_online && !core.shutdown.is_cancelled() {
                tracing::info!(node = %e.name(), "peer offline");
                core.emit(
                    "orbit.node.offline",
                    json!({ "device_id": e.device_id.0, "name": e.name() }),
                );
            }
        }
        Err(err) => {
            let mut st = e.state.lock().unwrap();
            st.backoff_secs = (st.backoff_secs.max(1) * 2).min(MAX_BACKOFF_SECS);
            st.next_attempt = Some(Instant::now() + Duration::from_secs(st.backoff_secs));
            tracing::debug!(node = %e.name(), "peer unreachable: {}", err.message);
            e.connecting.store(false, Ordering::SeqCst);
        }
    }
}

/// Re-fetch the intent lists of all online peers (concurrently).
pub(crate) async fn refresh_all_intents(core: &Core) {
    let entries: Vec<_> = core
        .mesh
        .entries()
        .into_iter()
        .filter(|e| e.online())
        .collect();
    futures::future::join_all(entries.iter().map(|e| async move {
        if let Some(c) = e.peer.current() {
            refresh_intents(core, e, &c).await;
        }
    }))
    .await;
}

pub(crate) async fn refresh_intents(_core: &Core, e: &PeerEntry, conn: &NodeConn) {
    match tokio::time::timeout(Duration::from_secs(10), conn.list_intents()).await {
        Ok(Ok((intents, events))) => {
            let mut st = e.state.lock().unwrap();
            st.intents = intents;
            st.events = events;
        }
        Ok(Err(err)) => tracing::debug!(node = %e.name(), "list intents failed: {}", err.message),
        Err(_) => tracing::debug!(node = %e.name(), "list intents timed out"),
    }
}

/// Set reconciliation with one peer: pull what we lack, push what it lacks.
pub(crate) async fn sync_config(core: &Core, e: &PeerEntry, conn: &NodeConn) {
    let r: Result<()> = async {
        let changes = conn.config_pull(core.config.known_hashes()).await?;
        if !changes.is_empty() {
            let rep = core.config.merge(changes)?;
            if rep.rejected > 0 {
                tracing::warn!(node = %e.name(), "rejected {} config changes: {:?}", rep.rejected, rep.reasons);
            }
        }
        let theirs = conn.rpc("config.known", json!({})).await?;
        let theirs: Vec<Vec<u8>> = theirs.as_array().map(|a| a.iter().filter_map(|h| h.as_str().and_then(|s| hex::decode(s).ok())).collect()).unwrap_or_default();
        let missing = core.config.missing_for(&theirs);
        if !missing.is_empty() {
            let ack = conn.config_push(missing).await?;
            if ack.rejected > 0 {
                tracing::debug!(node = %e.name(), "peer rejected {} changes: {}", ack.rejected, ack.message);
            }
        }
        Ok(())
    }
    .await;
    if let Err(err) = r {
        tracing::debug!(node = %e.name(), "config sync failed: {}", err.message);
    }
}

/// Anchor only: re-emit a peer's own events locally so the scheduler sees them.
async fn relay_events(core: Arc<Core>, conn: NodeConn, node: String) {
    let mut stream = match conn
        .subscribe(vec![crate::handler::OWN_EVENTS.into(), "*".into()])
        .await
    {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(%node, "event relay subscribe failed: {}", err.message);
            return;
        }
    };
    while let Some(item) = stream.next().await {
        match item {
            Ok(ev) if ev.node != core.node_name => core.events.emit(ev),
            Ok(_) => {}
            Err(err) => {
                tracing::debug!(%node, "event relay ended: {}", err.message);
                return;
            }
        }
    }
}
