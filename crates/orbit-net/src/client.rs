//! QUIC client: connect to a node and make typed calls.

use crate::convert;
use crate::tls::{self, DeviceCert};
use futures::stream::{BoxStream, StreamExt};
use orbit_core::{
    Caller, DeviceId, DeviceKey, ErrorCode, Event, EventDef, IntentDef, OrbitError, Result,
    SignedChange,
};
use orbit_proto::{request, response, LogLine, MetricsSample, Request, ServiceStatus};
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

struct ClientInner {
    cert: DeviceCert,
    device_id: DeviceId,
    v4: Mutex<Option<quinn::Endpoint>>,
    v6: Mutex<Option<quinn::Endpoint>>,
}

/// Dials Orbit nodes with this device's identity. Cheap to clone.
#[derive(Clone)]
pub struct OrbitClient {
    inner: Arc<ClientInner>,
}

impl OrbitClient {
    pub fn new(key: &DeviceKey) -> anyhow::Result<Self> {
        Ok(OrbitClient {
            inner: Arc::new(ClientInner {
                cert: tls::device_cert(key)?,
                device_id: key.id(),
                v4: Mutex::new(None),
                v6: Mutex::new(None),
            }),
        })
    }

    pub fn device_id(&self) -> &DeviceId {
        &self.inner.device_id
    }

    fn endpoint(&self, addr: &SocketAddr) -> Result<quinn::Endpoint> {
        let slot = if addr.is_ipv4() {
            &self.inner.v4
        } else {
            &self.inner.v6
        };
        let mut g = slot.lock().unwrap();
        if let Some(e) = g.as_ref() {
            return Ok(e.clone());
        }
        let bind: SocketAddr = if addr.is_ipv4() {
            "0.0.0.0:0".parse().unwrap()
        } else {
            "[::]:0".parse().unwrap()
        };
        let e = quinn::Endpoint::client(bind)
            .map_err(|e| OrbitError::internal(format!("bind client endpoint: {e}")))?;
        *g = Some(e.clone());
        Ok(e)
    }

    /// Connect to `addr` ("host:port"). If `expected` is set the server certificate
    /// must belong to that device.
    pub async fn connect(&self, addr: &str, expected: Option<&DeviceId>) -> Result<NodeConn> {
        let sockaddr = resolve(addr).await?;
        let endpoint = self.endpoint(&sockaddr)?;
        let cfg =
            tls::client_config(&self.inner.cert, expected.cloned()).map_err(OrbitError::from)?;
        let connecting = endpoint
            .connect_with(cfg, sockaddr, tls::SERVER_NAME)
            .map_err(|e| OrbitError::unavailable(format!("connect {addr}: {e}")))?;
        let conn = match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => return Err(OrbitError::unavailable(format!("connect {addr}: {e}"))),
            Err(_) => {
                return Err(OrbitError::unavailable(format!(
                    "connect {addr}: timed out"
                )))
            }
        };
        let peer = tls::peer_device_id(&conn).ok_or_else(|| {
            OrbitError::new(
                ErrorCode::Unauthenticated,
                "server sent no device certificate",
            )
        })?;
        Ok(NodeConn {
            conn,
            peer,
            addr: addr.to_string(),
        })
    }
}

async fn resolve(addr: &str) -> Result<SocketAddr> {
    if let Ok(a) = addr.parse::<SocketAddr>() {
        return Ok(a);
    }
    let mut it = tokio::net::lookup_host(addr)
        .await
        .map_err(|e| OrbitError::unavailable(format!("resolve {addr}: {e}")))?;
    it.next()
        .ok_or_else(|| OrbitError::unavailable(format!("resolve {addr}: no address")))
}

/// Server-side responses of one call.
pub struct ResponseStream {
    recv: quinn::RecvStream,
}

impl ResponseStream {
    /// Next response frame; `Response::Error` is mapped into `Err`. `Ok(None)` at end.
    pub async fn next(&mut self) -> Result<Option<response::Kind>> {
        let frame: Option<orbit_proto::Response> = orbit_proto::read_frame(&mut self.recv)
            .await
            .map_err(|e| OrbitError::unavailable(format!("read response: {e}")))?;
        match frame.and_then(|r| r.kind) {
            None => Ok(None),
            Some(response::Kind::Error(e)) => Err(convert::error_from_proto(e)),
            Some(k) => Ok(Some(k)),
        }
    }

    /// The first frame, which must exist.
    pub async fn one(mut self) -> Result<response::Kind> {
        self.next()
            .await?
            .ok_or_else(|| OrbitError::unavailable("empty response"))
    }

    /// Turn into a stream of frames mapped by `f` (frames `f` rejects end the stream with an error).
    pub fn into_stream<T, F>(self, f: F) -> BoxStream<'static, Result<T>>
    where
        T: Send + 'static,
        F: Fn(response::Kind) -> Result<T> + Send + 'static,
    {
        futures::stream::unfold((self, f, false), |(mut s, f, done)| async move {
            if done {
                return None;
            }
            match s.next().await {
                Ok(Some(k)) => {
                    let item = f(k);
                    let stop = item.is_err();
                    Some((item, (s, f, stop)))
                }
                Ok(None) => None,
                Err(e) => Some((Err(e), (s, f, true))),
            }
        })
        .boxed()
    }
}

fn unexpected(k: &response::Kind) -> OrbitError {
    OrbitError::internal(format!("unexpected response: {k:?}"))
}

/// An established connection to one node. Cheap to clone.
#[derive(Clone)]
pub struct NodeConn {
    conn: quinn::Connection,
    peer: DeviceId,
    addr: String,
}

impl NodeConn {
    /// DeviceId of the node (from its TLS certificate).
    pub fn peer(&self) -> &DeviceId {
        &self.peer
    }
    pub fn addr(&self) -> &str {
        &self.addr
    }
    pub fn is_closed(&self) -> bool {
        self.conn.close_reason().is_some()
    }
    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }
    pub fn close(&self) {
        self.conn.close(0u32.into(), b"bye");
    }
    /// Resolves when the connection is closed.
    pub async fn closed(&self) {
        self.conn.closed().await;
    }

    /// Send one request; returns its response stream.
    pub async fn call(&self, kind: request::Kind) -> Result<ResponseStream> {
        let (mut send, recv) = self
            .conn
            .open_bi()
            .await
            .map_err(|e| OrbitError::unavailable(format!("open stream: {e}")))?;
        let req = Request { kind: Some(kind) };
        orbit_proto::write_frame(&mut send, &req)
            .await
            .map_err(|e| OrbitError::unavailable(format!("write request: {e}")))?;
        let _ = send.finish();
        Ok(ResponseStream { recv })
    }

    async fn call_one(&self, kind: request::Kind) -> Result<response::Kind> {
        self.call(kind).await?.one().await
    }

    pub async fn ping(&self) -> Result<orbit_proto::Pong> {
        match self
            .call_one(request::Kind::Ping(orbit_proto::Ping {}))
            .await?
        {
            response::Kind::Pong(p) => Ok(p),
            k => Err(unexpected(&k)),
        }
    }

    pub async fn list_services(&self) -> Result<Vec<ServiceStatus>> {
        match self
            .call_one(request::Kind::ListServices(orbit_proto::ListServices {}))
            .await?
        {
            response::Kind::ServiceList(l) => Ok(l.services),
            k => Err(unexpected(&k)),
        }
    }

    /// Like [`list_services`](Self::list_services) but as `orbit_core::ServiceState`.
    pub async fn list_service_states(&self) -> Result<Vec<orbit_core::ServiceState>> {
        Ok(self
            .list_services()
            .await?
            .into_iter()
            .map(convert::state_from_proto)
            .collect())
    }

    pub async fn service_action(
        &self,
        service: &str,
        action: &str,
    ) -> Result<orbit_proto::ActionResult> {
        let req = orbit_proto::ServiceAction {
            service: service.into(),
            action: action.into(),
        };
        match self.call_one(request::Kind::ServiceAction(req)).await? {
            response::Kind::ActionResult(r) => Ok(r),
            k => Err(unexpected(&k)),
        }
    }

    pub async fn tail_logs(
        &self,
        service: &str,
        lines: u32,
        follow: bool,
    ) -> Result<BoxStream<'static, Result<LogLine>>> {
        let req = orbit_proto::TailLogs {
            service: service.into(),
            lines,
            follow,
        };
        let s = self.call(request::Kind::TailLogs(req)).await?;
        Ok(s.into_stream(|k| match k {
            response::Kind::LogLine(l) => Ok(l),
            k => Err(unexpected(&k)),
        }))
    }

    pub async fn watch_metrics(
        &self,
        interval_ms: u32,
        once: bool,
    ) -> Result<BoxStream<'static, Result<MetricsSample>>> {
        let s = self
            .call(request::Kind::WatchMetrics(orbit_proto::WatchMetrics {
                interval_ms,
                once,
            }))
            .await?;
        Ok(s.into_stream(|k| match k {
            response::Kind::Metrics(m) => Ok(m),
            k => Err(unexpected(&k)),
        }))
    }

    /// One metrics sample.
    pub async fn metrics(&self) -> Result<MetricsSample> {
        let mut s = self.watch_metrics(0, true).await?;
        s.next()
            .await
            .unwrap_or_else(|| Err(OrbitError::unavailable("no metrics")))
    }

    pub async fn list_intents(&self) -> Result<(Vec<IntentDef>, Vec<EventDef>)> {
        match self
            .call_one(request::Kind::ListIntents(orbit_proto::ListIntents {}))
            .await?
        {
            response::Kind::IntentList(l) => {
                let defs = if l.defs_json.is_empty() {
                    vec![]
                } else {
                    serde_json::from_str(&l.defs_json)?
                };
                let events = if l.events_json.is_empty() {
                    vec![]
                } else {
                    serde_json::from_str(&l.events_json)?
                };
                Ok((defs, events))
            }
            k => Err(unexpected(&k)),
        }
    }

    pub async fn invoke_intent(
        &self,
        name: &str,
        input: &Value,
        caller: &Caller,
        approval_id: Option<&str>,
    ) -> Result<Value> {
        let req = orbit_proto::InvokeIntent {
            name: name.into(),
            input_json: input.to_string(),
            caller_json: serde_json::to_string(caller)?,
            approval_id: approval_id.unwrap_or_default().into(),
        };
        match self.call_one(request::Kind::InvokeIntent(req)).await? {
            response::Kind::IntentResult(r) => parse_json(&r.output_json),
            k => Err(unexpected(&k)),
        }
    }

    pub async fn subscribe(
        &self,
        patterns: Vec<String>,
    ) -> Result<BoxStream<'static, Result<Event>>> {
        let s = self
            .call(request::Kind::Subscribe(orbit_proto::Subscribe {
                patterns,
            }))
            .await?;
        Ok(s.into_stream(|k| match k {
            response::Kind::Event(e) => Ok(serde_json::from_str(&e.event_json)?),
            k => Err(unexpected(&k)),
        }))
    }

    pub async fn config_pull(&self, known_hashes: Vec<Vec<u8>>) -> Result<Vec<SignedChange>> {
        match self
            .call_one(request::Kind::ConfigPull(orbit_proto::ConfigPull {
                known_hashes,
            }))
            .await?
        {
            response::Kind::ConfigChanges(c) => Ok(c
                .changes
                .into_iter()
                .map(convert::change_from_proto)
                .collect()),
            k => Err(unexpected(&k)),
        }
    }

    pub async fn config_push(&self, changes: Vec<SignedChange>) -> Result<orbit_proto::ConfigAck> {
        let changes = changes.into_iter().map(convert::change_to_proto).collect();
        match self
            .call_one(request::Kind::ConfigPush(orbit_proto::ConfigPush {
                changes,
            }))
            .await?
        {
            response::Kind::ConfigAck(a) => Ok(a),
            k => Err(unexpected(&k)),
        }
    }

    pub async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let req = orbit_proto::Rpc {
            method: method.into(),
            params_json: params.to_string(),
        };
        match self.call_one(request::Kind::Rpc(req)).await? {
            response::Kind::RpcResult(r) => parse_json(&r.result_json),
            k => Err(unexpected(&k)),
        }
    }
}

fn parse_json(s: &str) -> Result<Value> {
    if s.is_empty() {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_str(s)?)
}

/// A remote node reached through any of its addresses; (re)connects lazily on use.
pub struct Peer {
    client: OrbitClient,
    expected: Option<DeviceId>,
    addrs: Mutex<Vec<String>>,
    conn: Mutex<Option<NodeConn>>,
    connecting: tokio::sync::Mutex<()>,
}

impl Peer {
    pub fn new(client: OrbitClient, addrs: Vec<String>, expected: Option<DeviceId>) -> Self {
        Peer {
            client,
            expected,
            addrs: Mutex::new(addrs),
            conn: Mutex::new(None),
            connecting: tokio::sync::Mutex::new(()),
        }
    }

    pub fn expected(&self) -> Option<&DeviceId> {
        self.expected.as_ref()
    }

    pub fn addrs(&self) -> Vec<String> {
        self.addrs.lock().unwrap().clone()
    }

    pub fn set_addrs(&self, addrs: Vec<String>) {
        *self.addrs.lock().unwrap() = addrs;
    }

    /// The live connection, if any (does not connect).
    pub fn current(&self) -> Option<NodeConn> {
        self.conn.lock().unwrap().clone().filter(|c| !c.is_closed())
    }

    pub fn is_connected(&self) -> bool {
        self.current().is_some()
    }

    pub fn disconnect(&self) {
        if let Some(c) = self.conn.lock().unwrap().take() {
            c.close();
        }
    }

    /// The live connection, connecting (trying each address in order) if needed.
    pub async fn conn(&self) -> Result<NodeConn> {
        if let Some(c) = self.current() {
            return Ok(c);
        }
        let _g = self.connecting.lock().await;
        if let Some(c) = self.current() {
            return Ok(c);
        }
        let addrs = self.addrs();
        if addrs.is_empty() {
            return Err(OrbitError::unavailable("no known address"));
        }
        let mut last = OrbitError::unavailable("unreachable");
        for a in addrs {
            match self.client.connect(&a, self.expected.as_ref()).await {
                Ok(c) => {
                    *self.conn.lock().unwrap() = Some(c.clone());
                    return Ok(c);
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }
}
