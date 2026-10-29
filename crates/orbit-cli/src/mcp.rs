//! `orbit mcp`: Model Context Protocol server over stdio (JSON-RPC 2.0, one message
//! per line). Every non-internal intent becomes a tool; calls run with `Caller::Mcp`
//! and wait for user approval when the permission gate asks for it.

use crate::conn::Cli;
use anyhow::Result;
use orbit_core::{Caller, ErrorCode, IntentDef};
use orbit_net::NodeConn;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

pub const PROTOCOL_VERSION: &str = "2025-06-18";
const APPROVAL_WAIT: Duration = Duration::from_secs(300);

struct State {
    cli: Cli,
    client_name: Mutex<String>,
    tools: Mutex<HashMap<String, String>>,
    conn: Mutex<Option<NodeConn>>,
    out: Mutex<tokio::io::Stdout>,
}

pub fn tool_name(intent: &str) -> String {
    intent.replace('.', "__")
}

fn intent_name(tool: &str) -> String {
    tool.replace("__", ".")
}

pub fn tool_def(d: &IntentDef) -> Value {
    let mut schema = d.input_schema.clone();
    if !schema.is_object() {
        schema = json!({ "type": "object" });
    }
    if schema.get("type").is_none() {
        schema["type"] = json!("object");
    }
    let perm = match d.permission {
        orbit_core::Permission::Read => "read",
        orbit_core::Permission::Write => "write (needs approval)",
        orbit_core::Permission::Destructive => "destructive (always needs approval)",
    };
    let mut desc = d.description.clone();
    if !d.node.is_empty() {
        desc.push_str(&format!(" [node: {}; permission: {perm}]", d.node));
    }
    json!({
        "name": tool_name(&d.name),
        "title": d.title,
        "description": desc,
        "inputSchema": schema,
        "annotations": {
            "readOnlyHint": d.permission == orbit_core::Permission::Read,
            "destructiveHint": d.permission == orbit_core::Permission::Destructive,
        }
    })
}

pub async fn serve(cli: Cli) -> Result<()> {
    let state = Arc::new(State {
        cli,
        client_name: Mutex::new("mcp".into()),
        tools: Mutex::new(HashMap::new()),
        conn: Mutex::new(None),
        out: Mutex::new(tokio::io::stdout()),
    });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut inflight = tokio::task::JoinSet::new();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                write(&state, json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}})).await;
                continue;
            }
        };
        // `initialize` completes before anything else is processed (client name).
        if msg.get("method").and_then(Value::as_str) == Some("initialize") {
            if let Some(resp) = handle(&state, msg).await {
                write(&state, resp).await;
            }
            continue;
        }
        let state = state.clone();
        inflight.spawn(async move {
            if let Some(resp) = handle(&state, msg).await {
                write(&state, resp).await;
            }
        });
        while inflight.try_join_next().is_some() {}
    }
    // stdin closed: finish what is in flight.
    while inflight.join_next().await.is_some() {}
    Ok(())
}

async fn write(state: &State, v: Value) {
    let mut out = state.out.lock().await;
    let mut s = v.to_string();
    s.push('\n');
    let _ = out.write_all(s.as_bytes()).await;
    let _ = out.flush().await;
}

async fn conn(state: &State) -> Result<NodeConn> {
    let mut g = state.conn.lock().await;
    if let Some(c) = g.as_ref().filter(|c| !c.is_closed()) {
        return Ok(c.clone());
    }
    let c = state.cli.target().await?;
    *g = Some(c.clone());
    Ok(c)
}

async fn handle(state: &State, msg: Value) -> Option<Value> {
    let id = msg.get("id").cloned().filter(|v| !v.is_null());
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    // Notifications (notifications/initialized, cancelled, ...) and responses: no reply.
    let id = id?;
    if method.is_empty() {
        return None;
    }
    let result: std::result::Result<Value, (i64, String)> = match method.as_str() {
        "initialize" => {
            if let Some(n) = params.pointer("/clientInfo/name").and_then(Value::as_str) {
                *state.client_name.lock().await = n.to_string();
            }
            Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "orbit", "title": "Orbit", "version": orbit_core::VERSION },
                "instructions": "Tools control the user's Orbit (personal infrastructure: services, documents, models). Write and destructive tools wait for the user's approval in the Orbit app or `orbit approvals`."
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => list_tools(state)
            .await
            .map_err(|e| (-32603, format!("{e:#}"))),
        "tools/call" => Ok(call_tool(state, &params).await),
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, message)) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    })
}

async fn list_tools(state: &State) -> Result<Value> {
    let r = conn(state).await?.rpc("intents.list", json!({})).await?;
    let defs: Vec<IntentDef> = serde_json::from_value(r["intents"].clone()).unwrap_or_default();
    let mut map = state.tools.lock().await;
    map.clear();
    let mut tools = vec![];
    for d in defs.iter().filter(|d| !d.internal) {
        map.insert(tool_name(&d.name), d.name.clone());
        tools.push(tool_def(d));
    }
    Ok(json!({ "tools": tools }))
}

fn tool_error(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}

fn tool_ok(v: Value) -> Value {
    let text = serde_json::to_string_pretty(&v).unwrap_or_default();
    let mut r = json!({ "content": [{ "type": "text", "text": text }], "isError": false });
    if v.is_object() {
        r["structuredContent"] = v;
    }
    r
}

async fn call_tool(state: &State, params: &Value) -> Value {
    let Some(tool) = params.get("name").and_then(Value::as_str) else {
        return tool_error("missing tool name".into());
    };
    let args = params
        .get("arguments")
        .cloned()
        .filter(|a| !a.is_null())
        .unwrap_or(json!({}));
    let intent = state
        .tools
        .lock()
        .await
        .get(tool)
        .cloned()
        .unwrap_or_else(|| intent_name(tool));
    let caller = Caller::Mcp {
        device: state.cli.device_id(),
        client: state.client_name.lock().await.clone(),
    };
    let conn = match conn(state).await {
        Ok(c) => c,
        Err(e) => return tool_error(format!("orbit unreachable: {e:#}")),
    };
    match conn.invoke_intent(&intent, &args, &caller, None).await {
        Ok(v) => tool_ok(v),
        Err(e) if e.code == ErrorCode::ApprovalRequired => {
            let Some(approval_id) = e
                .data
                .get("approval_id")
                .and_then(Value::as_str)
                .map(String::from)
            else {
                return tool_error(format!("approval required: {}", e.message));
            };
            eprintln!("orbit mcp: {intent} waits for approval {approval_id} (approve in the app or `orbit approvals approve {approval_id}`)");
            match wait_approval(state, &approval_id).await {
                Ok(true) => match conn
                    .invoke_intent(&intent, &args, &caller, Some(&approval_id))
                    .await
                {
                    Ok(v) => tool_ok(v),
                    Err(e) => tool_error(format!("{}: {}", e.code.as_str(), e.message)),
                },
                Ok(false) => tool_error(format!("the user denied {intent}")),
                Err(e) => tool_error(format!("approval {approval_id}: {e:#}")),
            }
        }
        Err(e) => tool_error(format!("{}: {}", e.code.as_str(), e.message)),
    }
}

/// Poll the anchor until the approval is decided. Ok(true) = approved.
async fn wait_approval(state: &State, id: &str) -> Result<bool> {
    let deadline = tokio::time::Instant::now() + APPROVAL_WAIT;
    let anchor = state.cli.anchor().await?;
    loop {
        if let Ok(list) = anchor.rpc("approvals.list", json!({})).await {
            if let Some(a) = list
                .as_array()
                .and_then(|l| l.iter().find(|a| a["id"] == id))
            {
                match a["state"].as_str() {
                    Some("approved") => return Ok(true),
                    Some("denied") | Some("expired") => return Ok(false),
                    _ => {}
                }
            }
        }
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!(
                "timed out after {} s waiting for approval",
                APPROVAL_WAIT.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_roundtrip() {
        assert_eq!(
            tool_name("paperless.get_document"),
            "paperless__get_document"
        );
        assert_eq!(
            intent_name("paperless__get_document"),
            "paperless.get_document"
        );
        assert_eq!(
            intent_name(&tool_name("orbit.service.start")),
            "orbit.service.start"
        );
    }
}
