//! Shared Orbit types and the trait contracts between crates.
//!
//! * [`model`]: desired state (the materialized config log), services, nodes, models.
//! * [`intent`]: intents, events, callers, permissions, glances, search hits.
//! * [`task`]: standing task specification and assistant data types.
//! * [`traits`]: the seams between crates (Adapter, IntentInvoker, ConfigStore, ...).
//! * [`identity`]: device keys and ids.
//! * [`paths`]: `ORBIT_HOME` layout, node-local agent settings and secrets.

pub mod error;
pub mod events;
pub mod identity;
pub mod intent;
pub mod model;
pub mod paths;
pub mod task;
pub mod traits;

pub use error::{ErrorCode, OrbitError, Result};
pub use events::EventBus;
pub use identity::{DeviceId, DeviceKey};
pub use intent::*;
pub use model::*;
pub use task::*;
pub use traits::*;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Glob match with `*` (any run) and `?` (one char). Used for event subscriptions.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    fn rec(p: &[u8], t: &[u8]) -> bool {
        match (p.first(), t.first()) {
            (None, None) => true,
            (Some(b'*'), _) => rec(&p[1..], t) || (!t.is_empty() && rec(p, &t[1..])),
            (Some(b'?'), Some(_)) => rec(&p[1..], &t[1..]),
            (Some(a), Some(b)) if a == b => rec(&p[1..], &t[1..]),
            _ => false,
        }
    }
    rec(pattern.as_bytes(), text.as_bytes())
}

#[cfg(test)]
mod tests {
    #[test]
    fn glob() {
        assert!(super::glob_match("paperless.*", "paperless.document_added"));
        assert!(super::glob_match("*", "x"));
        assert!(!super::glob_match("web.*", "paperless.x"));
    }
}
