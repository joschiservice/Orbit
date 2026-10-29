//! Conversions between wire (`orbit_proto`) and core types.

use orbit_core::{Desired, DeviceId, ErrorCode, OrbitError, RunState, ServiceState, SignedChange};
use orbit_proto as p;

pub fn error_from_proto(e: p::Error) -> OrbitError {
    let data = if e.data_json.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_str(&e.data_json).unwrap_or(serde_json::Value::Null)
    };
    OrbitError {
        code: ErrorCode::parse(&e.code),
        message: e.message,
        data,
    }
}

pub fn error_to_proto(e: &OrbitError) -> p::Error {
    p::Error {
        code: e.code.as_str().into(),
        message: e.message.clone(),
        data_json: if e.data.is_null() {
            String::new()
        } else {
            e.data.to_string()
        },
    }
}

pub fn change_to_proto(c: SignedChange) -> p::SignedChange {
    p::SignedChange {
        hash: c.hash,
        change: c.change,
        author: c.author.0,
        signature: c.signature,
    }
}

pub fn change_from_proto(c: p::SignedChange) -> SignedChange {
    SignedChange {
        hash: c.hash,
        change: c.change,
        author: DeviceId(c.author),
        signature: c.signature,
    }
}

fn desired_str(d: Desired) -> &'static str {
    match d {
        Desired::Running => "running",
        Desired::Stopped => "stopped",
    }
}

pub fn state_to_proto(s: &ServiceState) -> p::ServiceStatus {
    p::ServiceStatus {
        name: s.name.clone(),
        node: s.node.clone(),
        runtime: s.runtime.clone(),
        state: s.state.as_str().into(),
        desired: desired_str(s.desired).into(),
        detail: s.detail.clone(),
        cpu_pct: s.cpu_pct,
        mem_bytes: s.mem_bytes,
        since_unix: s.since_unix,
        health: s.health.clone(),
        web_ui: s.web_ui.clone(),
        adapter: s.adapter.clone(),
    }
}

pub fn state_from_proto(s: p::ServiceStatus) -> ServiceState {
    ServiceState {
        name: s.name,
        node: s.node,
        runtime: s.runtime,
        state: RunState::parse(&s.state),
        desired: if s.desired == "stopped" {
            Desired::Stopped
        } else {
            Desired::Running
        },
        detail: s.detail,
        cpu_pct: s.cpu_pct,
        mem_bytes: s.mem_bytes,
        since_unix: s.since_unix,
        health: s.health,
        web_ui: s.web_ui,
        adapter: s.adapter,
    }
}
