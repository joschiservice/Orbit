//! Orbit wire protocol. See `proto/orbit.proto` for the documented schema; the
//! prost-derived types below are the source of truth and must stay in sync.

use bytes::{Buf, BufMut, BytesMut};
use prost::Message;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: &str = "orbit/1";
/// ALPN used on every QUIC connection.
pub const ALPN: &[u8] = b"orbit/1";
/// Hard cap on a single frame (config sync batches, document uploads via Rpc).
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

#[derive(Clone, PartialEq, Message)]
pub struct Request {
    #[prost(oneof = "request::Kind", tags = "1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11")]
    pub kind: Option<request::Kind>,
}

pub mod request {
    use super::*;
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Kind {
        #[prost(message, tag = "1")]
        Ping(Ping),
        #[prost(message, tag = "2")]
        ListServices(ListServices),
        #[prost(message, tag = "3")]
        ServiceAction(ServiceAction),
        #[prost(message, tag = "4")]
        TailLogs(TailLogs),
        #[prost(message, tag = "5")]
        WatchMetrics(WatchMetrics),
        #[prost(message, tag = "6")]
        ListIntents(ListIntents),
        #[prost(message, tag = "7")]
        InvokeIntent(InvokeIntent),
        #[prost(message, tag = "8")]
        Subscribe(Subscribe),
        #[prost(message, tag = "9")]
        ConfigPull(ConfigPull),
        #[prost(message, tag = "10")]
        ConfigPush(ConfigPush),
        #[prost(message, tag = "11")]
        Rpc(Rpc),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct Response {
    #[prost(
        oneof = "response::Kind",
        tags = "1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 15"
    )]
    pub kind: Option<response::Kind>,
}

pub mod response {
    use super::*;
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Kind {
        #[prost(message, tag = "1")]
        Pong(Pong),
        #[prost(message, tag = "2")]
        ServiceList(ServiceList),
        #[prost(message, tag = "3")]
        ActionResult(ActionResult),
        #[prost(message, tag = "4")]
        LogLine(LogLine),
        #[prost(message, tag = "5")]
        Metrics(MetricsSample),
        #[prost(message, tag = "6")]
        IntentList(IntentList),
        #[prost(message, tag = "7")]
        IntentResult(IntentResult),
        #[prost(message, tag = "8")]
        Event(EventMsg),
        #[prost(message, tag = "9")]
        ConfigChanges(ConfigChanges),
        #[prost(message, tag = "10")]
        ConfigAck(ConfigAck),
        #[prost(message, tag = "11")]
        RpcResult(RpcResult),
        #[prost(message, tag = "15")]
        Error(Error),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct Ping {}

#[derive(Clone, PartialEq, Message)]
pub struct Pong {
    #[prost(string, tag = "1")]
    pub node_name: String,
    #[prost(string, tag = "2")]
    pub device_id: String,
    #[prost(string, tag = "3")]
    pub version: String,
    #[prost(bool, tag = "4")]
    pub anchor: bool,
    #[prost(string, repeated, tag = "5")]
    pub addrs: Vec<String>,
    #[prost(string, tag = "6")]
    pub os: String,
    #[prost(string, tag = "7")]
    pub arch: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ListServices {}

#[derive(Clone, PartialEq, Message)]
pub struct ServiceStatus {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub node: String,
    #[prost(string, tag = "3")]
    pub runtime: String,
    /// running | stopped | starting | failed | unknown
    #[prost(string, tag = "4")]
    pub state: String,
    /// running | stopped
    #[prost(string, tag = "5")]
    pub desired: String,
    #[prost(string, tag = "6")]
    pub detail: String,
    #[prost(double, tag = "7")]
    pub cpu_pct: f64,
    #[prost(uint64, tag = "8")]
    pub mem_bytes: u64,
    #[prost(int64, tag = "9")]
    pub since_unix: i64,
    #[prost(string, tag = "10")]
    pub health: String,
    #[prost(string, tag = "11")]
    pub web_ui: String,
    #[prost(string, tag = "12")]
    pub adapter: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ServiceList {
    #[prost(message, repeated, tag = "1")]
    pub services: Vec<ServiceStatus>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ServiceAction {
    #[prost(string, tag = "1")]
    pub service: String,
    /// start | stop | restart | update
    #[prost(string, tag = "2")]
    pub action: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ActionResult {
    #[prost(bool, tag = "1")]
    pub ok: bool,
    #[prost(string, tag = "2")]
    pub message: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct TailLogs {
    #[prost(string, tag = "1")]
    pub service: String,
    #[prost(uint32, tag = "2")]
    pub lines: u32,
    #[prost(bool, tag = "3")]
    pub follow: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogLine {
    #[prost(string, tag = "1")]
    pub service: String,
    #[prost(int64, tag = "2")]
    pub ts_unix_ms: i64,
    /// stdout | stderr | system
    #[prost(string, tag = "3")]
    pub stream: String,
    #[prost(string, tag = "4")]
    pub line: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct WatchMetrics {
    #[prost(uint32, tag = "1")]
    pub interval_ms: u32,
    #[prost(bool, tag = "2")]
    pub once: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct ServiceMetrics {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(double, tag = "2")]
    pub cpu_pct: f64,
    #[prost(uint64, tag = "3")]
    pub mem_bytes: u64,
    #[prost(uint64, tag = "4")]
    pub net_rx_bps: u64,
    #[prost(uint64, tag = "5")]
    pub net_tx_bps: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct MetricsSample {
    #[prost(string, tag = "1")]
    pub node: String,
    #[prost(int64, tag = "2")]
    pub ts_unix_ms: i64,
    #[prost(double, tag = "3")]
    pub cpu_pct: f64,
    #[prost(uint64, tag = "4")]
    pub mem_used: u64,
    #[prost(uint64, tag = "5")]
    pub mem_total: u64,
    #[prost(double, tag = "6")]
    pub load1: f64,
    #[prost(uint64, tag = "7")]
    pub disk_used: u64,
    #[prost(uint64, tag = "8")]
    pub disk_total: u64,
    #[prost(uint64, tag = "9")]
    pub net_rx_bps: u64,
    #[prost(uint64, tag = "10")]
    pub net_tx_bps: u64,
    #[prost(uint64, tag = "11")]
    pub uptime_secs: u64,
    #[prost(message, repeated, tag = "12")]
    pub services: Vec<ServiceMetrics>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ListIntents {}

#[derive(Clone, PartialEq, Message)]
pub struct IntentList {
    /// JSON array of `orbit_core::IntentDef`
    #[prost(string, tag = "1")]
    pub defs_json: String,
    /// JSON array of `orbit_core::EventDef`
    #[prost(string, tag = "2")]
    pub events_json: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct InvokeIntent {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub input_json: String,
    /// JSON `orbit_core::Caller`; the server overrides the device with the TLS peer.
    #[prost(string, tag = "3")]
    pub caller_json: String,
    #[prost(string, tag = "4")]
    pub approval_id: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct IntentResult {
    #[prost(string, tag = "1")]
    pub output_json: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Subscribe {
    #[prost(string, repeated, tag = "1")]
    pub patterns: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct EventMsg {
    /// JSON `orbit_core::Event`
    #[prost(string, tag = "1")]
    pub event_json: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct SignedChange {
    #[prost(bytes = "vec", tag = "1")]
    pub hash: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub change: Vec<u8>,
    #[prost(string, tag = "3")]
    pub author: String,
    #[prost(bytes = "vec", tag = "4")]
    pub signature: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ConfigPull {
    #[prost(bytes = "vec", repeated, tag = "1")]
    pub known_hashes: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ConfigChanges {
    #[prost(message, repeated, tag = "1")]
    pub changes: Vec<SignedChange>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ConfigPush {
    #[prost(message, repeated, tag = "1")]
    pub changes: Vec<SignedChange>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ConfigAck {
    #[prost(uint32, tag = "1")]
    pub accepted: u32,
    #[prost(uint32, tag = "2")]
    pub rejected: u32,
    #[prost(string, tag = "3")]
    pub message: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Rpc {
    #[prost(string, tag = "1")]
    pub method: String,
    #[prost(string, tag = "2")]
    pub params_json: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct RpcResult {
    #[prost(string, tag = "1")]
    pub result_json: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Error {
    /// Matches `orbit_core::ErrorCode` (snake_case).
    #[prost(string, tag = "1")]
    pub code: String,
    #[prost(string, tag = "2")]
    pub message: String,
    #[prost(string, tag = "3")]
    pub data_json: String,
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("decode: {0}")]
    Decode(#[from] prost::DecodeError),
    #[error("frame too large: {0} bytes")]
    TooLarge(usize),
}

/// Encode a message as a length-prefixed frame.
pub fn encode_frame<M: Message>(msg: &M) -> Vec<u8> {
    let len = msg.encoded_len();
    let mut buf = BytesMut::with_capacity(4 + len);
    buf.put_u32(len as u32);
    msg.encode(&mut buf).expect("BytesMut grows");
    buf.to_vec()
}

pub async fn write_frame<W: AsyncWrite + Unpin, M: Message>(
    w: &mut W,
    msg: &M,
) -> Result<(), FrameError> {
    w.write_all(&encode_frame(msg)).await?;
    Ok(())
}

/// Read one frame. Returns `Ok(None)` on a clean end of stream before a new frame.
pub async fn read_frame<R: AsyncRead + Unpin, M: Message + Default>(
    r: &mut R,
) -> Result<Option<M>, FrameError> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = (&len[..]).get_u32() as usize;
    if len > MAX_FRAME {
        return Err(FrameError::TooLarge(len));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Ok(Some(M::decode(&buf[..])?))
}

impl Response {
    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Response {
            kind: Some(response::Kind::Error(Error {
                code: code.into(),
                message: message.into(),
                data_json: String::new(),
            })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_roundtrip() {
        let req = Request {
            kind: Some(request::Kind::Rpc(Rpc {
                method: "tasks.list".into(),
                params_json: "{}".into(),
            })),
        };
        let bytes = encode_frame(&req);
        let mut cursor = std::io::Cursor::new(bytes);
        let back: Request = read_frame(&mut cursor).await.unwrap().unwrap();
        assert_eq!(back, req);
        let none: Option<Request> = read_frame(&mut cursor).await.unwrap();
        assert!(none.is_none());
    }
}
