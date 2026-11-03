//! OpenAI-compatible endpoint for Orbit's model tiers, so apps in containers on this node
//! (Zettelrobbe) can use Local AI wherever it runs: requests become `llm.chat` and are
//! routed across the mesh like the assistant's.
//!
//! Listens on `127.0.0.1:7481` (Docker Desktop forwards `host.docker.internal` there) and,
//! on Linux, on the `docker0` address (what `host-gateway` resolves to). Every request
//! needs `Authorization: Bearer <llm_gateway_token>` from this node's `secrets.toml`; the
//! token is created when an app that uses it is installed. Disable with
//! `ORBIT_NO_LLM_GATEWAY=1`.
//!
//! * `GET /v1/models` → `quick`, `work` (and the configured model names, which map to
//!   their tier)
//! * `POST /v1/chat/completions` → `{model, messages, temperature?, max_tokens?,
//!   max_completion_tokens?, response_format?, stream?}`; text and `image_url` parts.
//!   `stream: true` is answered as server-sent events with the whole reply in one chunk.
//! * `POST /v1/embeddings` → `{input: string | [string], input_type?: "document" | "query"}`
//!   with the configured embedding model (`llm.embed`; `model` is ignored). orbit-mail uses
//!   it for semantic search.

use crate::agent::Core;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use orbit_core::{ChatMessage, ChatRequest, ChatResponse, IntentCtx, IntentInvoker, Tier};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;

pub const PORT: u16 = 7481;
pub const TOKEN_SECRET: &str = "llm_gateway_token";

/// Make sure the gateway token exists; returns it.
pub fn ensure_token(paths: &orbit_core::paths::Paths) -> anyhow::Result<String> {
    let path = paths.secrets_toml();
    let mut s = orbit_core::paths::Secrets::load(&path)?;
    if let Some(t) = s.get(TOKEN_SECRET).filter(|t| !t.is_empty()) {
        return Ok(t.to_string());
    }
    use rand::RngCore;
    let mut b = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut b);
    let t = format!("orbit-{}", hex::encode(b));
    s.insert(TOKEN_SECRET, t.clone());
    s.save(&path)?;
    Ok(t)
}

/// Addresses to listen on.
fn listen_addrs() -> Vec<SocketAddr> {
    let mut out = vec![SocketAddr::from(([127, 0, 0, 1], PORT))];
    if cfg!(target_os = "linux") {
        if let Some(ip) = docker0_ip() {
            out.push(SocketAddr::new(ip, PORT));
        }
    }
    out
}

fn docker0_ip() -> Option<std::net::IpAddr> {
    let out = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show", "docker0"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    // "4: docker0    inet 172.17.0.1/16 brd …"
    let cidr = text
        .split_whitespace()
        .skip_while(|w| *w != "inet")
        .nth(1)?;
    cidr.split('/').next()?.parse().ok()
}

pub(crate) async fn run(core: Arc<Core>) {
    if std::env::var("ORBIT_NO_LLM_GATEWAY").is_ok_and(|v| v == "1") {
        return;
    }
    // Local services (orbit-mail) read the token from secrets.toml.
    if let Err(e) = ensure_token(&core.paths) {
        tracing::warn!(error = %e, "llm gateway: cannot create its token");
    }
    let app = Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat))
        .route("/v1/embeddings", post(embeddings))
        .with_state(core.clone());
    for addr in listen_addrs() {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => {
                tracing::info!(%addr, "llm gateway listening");
                let (app, stop) = (app.clone(), core.shutdown.clone());
                tokio::spawn(async move {
                    let _ = axum::serve(l, app)
                        .with_graceful_shutdown(async move { stop.cancelled().await })
                        .await;
                });
            }
            Err(e) => tracing::warn!(%addr, error = %e, "llm gateway: cannot listen"),
        }
    }
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "error": { "message": message.into(), "type": "orbit_error" } })),
    )
        .into_response()
}

fn authorized(core: &Core, headers: &HeaderMap) -> bool {
    let Some(want) = core
        .secrets
        .read()
        .unwrap()
        .get(TOKEN_SECRET)
        .map(String::from)
        .or_else(|| {
            orbit_core::paths::Secrets::load(&core.paths.secrets_toml())
                .ok()?
                .get(TOKEN_SECRET)
                .map(String::from)
        })
    else {
        return false;
    };
    let got = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    !want.is_empty() && constant_time_eq(got.as_bytes(), want.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn models(State(core): State<Arc<Core>>, headers: HeaderMap) -> Response {
    if !authorized(&core, &headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "missing or wrong Orbit gateway token",
        );
    }
    let cfg = core.config.snapshot();
    let mut ids = vec!["quick".to_string(), "work".to_string()];
    for m in [&cfg.models.quick.model, &cfg.models.work.model] {
        if !m.is_empty() && !ids.contains(m) {
            ids.push(m.clone());
        }
    }
    let data: Vec<Value> = ids
        .iter()
        .map(|id| json!({ "id": id, "object": "model", "owned_by": "orbit" }))
        .collect();
    Json(json!({ "object": "list", "data": data })).into_response()
}

/// OpenAI chat request → Orbit `ChatRequest`.
pub(crate) fn to_chat_request(body: &Value, work_model: &str) -> Result<ChatRequest, String> {
    let model = body["model"].as_str().unwrap_or("quick");
    let tier = if model == "work" || (!work_model.is_empty() && model == work_model) {
        Tier::Work
    } else {
        Tier::Quick
    };
    let mut messages = vec![];
    let mut images = vec![];
    for m in body["messages"]
        .as_array()
        .ok_or("messages must be an array")?
    {
        let role = match m["role"].as_str().unwrap_or("user") {
            "developer" => "system",
            r @ ("system" | "user" | "assistant") => r,
            _ => "user",
        };
        let content = match &m["content"] {
            Value::String(s) => s.clone(),
            Value::Array(parts) => {
                let mut text = vec![];
                for p in parts {
                    match p["type"].as_str() {
                        Some("text") => text.push(p["text"].as_str().unwrap_or("").to_string()),
                        Some("image_url") => {
                            if let Some(u) =
                                p["image_url"]["url"].as_str().or(p["image_url"].as_str())
                            {
                                images.push(u.to_string());
                            }
                        }
                        _ => {}
                    }
                }
                text.join("\n")
            }
            _ => String::new(),
        };
        messages.push(ChatMessage {
            role: role.into(),
            content,
        });
    }
    if messages.is_empty() {
        return Err("messages is empty".into());
    }
    let json_schema = match body["response_format"]["type"].as_str() {
        Some("json_schema") => body["response_format"]["json_schema"]["schema"]
            .clone()
            .into(),
        Some("json_object") => Some(json!({ "type": "object" })),
        _ => None,
    }
    .filter(|v: &Value| !v.is_null());
    Ok(ChatRequest {
        tier: Some(tier),
        messages,
        temperature: body["temperature"].as_f64().map(|t| t as f32),
        max_tokens: body["max_completion_tokens"]
            .as_u64()
            .or(body["max_tokens"].as_u64())
            .map(|t| t as u32),
        json_schema,
        images,
        stream_id: None,
        model: None,
    })
}

async fn chat(
    State(core): State<Arc<Core>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorized(&core, &headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "missing or wrong Orbit gateway token",
        );
    }
    let cfg = core.config.snapshot();
    let req = match to_chat_request(&body, &cfg.models.work.model) {
        Ok(r) => r,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    let input = match serde_json::to_value(&req) {
        Ok(v) => v,
        Err(e) => return error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let out = match core
        .router
        .invoke(IntentCtx::system(), "llm.chat", input)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            let status = if e.code == orbit_core::ErrorCode::Unavailable {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_GATEWAY
            };
            return error(status, e.message);
        }
    };
    let r: ChatResponse = serde_json::from_value(out).unwrap_or_default();
    let id = format!(
        "chatcmpl-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..20]
    );
    let created = orbit_core::now_ms() / 1000;
    let model = body["model"].as_str().unwrap_or(&r.model).to_string();
    let usage = json!({
        "prompt_tokens": r.prompt_tokens, "completion_tokens": r.completion_tokens,
        "total_tokens": r.prompt_tokens + r.completion_tokens,
    });
    if body["stream"].as_bool() == Some(true) {
        let chunk = |delta: Value, finish: Value, usage: Option<&Value>| {
            let mut c = json!({
                "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
                "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
            });
            if let Some(u) = usage {
                c["usage"] = u.clone();
            }
            format!("data: {c}\n\n")
        };
        let mut sse = chunk(
            json!({ "role": "assistant", "content": r.content }),
            Value::Null,
            None,
        );
        sse += &chunk(json!({}), json!("stop"), None);
        if body["stream_options"]["include_usage"].as_bool() == Some(true) {
            let mut c = json!({ "id": id, "object": "chat.completion.chunk", "created": created, "model": model, "choices": [] });
            c["usage"] = usage.clone();
            sse += &format!("data: {c}\n\n");
        }
        sse += "data: [DONE]\n\n";
        return (
            [
                ("content-type", "text/event-stream"),
                ("cache-control", "no-cache"),
            ],
            sse,
        )
            .into_response();
    }
    Json(json!({
        "id": id, "object": "chat.completion", "created": created, "model": model,
        "choices": [{ "index": 0, "message": { "role": "assistant", "content": r.content }, "finish_reason": "stop" }],
        "usage": usage,
    }))
    .into_response()
}

async fn embeddings(
    State(core): State<Arc<Core>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorized(&core, &headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "missing or wrong Orbit gateway token",
        );
    }
    let texts: Vec<String> = match &body["input"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
        _ => vec![],
    };
    if texts.is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "input must be a string or an array of strings",
        );
    }
    let kind = match body["input_type"].as_str().unwrap_or("document") {
        "query" | "search_query" => "query",
        _ => "document",
    };
    let mut model = String::new();
    let mut data = vec![];
    for batch in texts.chunks(orbit_core::EMBED_MAX_TEXTS) {
        let input = json!({ "texts": batch, "kind": kind });
        let out = match core
            .router
            .invoke(IntentCtx::system(), "llm.embed", input)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                let status = if e.code == orbit_core::ErrorCode::Unavailable {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::BAD_GATEWAY
                };
                return error(status, e.message);
            }
        };
        let r: orbit_core::EmbedResponse = serde_json::from_value(out).unwrap_or_default();
        model = r.model;
        for v in r.vectors {
            data.push(json!({ "object": "embedding", "index": data.len(), "embedding": v }));
        }
    }
    Json(json!({ "object": "list", "data": data, "model": model, "usage": { "prompt_tokens": 0, "total_tokens": 0 } })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_openai_requests() {
        let r = to_chat_request(
            &json!({
                "model": "work", "temperature": 0.2, "max_tokens": 100,
                "messages": [
                    {"role": "system", "content": "be brief"},
                    {"role": "user", "content": [{"type": "text", "text": "read this"},
                                                  {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]},
                ],
                "response_format": {"type": "json_schema", "json_schema": {"name": "x", "schema": {"type": "object"}}},
            }),
            "qwen/qwen3.8-27b",
        )
        .unwrap();
        assert_eq!(r.tier, Some(Tier::Work));
        assert_eq!(r.messages[1].content, "read this");
        assert_eq!(r.images, vec!["data:image/png;base64,AAAA"]);
        assert_eq!(r.json_schema, Some(json!({"type": "object"})));
        assert_eq!(r.max_tokens, Some(100));
        let q = to_chat_request(
            &json!({"model": "gpt-4o", "messages": [{"role": "user", "content": "hi"}]}),
            "w",
        )
        .unwrap();
        assert_eq!(q.tier, Some(Tier::Quick));
        assert!(q.json_schema.is_none());
        let w = to_chat_request(
            &json!({"model": "w", "messages": [{"role": "developer", "content": "x"}]}),
            "w",
        )
        .unwrap();
        assert_eq!(
            (w.tier, w.messages[0].role.as_str()),
            (Some(Tier::Work), "system")
        );
        assert!(to_chat_request(&json!({"messages": []}), "").is_err());
    }

    #[test]
    fn constant_time_compare() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
