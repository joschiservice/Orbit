//! Orbit transport: QUIC (quinn) with mutual TLS using self-signed ed25519 device
//! certificates. See `docs/ARCHITECTURE.md` ("Wire protocol").
//!
//! * [`Server`] accepts connections, authenticates the peer [`orbit_core::DeviceId`]
//!   from its certificate, enforces enrollment (unenrolled peers may only `Ping` and
//!   `Rpc{enroll.join}`) and dispatches each bidirectional stream to a [`Handler`].
//! * [`OrbitClient`] dials nodes and returns a [`NodeConn`] with typed helpers;
//!   [`Peer`] wraps a node with lazy (re)connect across its addresses.

pub mod client;
pub mod convert;
pub mod server;
pub mod tls;

pub use client::{NodeConn, OrbitClient, Peer, ResponseStream};
pub use server::{allowed_unenrolled, AuthorizeFn, Handler, PeerInfo, ResponseSink, Server};
pub use tls::{device_cert, device_id_from_cert, DeviceCert};

use orbit_core::OrbitError;
use orbit_proto::{response, Response};

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("stream closed: {0}")]
    Closed(String),
}

/// Encode an `OrbitError` as a `Response::Error` frame.
pub fn error_response(e: &OrbitError) -> Response {
    Response {
        kind: Some(response::Kind::Error(convert::error_to_proto(e))),
    }
}
