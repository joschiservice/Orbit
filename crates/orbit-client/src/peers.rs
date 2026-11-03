//! The peer set: one supervisor per node in the config (connect, ping, metrics and
//! event streams, reconnect with backoff).

use crate::{Client, Inner, METRICS_INTERVAL_MS};
use futures::StreamExt;
use orbit_core::{DeviceId, Event, OrbitConfig, OrbitError, Result};
use orbit_net::{NodeConn, OrbitClient, Peer};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

const PING_EVERY: Duration = Duration::from_secs(5);
const PING_TIMEOUT: Duration = Duration::from_secs(4);
const CALL_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_BACKOFF: Duration = Duration::from_secs(15);
const STREAM_RETRY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default)]
pub(crate) struct NodeMeta {
    pub name: String,
    pub anchor: bool,
    pub os: String,
    pub addrs: Vec<String>,
}

pub(crate) struct NodePeer {
    pub id: String,
    pub meta: Mutex<NodeMeta>,
    pub peer: Peer,
    pub online: AtomicBool,
    pub latency_ms: Mutex<Option<f64>>,
    pub version: Mutex<String>,
    pub metrics: Mutex<Option<Value>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl NodePeer {
    pub fn name(&self) -> String {
        self.meta.lock().unwrap().name.clone()
    }
    pub fn is_anchor(&self) -> bool {
        self.meta.lock().unwrap().anchor
    }
    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::Relaxed) && self.peer.is_connected()
    }

    /// Connection for a targeted call: the live one, or a quick connect attempt.
    pub async fn conn(&self) -> Result<NodeConn> {
        if let Some(c) = self.peer.current() {
            return Ok(c);
        }
        match tokio::time::timeout(CALL_CONNECT_TIMEOUT, self.peer.conn()).await {
            Ok(Ok(c)) => Ok(c),
            Ok(Err(e)) => Err(OrbitError::unavailable(format!(
                "{} is offline: {}",
                self.name(),
                e.message
            ))),
            Err(_) => Err(OrbitError::unavailable(format!(
                "{} is offline",
                self.name()
            ))),
        }
    }

    /// `NodeView` JSON (see ARCHITECTURE.md "Client API").
    pub fn view(&self) -> Value {
        let m = self.meta.lock().unwrap().clone();
        let online = self.is_online();
        json!({
            "device_id": self.id,
            "name": m.name,
            "anchor": m.anchor,
            "online": online,
            "addrs": m.addrs,
            "os": m.os,
            "latency_ms": if online { *self.latency_ms.lock().unwrap() } else { None },
            "version": *self.version.lock().unwrap(),
            "metrics": if online { self.metrics.lock().unwrap().clone() } else { None },
        })
    }
}

pub(crate) struct PeerSet {
    net: OrbitClient,
    peers: Mutex<HashMap<String, Arc<NodePeer>>>,
}

impl PeerSet {
    pub fn new(net: OrbitClient) -> Self {
        PeerSet {
            net,
            peers: Mutex::new(HashMap::new()),
        }
    }

    /// Bring the peer set in line with the config's (non-revoked) nodes.
    pub fn reconcile(&self, client: &Client, cfg: &OrbitConfig) {
        let mut peers = self.peers.lock().unwrap();
        let mut keep = vec![];
        for (id, dev) in cfg.nodes() {
            keep.push(id.clone());
            let meta = NodeMeta {
                name: dev.name.clone(),
                anchor: dev.anchor,
                os: dev.os.clone(),
                addrs: dev.addrs.clone(),
            };
            if let Some(p) = peers.get(id) {
                if p.peer.addrs() != dev.addrs {
                    p.peer.set_addrs(dev.addrs.clone());
                }
                *p.meta.lock().unwrap() = meta;
                continue;
            }
            let np = Arc::new(NodePeer {
                id: id.clone(),
                meta: Mutex::new(meta),
                peer: Peer::new(
                    self.net.clone(),
                    dev.addrs.clone(),
                    Some(DeviceId(id.clone())),
                ),
                online: AtomicBool::new(false),
                latency_ms: Mutex::new(None),
                version: Mutex::new(String::new()),
                metrics: Mutex::new(None),
                task: Mutex::new(None),
            });
            let handle = client
                .inner
                .rt
                .spawn(supervise(Arc::downgrade(&client.inner), np.clone()));
            *np.task.lock().unwrap() = Some(handle);
            peers.insert(id.clone(), np);
        }
        peers.retain(|id, p| {
            let k = keep.contains(id);
            if !k {
                p.stop();
            }
            k
        });
    }

    pub fn all(&self) -> Vec<Arc<NodePeer>> {
        let mut v: Vec<_> = self.peers.lock().unwrap().values().cloned().collect();
        v.sort_by_key(|a| (!a.is_anchor(), a.name()));
        v
    }

    pub fn by_name(&self, name: &str) -> Option<Arc<NodePeer>> {
        self.all().into_iter().find(|p| p.name() == name)
    }

    pub fn anchor(&self) -> Option<Arc<NodePeer>> {
        self.all().into_iter().find(|p| p.is_anchor())
    }

    pub fn online(&self) -> Vec<Arc<NodePeer>> {
        self.all().into_iter().filter(|p| p.is_online()).collect()
    }

    pub fn online_conns(&self) -> Vec<(Arc<NodePeer>, NodeConn)> {
        self.online()
            .into_iter()
            .filter_map(|p| p.peer.current().map(|c| (p, c)))
            .collect()
    }

    pub fn shutdown(&self) {
        for (_, p) in self.peers.lock().unwrap().drain() {
            p.stop();
        }
    }
}

impl NodePeer {
    fn stop(&self) {
        if let Some(t) = self.task.lock().unwrap().take() {
            t.abort();
        }
        self.peer.disconnect();
        self.online.store(false, Ordering::Relaxed);
    }
}

fn emit(weak: &Weak<Inner>, ev: Event) {
    if let Some(inner) = weak.upgrade() {
        Client { inner }.dispatch(&ev);
    }
}

/// MetricsSample → `MetricsView` JSON.
pub(crate) fn metrics_json(m: &orbit_proto::MetricsSample, node: &str) -> Value {
    json!({
        "node": if m.node.is_empty() { node } else { m.node.as_str() },
        "ts_ms": m.ts_unix_ms,
        "cpu_pct": m.cpu_pct,
        "mem_used": m.mem_used,
        "mem_total": m.mem_total,
        "load1": m.load1,
        "disk_used": m.disk_used,
        "disk_total": m.disk_total,
        "net_rx_bps": m.net_rx_bps,
        "net_tx_bps": m.net_tx_bps,
        "uptime_secs": m.uptime_secs,
        "services": m.services.iter().map(|s| json!({
            "name": s.name, "cpu_pct": s.cpu_pct, "mem_bytes": s.mem_bytes,
            "net_rx_bps": s.net_rx_bps, "net_tx_bps": s.net_tx_bps,
        })).collect::<Vec<_>>(),
    })
}

async fn supervise(weak: Weak<Inner>, np: Arc<NodePeer>) {
    let mut backoff = Duration::from_secs(1);
    loop {
        if weak.strong_count() == 0 {
            return;
        }
        let conn = match np.peer.conn().await {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!("connect {}: {}", np.name(), e.message);
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        let t0 = Instant::now();
        let pong = match tokio::time::timeout(PING_TIMEOUT, conn.ping()).await {
            Ok(Ok(p)) => p,
            _ => {
                np.peer.disconnect();
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        backoff = Duration::from_secs(1);
        *np.latency_ms.lock().unwrap() = Some(t0.elapsed().as_secs_f64() * 1000.0);
        *np.version.lock().unwrap() = pong.version.clone();
        np.online.store(true, Ordering::Relaxed);
        let name = np.name();
        emit(
            &weak,
            Event::new(
                "orbit.node.online",
                name.clone(),
                json!({ "device_id": np.id, "name": name }),
            ),
        );

        // A freshly enrolled client may not be known to this node yet: push our replica
        // (it carries the owner-signed enrollment) right away.
        if let Some(inner) = weak.upgrade() {
            inner.sync_now.notify_one();
        }

        // Metrics stream: latest sample + synthetic `metrics.sample` events. Streams are
        // retried while the connection lives (e.g. until our enrollment has propagated).
        let (w, p, c) = (weak.clone(), np.clone(), conn.clone());
        let metrics = tokio::spawn(async move {
            while !c.is_closed() {
                match c.watch_metrics(METRICS_INTERVAL_MS, false).await {
                    Ok(mut s) => loop {
                        match s.next().await {
                            Some(Ok(m)) => {
                                let name = p.name();
                                let v = metrics_json(&m, &name);
                                *p.metrics.lock().unwrap() = Some(v.clone());
                                emit(&w, Event::new("metrics.sample", name, v));
                            }
                            Some(Err(e)) => {
                                tracing::debug!("metrics stream from {}: {}", p.name(), e.message);
                                break;
                            }
                            None => break,
                        }
                    },
                    Err(e) => tracing::debug!("watch metrics on {}: {}", p.name(), e.message),
                }
                tokio::time::sleep(STREAM_RETRY).await;
            }
        });
        // Node events (the anchor also relays other nodes' events; dedupe by id).
        let (w, p, c) = (weak.clone(), np.clone(), conn.clone());
        let events = tokio::spawn(async move {
            while !c.is_closed() {
                match c.subscribe(vec!["*".into()]).await {
                    Ok(mut s) => loop {
                        match s.next().await {
                            Some(Ok(ev)) => emit(&w, ev),
                            Some(Err(e)) => {
                                tracing::debug!("event stream from {}: {}", p.name(), e.message);
                                break;
                            }
                            None => break,
                        }
                    },
                    Err(e) => tracing::debug!("subscribe on {}: {}", p.name(), e.message),
                }
                tokio::time::sleep(STREAM_RETRY).await;
            }
        });

        loop {
            tokio::select! {
                _ = conn.closed() => break,
                _ = tokio::time::sleep(PING_EVERY) => {
                    let t = Instant::now();
                    match tokio::time::timeout(PING_TIMEOUT, conn.ping()).await {
                        Ok(Ok(_)) => {
                            let rtt = t.elapsed().as_secs_f64() * 1000.0;
                            *np.latency_ms.lock().unwrap() = Some(rtt);
                        }
                        _ => break,
                    }
                }
            }
            if weak.strong_count() == 0 {
                break;
            }
        }
        metrics.abort();
        events.abort();
        np.online.store(false, Ordering::Relaxed);
        *np.metrics.lock().unwrap() = None;
        np.peer.disconnect();
        let name = np.name();
        emit(
            &weak,
            Event::new(
                "orbit.node.offline",
                name.clone(),
                json!({ "device_id": np.id, "name": name }),
            ),
        );
        if weak.strong_count() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
