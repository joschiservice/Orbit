//! Orbit assistant (anchor): one-off requests over intents, the standing-task compiler
//! and scheduler, conditions/templates, approvals, grants and the audit log.
//!
//! Wiring (see [`runtime::AssistantRuntime`]):
//!
//! ```text
//! let rt = AssistantRuntime::new(AssistantDeps { node_name, invoker: None, config, store, events, notifier })?;
//! let router = Router::new(..., rt.gate());      // the agent's IntentInvoker
//! rt.set_invoker(router.clone());
//! rpc_dispatch.add(rt.rpc());
//! if anchor { rt.start_scheduler(); }
//! ```

pub mod approvals;
pub mod assistant;
pub mod clock;
pub mod condition;
pub mod db;
pub mod diff;
pub mod gate;
pub mod llm;
pub mod prompts;
pub mod rpc;
pub mod runtime;
pub mod scheduler;

pub use approvals::Approvals;
pub use assistant::{Assistant, AssistantOptions, TaskDraft};
pub use clock::{Clock, ManualClock, SystemClock};
pub use gate::AssistantGate;
pub use llm::{InvokerCell, Llm};
pub use rpc::AssistantRpc;
pub use runtime::{AssistantDeps, AssistantRuntime, RuntimeOptions};
pub use scheduler::{Scheduler, SchedulerOptions};

/// Truncate to at most `max` chars (not bytes), appending `…` when cut.
pub(crate) fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}
