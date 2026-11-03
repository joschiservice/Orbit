//! UniFFI surface of `orbit-client` for the Apple app (see docs/ARCHITECTURE.md,
//! "Client API"). Swift sees:
//!
//! ```swift
//! public class OrbitClient {
//!     public init(dataDir: String) throws
//!     public func deviceId() -> String
//!     public func isEnrolled() -> Bool
//!     public func join(token: String, deviceName: String) async throws
//!     public func call(method: String, paramsJson: String) async throws -> String
//!     public func subscribe(patterns: [String], listener: EventListener) -> UInt64
//!     public func unsubscribe(id: UInt64)
//! }
//! public protocol EventListener { func onEvent(eventJson: String) }
//! public enum OrbitFfiError: Error { case Failed(code: String, message: String, dataJson: String) }
//! ```
//!
//! All work runs on one internal multi-thread tokio runtime; async methods spawn
//! onto it and the foreign executor awaits the join handle.

use orbit_client::Client;
use orbit_core::{ErrorCode, OrbitError};
use std::sync::{Arc, OnceLock};
use tokio::runtime::Runtime;

uniffi::setup_scaffolding!();

/// `OrbitError` across the FFI. `code` is the snake_case `ErrorCode`; `data_json`
/// carries `OrbitError::data` (e.g. `{"approval_id": "..."}` for `approval_required`)
/// or is empty.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum OrbitFfiError {
    #[error("{code}: {message}")]
    Failed {
        code: String,
        message: String,
        data_json: String,
    },
}

impl From<OrbitError> for OrbitFfiError {
    fn from(e: OrbitError) -> Self {
        OrbitFfiError::Failed {
            code: e.code.as_str().to_string(),
            message: e.message,
            data_json: if e.data.is_null() {
                String::new()
            } else {
                e.data.to_string()
            },
        }
    }
}

fn internal(m: impl Into<String>) -> OrbitFfiError {
    OrbitError::new(ErrorCode::Internal, m).into()
}

/// Receives `orbit_core::Event` JSON for a subscription.
#[uniffi::export(callback_interface)]
pub trait EventListener: Send + Sync {
    fn on_event(&self, event_json: String);
}

fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("orbit-core")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

#[derive(uniffi::Object)]
pub struct OrbitClient {
    client: Client,
}

#[uniffi::export]
impl OrbitClient {
    /// Loads/creates the device key and local config replica in `data_dir`.
    #[uniffi::constructor]
    pub fn new(data_dir: String) -> Result<Arc<Self>, OrbitFfiError> {
        let _guard = runtime().enter();
        let client =
            Client::open(&data_dir).map_err(|e| internal(format!("open {data_dir}: {e:#}")))?;
        Ok(Arc::new(OrbitClient { client }))
    }

    pub fn device_id(&self) -> String {
        self.client.device_id().0
    }

    pub fn is_enrolled(&self) -> bool {
        self.client.is_enrolled()
    }

    /// Enrolls this device as a `client` with a join token.
    pub async fn join(&self, token: String, device_name: String) -> Result<(), OrbitFfiError> {
        let c = self.client.clone();
        runtime()
            .spawn(async move { c.join(&token, &device_name).await })
            .await
            .map_err(|e| internal(format!("join task: {e}")))?
            .map_err(Into::into)
    }

    /// JSON Client API call (`nodes.list`, `service.action`, `config.edit`, ...).
    pub async fn call(&self, method: String, params_json: String) -> Result<String, OrbitFfiError> {
        let c = self.client.clone();
        runtime()
            .spawn(async move { c.call_json(&method, &params_json).await })
            .await
            .map_err(|e| internal(format!("call task: {e}")))?
            .map_err(Into::into)
    }

    /// Subscribe with event-name globs; returns the subscription id.
    pub fn subscribe(&self, patterns: Vec<String>, listener: Box<dyn EventListener>) -> u64 {
        let listener: Arc<dyn EventListener> = Arc::from(listener);
        self.client.subscribe(
            patterns,
            Arc::new(move |json: String| listener.on_event(json)),
        )
    }

    pub fn unsubscribe(&self, id: u64) {
        self.client.unsubscribe(id)
    }
}

impl Drop for OrbitClient {
    fn drop(&mut self) {
        self.client.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_unenrolled_and_offline_call() {
        let dir = tempfile::tempdir().unwrap();
        let c = OrbitClient::new(dir.path().display().to_string()).unwrap();
        assert!(!c.is_enrolled());
        assert_eq!(c.device_id().len(), 43);
        let err = runtime()
            .block_on(c.call("nodes.list".into(), "{}".into()))
            .unwrap_err();
        let OrbitFfiError::Failed { code, .. } = err;
        assert_eq!(code, "unauthenticated");
        // Same identity on reopen.
        let id = c.device_id();
        drop(c);
        assert_eq!(
            OrbitClient::new(dir.path().display().to_string())
                .unwrap()
                .device_id(),
            id
        );
    }

    #[test]
    fn error_carries_data() {
        let e: OrbitFfiError = OrbitError::approval_required("apr-1", "needs approval").into();
        let OrbitFfiError::Failed {
            code, data_json, ..
        } = e;
        assert_eq!(code, "approval_required");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&data_json).unwrap()["approval_id"],
            "apr-1"
        );
    }
}
