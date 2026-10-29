//! QUIC server: one bidirectional stream per call.

use crate::tls::{self, DeviceCert};
use crate::{error_response, NetError};
use async_trait::async_trait;
use orbit_core::{DeviceId, DeviceKey, OrbitError};
use orbit_proto::{request, response, Request, Response};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// The authenticated remote side of a call.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    /// From the peer's TLS certificate.
    pub device_id: DeviceId,
    /// Result of the authorization callback at the time of the request.
    pub enrolled: bool,
    pub remote: SocketAddr,
}

/// Lets a handler write 1..n response frames. The stream is finished on drop.
pub struct ResponseSink {
    send: quinn::SendStream,
    sent: usize,
}

impl ResponseSink {
    pub async fn send(&mut self, resp: Response) -> Result<(), NetError> {
        let bytes = orbit_proto::encode_frame(&resp);
        self.send
            .write_all(&bytes)
            .await
            .map_err(|e| NetError::Closed(e.to_string()))?;
        self.sent += 1;
        Ok(())
    }

    pub async fn send_kind(&mut self, kind: response::Kind) -> Result<(), NetError> {
        self.send(Response { kind: Some(kind) }).await
    }

    pub async fn error(&mut self, e: &OrbitError) -> Result<(), NetError> {
        self.send(error_response(e)).await
    }

    /// Resolves when the client stops reading (dropped its stream) or the connection
    /// closes. Use in `select!` for long-lived streams that may be idle.
    pub fn closed(&self) -> impl Future<Output = ()> + Send + 'static {
        let f = self.send.stopped();
        async move {
            let _ = f.await;
        }
    }

    /// Number of frames sent so far.
    pub fn sent(&self) -> usize {
        self.sent
    }

    pub fn finish(mut self) {
        let _ = self.send.finish();
    }
}

impl Drop for ResponseSink {
    fn drop(&mut self) {
        let _ = self.send.finish();
    }
}

#[async_trait]
pub trait Handler: Send + Sync + 'static {
    /// Handle one request. Write responses to `out`; returning finishes the stream.
    async fn handle(&self, peer: PeerInfo, req: Request, out: ResponseSink);
}

/// Decides whether a peer is an enrolled device.
pub type AuthorizeFn = Arc<dyn Fn(&DeviceId) -> bool + Send + Sync>;

/// Requests an unenrolled peer may make.
pub fn allowed_unenrolled(req: &Request) -> bool {
    match &req.kind {
        Some(request::Kind::Ping(_)) => true,
        Some(request::Kind::Rpc(r)) => r.method == "enroll.join",
        _ => false,
    }
}

pub struct Server {
    endpoint: quinn::Endpoint,
    cert: DeviceCert,
}

impl Server {
    /// Bind a QUIC endpoint presenting `key`'s certificate.
    pub fn bind(key: &DeviceKey, listen: SocketAddr) -> anyhow::Result<Server> {
        let cert = tls::device_cert(key)?;
        let cfg = tls::server_config(&cert)?;
        let mut endpoint = quinn::Endpoint::server(cfg, listen)?;
        // The same endpoint can dial out (used by tests / advanced setups).
        endpoint.set_default_client_config(tls::client_config(&cert, None)?);
        Ok(Server { endpoint, cert })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.endpoint.local_addr().expect("bound endpoint")
    }

    pub fn endpoint(&self) -> &quinn::Endpoint {
        &self.endpoint
    }

    pub fn cert(&self) -> &DeviceCert {
        &self.cert
    }

    /// Stop accepting and close all connections.
    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"shutdown");
    }

    /// Accept connections until the endpoint is closed.
    pub async fn serve(&self, handler: Arc<dyn Handler>, authorize: AuthorizeFn) {
        while let Some(incoming) = self.endpoint.accept().await {
            let handler = handler.clone();
            let authorize = authorize.clone();
            tokio::spawn(async move {
                let conn = match tokio::time::timeout(Duration::from_secs(10), incoming).await {
                    Ok(Ok(c)) => c,
                    Ok(Err(e)) => {
                        tracing::debug!("handshake failed: {e}");
                        return;
                    }
                    Err(_) => {
                        tracing::debug!("handshake timed out");
                        return;
                    }
                };
                serve_connection(conn, handler, authorize).await;
            });
        }
    }
}

async fn serve_connection(
    conn: quinn::Connection,
    handler: Arc<dyn Handler>,
    authorize: AuthorizeFn,
) {
    let Some(peer_id) = tls::peer_device_id(&conn) else {
        conn.close(1u32.into(), b"no device certificate");
        return;
    };
    let remote = conn.remote_address();
    tracing::debug!(peer = %peer_id.short(), %remote, "connection");
    loop {
        let (send, mut recv) = match conn.accept_bi().await {
            Ok(s) => s,
            Err(e) => {
                tracing::debug!(peer = %peer_id.short(), "connection closed: {e}");
                return;
            }
        };
        let handler = handler.clone();
        let authorize = authorize.clone();
        let peer_id = peer_id.clone();
        tokio::spawn(async move {
            let mut sink = ResponseSink { send, sent: 0 };
            let req: Request = match tokio::time::timeout(
                Duration::from_secs(30),
                orbit_proto::read_frame(&mut recv),
            )
            .await
            {
                Ok(Ok(Some(r))) => r,
                Ok(Ok(None)) => return,
                Ok(Err(e)) => {
                    let _ = sink
                        .error(&OrbitError::invalid(format!("bad request frame: {e}")))
                        .await;
                    return;
                }
                Err(_) => {
                    let _ = sink
                        .error(&OrbitError::invalid("timed out reading request"))
                        .await;
                    return;
                }
            };
            let enrolled = authorize(&peer_id);
            if !enrolled && !allowed_unenrolled(&req) {
                let _ = sink
                    .error(&OrbitError::new(
                        orbit_core::ErrorCode::Unauthenticated,
                        "device is not enrolled",
                    ))
                    .await;
                return;
            }
            let peer = PeerInfo {
                device_id: peer_id,
                enrolled,
                remote,
            };
            handler.handle(peer, req, sink).await;
        });
    }
}
