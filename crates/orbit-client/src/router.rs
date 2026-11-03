//! `Client::call`: the JSON Client API (docs/ARCHITECTURE.md, "Client API").
//!
//! | Method | Handling |
//! |---|---|
//! | `nodes.list` | peer set → `[NodeView]` (latest metrics from each node's stream) |
//! | `services.list`, `glances.list`, `intents.list`, `search` | fan-out to online nodes, merged |
//! | `service.action`, `logs.tail` | the service's node |
//! | `intent.invoke` | a node listing the intent (caller `User`) |
//! | `capture` | `paperless.upload` |
//! | `apps.list` | `apps.probe` fan-out to online nodes |
//! | `apps.*` | the node in `node`, else the node running the app (`llm`/`mail`) |
//! | `config.*` | local replica (offline-capable); `config.sync` pulls/pushes now |
//! | anything else | forwarded `Rpc`: anchor methods to the anchor, others to the anchor then any node |

use crate::peers::NodePeer;
use crate::Client;
use futures::future::join_all;
use futures::StreamExt;
use orbit_core::{
    Caller, ConfigEdit, EditOp, ErrorCode, IntentDef, OrbitError, Result, RunState, ServiceState,
};
use orbit_net::NodeConn;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

const FANOUT_TIMEOUT: Duration = Duration::from_secs(8);

/// Methods served only by the anchor (assistant, scheduler, approvals, audit).
pub const ANCHOR_PREFIXES: &[&str] = &["assistant.", "approvals.", "tasks.", "audit.", "push."];

fn is_anchor_method(m: &str) -> bool {
    ANCHOR_PREFIXES.iter().any(|p| m.starts_with(p)) || m == "models.status"
}

fn params<T: serde::de::DeserializeOwned>(v: Value) -> Result<T> {
    let v = if v.is_null() { json!({}) } else { v };
    serde_json::from_value(v).map_err(|e| OrbitError::invalid(format!("bad params: {e}")))
}

fn not_enrolled() -> OrbitError {
    OrbitError::new(
        ErrorCode::Unauthenticated,
        "this device is not enrolled; join with a token first",
    )
}

pub async fn call(c: &Client, method: &str, p: Value) -> Result<Value> {
    let replica = c.replica().ok_or_else(not_enrolled)?;
    match method {
        "nodes.list" => Ok(Value::Array(
            c.inner.peers.all().iter().map(|p| p.view()).collect(),
        )),
        "services.list" => Ok(serde_json::to_value(services(c).await)?),
        "glances.list" => fanout_rpc(c, "glances.list", json!({})).await,
        "intents.list" => Ok(serde_json::to_value(intents(c).await)?),
        "search" => search(c, p).await,
        "service.action" => {
            #[derive(Deserialize)]
            struct P {
                service: String,
                action: String,
            }
            let p: P = params(p)?;
            let conn = service_node(c, &p.service).await?;
            let r = conn.service_action(&p.service, &p.action).await?;
            c.inner.sync_now.notify_one(); // desired state was recorded in config
            Ok(json!({ "ok": r.ok, "message": r.message }))
        }
        "logs.tail" => {
            #[derive(Deserialize)]
            struct P {
                service: String,
                #[serde(default = "default_lines")]
                lines: u32,
            }
            let p: P = params(p)?;
            let conn = service_node(c, &p.service).await?;
            let mut s = conn.tail_logs(&p.service, p.lines, false).await?;
            let mut out = vec![];
            while let Some(l) = tokio::time::timeout(FANOUT_TIMEOUT, s.next())
                .await
                .ok()
                .flatten()
            {
                let l = l?;
                out.push(json!({ "service": l.service, "ts_ms": l.ts_unix_ms, "stream": l.stream, "line": l.line }));
            }
            Ok(Value::Array(out))
        }
        "intent.invoke" => {
            #[derive(Deserialize)]
            struct P {
                name: String,
                #[serde(default)]
                input: Value,
            }
            let p: P = params(p)?;
            invoke(
                c,
                &p.name,
                if p.input.is_null() {
                    json!({})
                } else {
                    p.input
                },
            )
            .await
        }
        "capture" => {
            let mut input = p;
            if input
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            {
                return Err(OrbitError::invalid("filename is required"));
            }
            if input
                .get("content_base64")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            {
                return Err(OrbitError::invalid("content_base64 is required"));
            }
            if let Some(o) = input.as_object_mut() {
                o.retain(|_, v| !v.is_null());
            }
            invoke(c, "paperless.upload", input).await
        }

        "apps.list" => apps_list(c).await,
        m if m.starts_with("apps.") => apps_on_node(c, m, p).await,

        // Config: local replica, synced in the background.
        "config.get" => Ok(serde_json::to_value(&*replica.snapshot())?),
        "config.edit" => {
            let edit: ConfigEdit = params(p)?;
            replica.edit(edit)?;
            c.inner.sync_now.notify_one();
            Ok(json!({}))
        }
        "config.conflicts" => Ok(serde_json::to_value(replica.conflicts())?),
        "config.resolve" => {
            #[derive(Deserialize)]
            struct P {
                path: Vec<String>,
                value: Value,
            }
            let p: P = params(p)?;
            let message = format!("resolve conflict at {}", p.path.join("."));
            replica.edit(ConfigEdit {
                ops: vec![EditOp::Set {
                    path: p.path,
                    value: p.value,
                }],
                message,
            })?;
            c.inner.sync_now.notify_one();
            Ok(json!({}))
        }
        "config.history" => {
            let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
            Ok(serde_json::to_value(replica.history(limit))?)
        }
        "config.sync" => {
            let (pulled, pushed) = c.sync().await?;
            Ok(json!({ "pulled": pulled, "pushed": pushed }))
        }

        // Everything else is an Rpc on some node.
        m if m.starts_with("enroll.") || !is_anchor_method(m) => forward_any(c, m, p).await,
        m => {
            let anchor = c
                .inner
                .peers
                .anchor()
                .ok_or_else(|| OrbitError::unavailable("no anchor node in this Orbit"))?;
            anchor.conn().await?.rpc(m, p).await
        }
    }
}

fn default_lines() -> u32 {
    200
}

/// Online nodes' connections, each call bounded by a timeout.
async fn fanout<T, F, Fut>(c: &Client, f: F) -> Vec<(Arc<NodePeer>, T)>
where
    F: Fn(NodeConn) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let conns = c.inner.peers.online_conns();
    let futs = conns.into_iter().map(|(p, conn)| {
        let fut = f(conn);
        async move {
            match tokio::time::timeout(FANOUT_TIMEOUT, fut).await {
                Ok(Ok(v)) => Some((p, v)),
                Ok(Err(e)) => {
                    tracing::debug!("fan-out to {}: {}", p.name(), e.message);
                    None
                }
                Err(_) => None,
            }
        }
    });
    join_all(futs).await.into_iter().flatten().collect()
}

async fn fanout_rpc(c: &Client, method: &str, params: Value) -> Result<Value> {
    let m = method.to_string();
    let results = fanout(c, |conn| {
        let (m, params) = (m.clone(), params.clone());
        async move { conn.rpc(&m, params).await }
    })
    .await;
    let mut out = vec![];
    for (_, v) in results {
        if let Value::Array(a) = v {
            out.extend(a);
        }
    }
    Ok(Value::Array(out))
}

/// Live states from online nodes; services pinned to unreachable nodes come from config.
async fn services(c: &Client) -> Vec<ServiceState> {
    let results = fanout(c, |conn| async move { conn.list_service_states().await }).await;
    let mut seen = HashSet::new();
    let mut out = vec![];
    for (_, list) in results {
        for s in list {
            if seen.insert(s.name.clone()) {
                out.push(s);
            }
        }
    }
    if let Some(r) = c.replica() {
        let cfg = r.snapshot();
        for (name, spec) in &cfg.services {
            if seen.insert(name.clone()) {
                out.push(ServiceState {
                    name: name.clone(),
                    node: spec.node.clone(),
                    runtime: spec.runtime.kind().into(),
                    state: RunState::Unknown,
                    desired: spec.desired,
                    detail: format!("{} is unreachable", spec.node),
                    web_ui: spec.web_ui.clone(),
                    adapter: spec.adapter.clone(),
                    ..Default::default()
                });
            }
        }
    }
    out.sort_by(|a, b| (&a.node, &a.name).cmp(&(&b.node, &b.name)));
    out
}

/// Non-internal intents of all online nodes; also refreshes the routing table.
async fn intents(c: &Client) -> Vec<IntentDef> {
    let results = fanout(c, |conn| async move { conn.list_intents().await }).await;
    let mut table: std::collections::HashMap<String, Vec<String>> = Default::default();
    let mut out = vec![];
    let mut seen = HashSet::new();
    for (peer, (defs, _events)) in results {
        let node = peer.name();
        for mut d in defs {
            if d.node.is_empty() {
                d.node = node.clone();
            }
            let nodes = table.entry(d.name.clone()).or_default();
            if !nodes.contains(&node) {
                nodes.push(node.clone());
            }
            if seen.insert((d.node.clone(), d.name.clone())) && !d.internal {
                out.push(d);
            }
        }
    }
    *c.inner.intent_nodes.lock().unwrap() = table;
    out.sort_by(|a, b| (&a.name, &a.node).cmp(&(&b.name, &b.node)));
    out
}

async fn search(c: &Client, p: Value) -> Result<Value> {
    let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
    let merged = fanout_rpc(c, "search", p).await?;
    let mut hits: Vec<Value> = merged.as_array().cloned().unwrap_or_default();
    let mut seen = HashSet::new();
    hits.retain(|h| {
        seen.insert(format!(
            "{}|{}|{}",
            h["kind"].as_str().unwrap_or(""),
            h["node"].as_str().unwrap_or(""),
            h["id"].as_str().unwrap_or("")
        ))
    });
    hits.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["score"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(limit);
    Ok(Value::Array(hits))
}

async fn service_node(c: &Client, service: &str) -> Result<NodeConn> {
    let replica = c.replica().ok_or_else(not_enrolled)?;
    let node = replica
        .snapshot()
        .services
        .get(service)
        .map(|s| s.node.clone())
        .ok_or_else(|| OrbitError::not_found(format!("unknown service {service}")))?;
    let peer = c
        .inner
        .peers
        .by_name(&node)
        .ok_or_else(|| OrbitError::not_found(format!("unknown node {node}")))?;
    peer.conn().await
}

async fn invoke(c: &Client, name: &str, input: Value) -> Result<Value> {
    let mut nodes = c.inner.intent_nodes.lock().unwrap().get(name).cloned();
    if nodes.as_ref().map(|n| n.is_empty()).unwrap_or(true) {
        intents(c).await;
        nodes = c.inner.intent_nodes.lock().unwrap().get(name).cloned();
    }
    let nodes = nodes.unwrap_or_default();
    let caller = Caller::User {
        device: c.device_id(),
    };
    if nodes.is_empty() {
        // Unknown locally: let any node route it (agents forward to peers that serve it).
        let peer = c
            .inner
            .peers
            .online()
            .into_iter()
            .next()
            .ok_or_else(|| OrbitError::unavailable("no node is online"))?;
        return peer
            .conn()
            .await?
            .invoke_intent(name, &input, &caller, None)
            .await;
    }
    // Prefer online nodes in table order.
    let mut last = OrbitError::unavailable(format!("no online node serves {name}"));
    for n in &nodes {
        let Some(peer) = c.inner.peers.by_name(n) else {
            continue;
        };
        if !peer.is_online() {
            continue;
        }
        match peer.conn().await {
            Ok(conn) => match conn.invoke_intent(name, &input, &caller, None).await {
                Err(e) if e.code == ErrorCode::Unavailable => last = e,
                r => return r,
            },
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// `apps.probe` of every online node.
async fn apps_list(c: &Client) -> Result<Value> {
    let results = fanout(
        c,
        |conn| async move { conn.rpc("apps.probe", json!({})).await },
    )
    .await;
    let mut out: Vec<Value> = results.into_iter().map(|(_, v)| v).collect();
    out.sort_by(|a, b| {
        let key = |v: &Value| {
            (
                !v["anchor"].as_bool().unwrap_or(false),
                v["node"].as_str().unwrap_or("").to_string(),
            )
        };
        key(a).cmp(&key(b))
    });
    Ok(Value::Array(out))
}

/// `apps.*` on `node` (default: the node running the app named by `app`, else `llm`).
async fn apps_on_node(c: &Client, method: &str, p: Value) -> Result<Value> {
    let replica = c.replica().ok_or_else(not_enrolled)?;
    let node = match p
        .get("node")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
    {
        Some(n) => n.to_string(),
        None => {
            let app = p.get("app").and_then(Value::as_str).unwrap_or("llm");
            replica
                .snapshot()
                .services
                .get(app)
                .map(|s| s.node.clone())
                .ok_or_else(|| {
                    OrbitError::invalid(format!("{method} needs a node ({app} is not installed)"))
                })?
        }
    };
    let peer = c
        .inner
        .peers
        .by_name(&node)
        .ok_or_else(|| OrbitError::not_found(format!("unknown node {node}")))?;
    let r = peer.conn().await?.rpc(method, p).await?;
    if method == "apps.install" || method == "apps.remove" {
        c.inner.sync_now.notify_one(); // the node edited the config
    }
    Ok(r)
}

/// Rpc on the anchor, else the first node that answers.
async fn forward_any(c: &Client, method: &str, params: Value) -> Result<Value> {
    let peers = c.inner.peers.all(); // anchor first
    if peers.is_empty() {
        return Err(OrbitError::unavailable("no nodes known"));
    }
    let mut last = OrbitError::unavailable("no node is reachable");
    let online_first: Vec<_> = peers
        .iter()
        .filter(|p| p.is_online())
        .chain(peers.iter().filter(|p| !p.is_online()))
        .collect();
    for p in online_first {
        match p.conn().await {
            Ok(conn) => match conn.rpc(method, params.clone()).await {
                Err(e)
                    if e.code == ErrorCode::Unavailable
                        || (e.code == ErrorCode::PermissionDenied
                            && method.starts_with("enroll.")) =>
                {
                    last = e
                }
                r => return r,
            },
            Err(e) => last = e,
        }
    }
    Err(last)
}
