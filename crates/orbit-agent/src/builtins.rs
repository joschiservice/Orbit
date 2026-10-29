//! Built-in intents served by every agent.

use crate::agent::Core;
use orbit_core::{
    EventDef, IntentCtx, IntentDef, Notification, NotifyReport, OrbitError, Permission, Result,
};
use serde_json::{json, Value};

pub const SERVICES_LIST: &str = "orbit.services.list";
pub const SERVICE_START: &str = "orbit.service.start";
pub const SERVICE_STOP: &str = "orbit.service.stop";
pub const SERVICE_RESTART: &str = "orbit.service.restart";
pub const SERVICE_UPDATE: &str = "orbit.service.update";
pub const LOGS_TAIL: &str = "orbit.logs.tail";
pub const METRICS_NODE: &str = "orbit.metrics.node";
pub const NOTIFY: &str = "orbit.notify";

const ALL: &[&str] = &[
    SERVICES_LIST,
    SERVICE_START,
    SERVICE_STOP,
    SERVICE_RESTART,
    SERVICE_UPDATE,
    LOGS_TAIL,
    METRICS_NODE,
    NOTIFY,
];

pub fn is_builtin(name: &str) -> bool {
    ALL.contains(&name)
}

fn service_state_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"}, "node": {"type": "string"}, "runtime": {"type": "string"},
            "state": {"type": "string", "enum": ["running", "stopped", "starting", "failed", "unknown"]},
            "desired": {"type": "string", "enum": ["running", "stopped"]},
            "detail": {"type": "string"}, "cpu_pct": {"type": "number"}, "mem_bytes": {"type": "integer"},
            "since_unix": {"type": "integer"}, "health": {"type": "string"}, "web_ui": {"type": "string"}, "adapter": {"type": "string"}
        }
    })
}

fn service_input() -> Value {
    json!({
        "type": "object",
        "properties": { "service": {"type": "string", "description": "Service name as configured in Orbit"} },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn action_output() -> Value {
    json!({ "type": "object", "properties": { "ok": {"type": "boolean"}, "message": {"type": "string"} }, "required": ["ok", "message"] })
}

fn def(
    node: &str,
    name: &str,
    title: &str,
    description: &str,
    permission: Permission,
    input: Value,
    output: Value,
) -> IntentDef {
    IntentDef {
        name: name.into(),
        title: title.into(),
        description: description.into(),
        permission,
        input_schema: input,
        output_schema: output,
        node: node.into(),
        adapter: String::new(),
        internal: false,
    }
}

pub fn defs(node: &str) -> Vec<IntentDef> {
    let metrics_out = json!({
        "type": "object",
        "properties": {
            "node": {"type": "string"}, "ts_ms": {"type": "integer"}, "cpu_pct": {"type": "number"},
            "mem_used": {"type": "integer"}, "mem_total": {"type": "integer"}, "load1": {"type": "number"},
            "disk_used": {"type": "integer"}, "disk_total": {"type": "integer"},
            "net_rx_bps": {"type": "integer"}, "net_tx_bps": {"type": "integer"}, "uptime_secs": {"type": "integer"},
            "services": {"type": "array", "items": {"type": "object"}}
        }
    });
    vec![
        def(
            node,
            SERVICES_LIST,
            "List services",
            "List all services across all online nodes with their live state (running/stopped), desired state, CPU and memory.",
            Permission::Read,
            json!({ "type": "object", "properties": { "node": {"type": "string", "description": "Only services on this node"} }, "additionalProperties": false }),
            json!({ "type": "object", "properties": { "services": {"type": "array", "items": service_state_schema()} }, "required": ["services"] }),
        ),
        def(node, SERVICE_START, "Start service", "Start a service and keep it running (records desired state 'running').", Permission::Write, service_input(), action_output()),
        def(node, SERVICE_STOP, "Stop service", "Stop a service and keep it stopped (records desired state 'stopped').", Permission::Write, service_input(), action_output()),
        def(node, SERVICE_RESTART, "Restart service", "Restart a running service.", Permission::Write, service_input(), action_output()),
        def(node, SERVICE_UPDATE, "Update service", "Pull the latest image/version of a service and recreate it.", Permission::Write, service_input(), action_output()),
        def(
            node,
            LOGS_TAIL,
            "Tail service logs",
            "Return the last log lines of a service.",
            Permission::Read,
            json!({
                "type": "object",
                "properties": {
                    "service": {"type": "string"},
                    "lines": {"type": "integer", "minimum": 1, "maximum": 5000, "default": 100}
                },
                "required": ["service"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "service": {"type": "string"},
                    "lines": {"type": "array", "items": {"type": "object", "properties": {
                        "ts_ms": {"type": "integer"}, "stream": {"type": "string"}, "line": {"type": "string"}
                    }}}
                }
            }),
        ),
        def(
            node,
            METRICS_NODE,
            "Node metrics",
            "Current CPU, memory, load, disk, network and uptime of a node (default: the node serving the call).",
            Permission::Read,
            json!({ "type": "object", "properties": { "node": {"type": "string"} }, "additionalProperties": false }),
            metrics_out,
        ),
        def(
            node,
            NOTIFY,
            "Send notification",
            "Send a push notification to the owner's devices (delivered by the anchor node).",
            Permission::Read,
            json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string"}, "body": {"type": "string"},
                    "url": {"type": "string", "description": "Deep link to open"},
                    "task_id": {"type": "string"}, "thread": {"type": "string"}
                },
                "required": ["title"],
                "additionalProperties": false
            }),
            json!({ "type": "object", "properties": {
                "delivered": {"type": "integer"}, "failed": {"type": "integer"}, "errors": {"type": "array", "items": {"type": "string"}}
            }}),
        ),
    ]
}

pub fn event_defs(node: &str) -> Vec<EventDef> {
    let ev = |name: &str, description: &str, payload: Value| EventDef {
        name: name.into(),
        description: description.into(),
        payload_schema: payload,
        node: node.into(),
    };
    vec![
        ev(
            "orbit.service.state_changed",
            "A service changed its live state.",
            json!({"type": "object", "properties": {"service": {"type": "string"}, "node": {"type": "string"}, "state": {"type": "string"}, "previous": {"type": "string"}, "desired": {"type": "string"}, "detail": {"type": "string"}}}),
        ),
        ev(
            "orbit.node.online",
            "A peer node came online.",
            json!({"type": "object", "properties": {"device_id": {"type": "string"}, "name": {"type": "string"}}}),
        ),
        ev(
            "orbit.node.offline",
            "A peer node went offline.",
            json!({"type": "object", "properties": {"device_id": {"type": "string"}, "name": {"type": "string"}}}),
        ),
        ev(
            "config.changed",
            "The replicated configuration changed.",
            json!({"type": "object"}),
        ),
    ]
}

fn str_field(input: &Value, key: &str) -> Result<String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .ok_or_else(|| OrbitError::invalid(format!("missing string field `{key}`")))
}

impl Core {
    pub(crate) async fn exec_builtin(
        &self,
        ctx: &IntentCtx,
        name: &str,
        input: Value,
    ) -> Result<Value> {
        match name {
            SERVICES_LIST => {
                let node = input
                    .get("node")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let mut services = self.list_all_services().await;
                if !node.is_empty() {
                    services.retain(|s| s.node == node);
                }
                Ok(json!({ "services": services }))
            }
            SERVICE_START | SERVICE_STOP | SERVICE_RESTART | SERVICE_UPDATE => {
                let service = str_field(&input, "service")?;
                let action = name.rsplit('.').next().unwrap();
                let message = self.service_action(&service, action).await?;
                Ok(json!({ "ok": true, "message": message }))
            }
            LOGS_TAIL => {
                let service = str_field(&input, "service")?;
                let lines = input
                    .get("lines")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .clamp(1, 5000) as u32;
                let logs = self.collect_logs(&service, lines).await?;
                Ok(
                    json!({ "service": service, "lines": logs.iter().map(crate::log_json).collect::<Vec<_>>() }),
                )
            }
            METRICS_NODE => {
                let node = input.get("node").and_then(Value::as_str).unwrap_or("");
                if node.is_empty() || node == self.node_name {
                    Ok(crate::metrics_json(&self.node_metrics().await))
                } else {
                    let conn = self.mesh.conn(node).await?;
                    Ok(crate::metrics_json(&conn.metrics().await?))
                }
            }
            NOTIFY => {
                let n: Notification = serde_json::from_value(input.clone())?;
                if self.is_anchor() {
                    match self.notifier() {
                        Some(notifier) => Ok(serde_json::to_value(notifier.notify(n).await?)?),
                        None => {
                            if let Err(e) = crate::notify::record(&self.store, &n).await {
                                tracing::warn!("notification history: {e:#}");
                            }
                            tracing::info!(title = %n.title, body = %n.body, url = %n.url, "notification (no notifier configured)");
                            Ok(serde_json::to_value(NotifyReport::default())?)
                        }
                    }
                } else {
                    let conn = self.mesh.anchor_conn().await.map_err(|e| {
                        OrbitError::unavailable(format!("anchor unreachable: {}", e.message))
                    })?;
                    conn.invoke_intent(NOTIFY, &input, &ctx.caller, ctx.approval_id.as_deref())
                        .await
                }
            }
            _ => Err(OrbitError::not_found(name.to_string())),
        }
    }
}
