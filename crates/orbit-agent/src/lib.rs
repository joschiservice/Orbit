//! The Orbit node agent as a library: composition of the QUIC server, intent router,
//! reconcile loop, built-in intents, peer mesh and event fan-out.
//!
//! ```no_run
//! # async fn run() -> anyhow::Result<()> {
//! use orbit_agent::Agent;
//! let agent = Agent::builder(orbit_core::paths::Paths::default_home())
//!     // .adapter_factory(Arc::new(PaperlessFactory))
//!     // .rpc_handler_with(|ctx| Arc::new(Assistant::new(ctx.clone())))
//!     // .gate_with(|ctx| ...).notifier(...)
//!     .on_start(|ctx| async move { tracing::info!("started {}", ctx.node_name) })
//!     .start()
//!     .await?;
//! agent.run_until_signal().await;
//! # Ok(()) }
//! ```

pub mod agent;
pub mod ambient;
pub mod apps;
pub mod apps_compose;
pub mod builtins;
pub mod context;
pub mod gate;
pub mod handler;
pub mod llm_gateway;
pub mod local_join;
pub mod mail_setup;
pub mod mesh;
pub mod notify;
pub mod router;
pub mod rpc;
pub mod setup;
pub mod transport;

pub use agent::{Agent, AgentBuilder, RunningAgent};
pub use ambient::{AmbientFeed, AmbientItem};
pub use context::AgentContext;
pub use gate::BasicGate;
pub use mesh::{Mesh, NodeStatus};
pub use router::Router;

/// Re-exported for the CLI and tests.
pub use orbit_config::{enroll, ConfigLog};

/// MetricsSample → JSON in the `MetricsView` shape (see ARCHITECTURE.md).
pub fn metrics_json(m: &orbit_proto::MetricsSample) -> serde_json::Value {
    serde_json::json!({
        "node": m.node,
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
        "services": m.services.iter().map(|s| serde_json::json!({
            "name": s.name, "cpu_pct": s.cpu_pct, "mem_bytes": s.mem_bytes,
            "net_rx_bps": s.net_rx_bps, "net_tx_bps": s.net_tx_bps,
        })).collect::<Vec<_>>(),
    })
}

/// LogLine → JSON in the `LogLineView` shape.
pub fn log_json(l: &orbit_proto::LogLine) -> serde_json::Value {
    serde_json::json!({ "service": l.service, "ts_ms": l.ts_unix_ms, "stream": l.stream, "line": l.line })
}
