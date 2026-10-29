//! Serves every `Request` kind of the wire protocol.

use crate::agent::Core;
use crate::router::trusted_forward;
use async_trait::async_trait;
use futures::StreamExt;
use orbit_core::{Caller, DeviceKind, ErrorCode, IntentCtx, OrbitError, Result};
use orbit_net::convert;
use orbit_net::{Handler, PeerInfo, ResponseSink};
use orbit_proto::{request, response, Request};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// Subscribe pattern marker: only events emitted by the serving node itself.
pub const OWN_EVENTS: &str = "@own";

pub struct AgentHandler {
    pub(crate) core: Arc<Core>,
}

impl Core {
    /// The peer is another enrolled node (not a client, not this node's own CLI).
    pub(crate) fn peer_is_node(&self, peer: &PeerInfo) -> bool {
        peer.device_id != self.key.id()
            && self
                .config
                .snapshot()
                .device(&peer.device_id)
                .map(|d| d.kind == DeviceKind::Node && !d.revoked)
                .unwrap_or(false)
    }
}

fn parse_json(s: &str) -> Result<Value> {
    if s.trim().is_empty() {
        Ok(Value::Object(Default::default()))
    } else {
        Ok(serde_json::from_str(s)?)
    }
}

#[async_trait]
impl Handler for AgentHandler {
    async fn handle(&self, peer: PeerInfo, req: Request, mut out: ResponseSink) {
        let Some(kind) = req.kind else {
            let _ = out.error(&OrbitError::invalid("empty request")).await;
            return;
        };
        if let Err(e) = self.dispatch(&peer, kind, &mut out).await {
            let _ = out.error(&e).await;
        }
    }
}

impl AgentHandler {
    async fn dispatch(
        &self,
        peer: &PeerInfo,
        kind: request::Kind,
        out: &mut ResponseSink,
    ) -> Result<()> {
        let core = &self.core;
        let send = |k: response::Kind| orbit_proto::Response { kind: Some(k) };
        match kind {
            request::Kind::Ping(_) => {
                let pong = orbit_proto::Pong {
                    node_name: core.node_name.clone(),
                    device_id: core.key.id().0,
                    version: orbit_core::VERSION.into(),
                    anchor: core.is_anchor(),
                    addrs: core.advertise.clone(),
                    os: std::env::consts::OS.into(),
                    arch: std::env::consts::ARCH.into(),
                };
                ok_send(out, send(response::Kind::Pong(pong))).await
            }
            request::Kind::ListServices(_) => {
                let services = core
                    .list_local_services()
                    .await
                    .iter()
                    .map(convert::state_to_proto)
                    .collect();
                ok_send(
                    out,
                    send(response::Kind::ServiceList(orbit_proto::ServiceList {
                        services,
                    })),
                )
                .await
            }
            request::Kind::ServiceAction(a) => {
                let spec = core.service_spec(&a.service)?;
                let result = if spec.node == core.node_name {
                    core.local_service_action(&spec, &a.action).await
                } else if !core.peer_is_node(peer) {
                    core.service_action(&a.service, &a.action).await
                } else {
                    return Err(OrbitError::not_found(format!(
                        "service {} is not on node {}",
                        a.service, core.node_name
                    )));
                };
                let r = match result {
                    Ok(message) => orbit_proto::ActionResult { ok: true, message },
                    Err(e) if e.code == ErrorCode::Internal => orbit_proto::ActionResult {
                        ok: false,
                        message: e.message,
                    },
                    Err(e) => return Err(e),
                };
                ok_send(out, send(response::Kind::ActionResult(r))).await
            }
            request::Kind::TailLogs(t) => {
                let spec = core.service_spec(&t.service)?;
                let lines = if t.lines == 0 { 100 } else { t.lines };
                if spec.node == core.node_name {
                    let mut stream = core.services.logs(&spec, lines, t.follow);
                    let closed = out.closed();
                    tokio::pin!(closed);
                    loop {
                        tokio::select! {
                            _ = &mut closed => return Ok(()),
                            item = stream.next() => match item {
                                Some(l) => if out.send_kind(response::Kind::LogLine(l)).await.is_err() { return Ok(()) },
                                None => return Ok(()),
                            }
                        }
                    }
                } else if !core.peer_is_node(peer) {
                    let conn = core.mesh.conn(&spec.node).await?;
                    let mut stream = conn.tail_logs(&t.service, lines, t.follow).await?;
                    let closed = out.closed();
                    tokio::pin!(closed);
                    loop {
                        tokio::select! {
                            _ = &mut closed => return Ok(()),
                            item = stream.next() => match item {
                                Some(Ok(l)) => if out.send_kind(response::Kind::LogLine(l)).await.is_err() { return Ok(()) },
                                Some(Err(e)) => return Err(e),
                                None => return Ok(()),
                            }
                        }
                    }
                } else {
                    Err(OrbitError::not_found(format!(
                        "service {} is not on node {}",
                        t.service, core.node_name
                    )))
                }
            }
            request::Kind::WatchMetrics(w) => {
                if w.once {
                    let m = core.node_metrics().await;
                    return ok_send(out, send(response::Kind::Metrics(m))).await;
                }
                let interval = Duration::from_millis(w.interval_ms.max(500) as u64);
                let mut tick = tokio::time::interval(interval);
                let closed = out.closed();
                tokio::pin!(closed);
                loop {
                    tokio::select! {
                        _ = &mut closed => return Ok(()),
                        _ = tick.tick() => {}
                    }
                    let mut m = core.node_metrics().await;
                    if orbit_core::now_ms() - m.ts_unix_ms > interval.as_millis() as i64 {
                        let services = std::mem::take(&mut m.services);
                        m = core.sample_now().await;
                        m.services = services;
                    }
                    if out.send_kind(response::Kind::Metrics(m)).await.is_err() {
                        return Ok(());
                    }
                }
            }
            request::Kind::ListIntents(_) => {
                let l = orbit_proto::IntentList {
                    defs_json: serde_json::to_string(&core.local_intents())?,
                    events_json: serde_json::to_string(&core.local_events())?,
                };
                ok_send(out, send(response::Kind::IntentList(l))).await
            }
            request::Kind::InvokeIntent(i) => {
                let from_node = core.peer_is_node(peer);
                let mut caller: Caller = if i.caller_json.trim().is_empty() {
                    Caller::User {
                        device: peer.device_id.clone(),
                    }
                } else {
                    serde_json::from_str(&i.caller_json)?
                };
                if !from_node {
                    // Clients can't claim another device or system privileges.
                    match &mut caller {
                        Caller::User { device }
                        | Caller::Mcp { device, .. }
                        | Caller::Assistant { device, .. } => *device = peer.device_id.clone(),
                        Caller::System => {
                            caller = Caller::User {
                                device: peer.device_id.clone(),
                            }
                        }
                        Caller::Task { .. } => {}
                    }
                }
                let approval_id = if i.approval_id.is_empty() {
                    None
                } else {
                    Some(i.approval_id)
                };
                let input = parse_json(&i.input_json)?;
                let ctx = IntentCtx {
                    caller,
                    approval_id,
                };
                let output = if trusted_forward(from_node, &ctx.caller, &ctx.approval_id) {
                    core.route(&ctx, &i.name, input).await?
                } else {
                    core.invoke_entry(ctx, &i.name, input).await?
                };
                ok_send(
                    out,
                    send(response::Kind::IntentResult(orbit_proto::IntentResult {
                        output_json: output.to_string(),
                    })),
                )
                .await
            }
            request::Kind::Subscribe(s) => {
                // The pattern `@own` (sent by the anchor's relay) restricts the stream to
                // events that originated on this node, so relayed events never loop.
                // (A node's CLI shares its device key, so the peer identity can't tell.)
                let own_only = s.patterns.iter().any(|p| p == OWN_EVENTS);
                let mut patterns: Vec<String> =
                    s.patterns.into_iter().filter(|p| p != OWN_EVENTS).collect();
                if patterns.is_empty() {
                    patterns.push("*".into());
                }
                let mut rx = core.events.subscribe();
                let closed = out.closed();
                tokio::pin!(closed);
                loop {
                    let ev = tokio::select! {
                        _ = &mut closed => return Ok(()),
                        r = rx.recv() => r,
                    };
                    match ev {
                        Ok(ev) => {
                            if own_only && ev.node != core.node_name {
                                continue;
                            }
                            if !patterns.iter().any(|p| orbit_core::glob_match(p, &ev.name)) {
                                continue;
                            }
                            let msg = orbit_proto::EventMsg {
                                event_json: serde_json::to_string(&ev)?,
                            };
                            if out.send_kind(response::Kind::Event(msg)).await.is_err() {
                                return Ok(());
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!("subscriber lagged by {n} events")
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                    }
                }
            }
            request::Kind::ConfigPull(p) => {
                let changes = core
                    .config
                    .missing_for(&p.known_hashes)
                    .into_iter()
                    .map(convert::change_to_proto)
                    .collect();
                ok_send(
                    out,
                    send(response::Kind::ConfigChanges(orbit_proto::ConfigChanges {
                        changes,
                    })),
                )
                .await
            }
            request::Kind::ConfigPush(p) => {
                let rep = core.config.merge(
                    p.changes
                        .into_iter()
                        .map(convert::change_from_proto)
                        .collect(),
                )?;
                let ack = orbit_proto::ConfigAck {
                    accepted: rep.accepted,
                    rejected: rep.rejected,
                    message: rep.reasons.join("; "),
                };
                ok_send(out, send(response::Kind::ConfigAck(ack))).await
            }
            request::Kind::Rpc(r) => {
                let params = parse_json(&r.params_json)?;
                let from_node = core.peer_is_node(peer);
                let result = core.rpc(peer, from_node, &r.method, params).await?;
                ok_send(
                    out,
                    send(response::Kind::RpcResult(orbit_proto::RpcResult {
                        result_json: result.to_string(),
                    })),
                )
                .await
            }
        }
    }
}

async fn ok_send(out: &mut ResponseSink, r: orbit_proto::Response) -> Result<()> {
    // A failed write means the client went away; nothing more to do.
    let _ = out.send(r).await;
    Ok(())
}
