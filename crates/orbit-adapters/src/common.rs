//! Helpers shared by the adapters: HTTP error mapping, input parsing, intent defs.

use orbit_core::{ErrorCode, IntentDef, OrbitError, Permission, Result};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

pub const SCHEMA_DRAFT: &str = "https://json-schema.org/draft/2020-12/schema";

/// Adds `$schema` to a schema object.
pub fn schema(mut v: Value) -> Value {
    if let Value::Object(m) = &mut v {
        m.insert("$schema".into(), json!(SCHEMA_DRAFT));
    }
    v
}

/// The empty-object input schema for parameterless intents.
pub fn empty_input() -> Value {
    schema(json!({"type": "object", "properties": {}, "additionalProperties": false}))
}

#[allow(clippy::too_many_arguments)]
pub fn intent(
    name: &str,
    title: &str,
    description: &str,
    permission: Permission,
    input: Value,
    output: Value,
    adapter: &str,
    node: &str,
    internal: bool,
) -> IntentDef {
    IntentDef {
        name: name.into(),
        title: title.into(),
        description: description.into(),
        permission,
        input_schema: schema(input),
        output_schema: schema(output),
        node: node.into(),
        adapter: adapter.into(),
        internal,
    }
}

/// Deserialize intent input; `null` is treated as `{}`. Errors are `invalid_input`.
pub fn parse_input<T: DeserializeOwned>(intent: &str, input: Value) -> Result<T> {
    let input = if input.is_null() { json!({}) } else { input };
    serde_json::from_value(input)
        .map_err(|e| OrbitError::invalid(format!("{intent}: invalid input: {e}")))
}

/// Map a transport-level reqwest error.
pub fn map_reqwest(service: &str, e: reqwest::Error) -> OrbitError {
    if e.is_timeout() {
        OrbitError::unavailable(format!("{service}: request timed out"))
    } else if e.is_connect() {
        OrbitError::unavailable(format!("{service}: unreachable ({})", root_cause(&e)))
    } else if e.is_decode() {
        OrbitError::internal(format!("{service}: invalid response: {e}"))
    } else if e.is_redirect() {
        OrbitError::unavailable(format!("{service}: too many redirects"))
    } else if e.is_builder() {
        OrbitError::invalid(format!("{service}: {e}"))
    } else {
        OrbitError::unavailable(format!("{service}: {}", root_cause(&e)))
    }
}

fn root_cause(e: &(dyn std::error::Error + 'static)) -> String {
    let mut cur = e;
    while let Some(next) = cur.source() {
        cur = next;
    }
    cur.to_string()
}

/// Map a non-success HTTP status to an OrbitError.
pub fn map_status(service: &str, status: reqwest::StatusCode, body: &str) -> OrbitError {
    let excerpt = truncate_chars(body.trim(), 300);
    let msg = if excerpt.is_empty() {
        format!("{service}: HTTP {status}")
    } else {
        format!("{service}: HTTP {status}: {excerpt}")
    };
    match status.as_u16() {
        404 | 410 => OrbitError::not_found(msg),
        401 | 403 => OrbitError::denied(msg),
        400 | 405 | 409 | 413 | 415 | 422 => {
            if status.as_u16() == 409 {
                OrbitError::new(ErrorCode::Conflict, msg)
            } else {
                OrbitError::invalid(msg)
            }
        }
        429 => OrbitError::rate_limited(60, msg),
        _ => OrbitError::unavailable(msg),
    }
}

/// Read a response, mapping non-2xx to errors, and parse JSON (empty body → null).
pub async fn json_response(service: &str, resp: reqwest::Response) -> Result<Value> {
    let status = resp.status();
    let text = resp.text().await.map_err(|e| map_reqwest(service, e))?;
    if !status.is_success() {
        return Err(map_status(service, status, &text));
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text)
        .map_err(|e| OrbitError::internal(format!("{service}: invalid JSON response: {e}")))
}

/// Truncate to at most `max` chars on a char boundary.
pub fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// Remove `<...>` tags (used for paperless search highlights) and collapse whitespace.
pub fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let out = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn settings_str(settings: &Value, key: &str) -> Option<String> {
    settings
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn settings_u64(settings: &Value, key: &str) -> Option<u64> {
    settings.get(key).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    })
}

/// Normalize a base URL: must be http(s), trailing slash removed.
pub fn base_url(raw: &str, what: &str) -> anyhow::Result<String> {
    let u = url::Url::parse(raw)
        .map_err(|e| anyhow::anyhow!("{what}: invalid base_url {raw:?}: {e}"))?;
    if u.scheme() != "http" && u.scheme() != "https" {
        anyhow::bail!("{what}: base_url must be http(s): {raw}");
    }
    Ok(raw.trim_end_matches('/').to_string())
}

/// Thousands separator for glance summaries.
pub fn fmt_count(n: u64) -> String {
    let digits: Vec<char> = n.to_string().chars().collect();
    let groups: Vec<String> = digits
        .rchunks(3)
        .rev()
        .map(|g| g.iter().collect())
        .collect();
    groups.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(fmt_count(1284), "1,284");
        assert_eq!(fmt_count(12), "12");
        assert_eq!(fmt_count(1234567), "1,234,567");
        assert_eq!(truncate_chars("häll", 2), "hä");
        assert_eq!(
            strip_tags("a <b>zebra</b>  &amp; <span class=\"match\">x</span>"),
            "a zebra & x"
        );
        assert_eq!(
            map_status("x", reqwest::StatusCode::NOT_FOUND, "").code,
            ErrorCode::NotFound
        );
        assert_eq!(
            map_status("x", reqwest::StatusCode::FORBIDDEN, "").code,
            ErrorCode::PermissionDenied
        );
        assert_eq!(
            map_status("x", reqwest::StatusCode::UNAUTHORIZED, "").code,
            ErrorCode::PermissionDenied
        );
        assert_eq!(
            map_status("x", reqwest::StatusCode::BAD_GATEWAY, "").code,
            ErrorCode::Unavailable
        );
    }
}

/// Emits throttled [`orbit_core::LLM_PROGRESS`] events for one streamed `llm.chat`.
/// Stage changes go out at once; text updates at most every [`Progress::INTERVAL`].
#[derive(Clone)]
pub struct Progress {
    inner: std::sync::Arc<std::sync::Mutex<ProgressInner>>,
}

struct ProgressInner {
    events: orbit_core::EventBus,
    node: String,
    data: orbit_core::LlmProgress,
    last: Option<std::time::Instant>,
}

impl Progress {
    pub const INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);
    const REASONING_TAIL: usize = 400;

    pub fn new(events: orbit_core::EventBus, node: &str, stream_id: &str, model: &str) -> Self {
        let data = orbit_core::LlmProgress {
            stream_id: stream_id.into(),
            model: model.into(),
            ..Default::default()
        };
        Progress {
            inner: std::sync::Arc::new(std::sync::Mutex::new(ProgressInner {
                events: events.clone(),
                node: node.into(),
                data,
                last: None,
            })),
        }
    }

    pub fn stage(&self) -> String {
        self.inner.lock().unwrap().data.stage.clone()
    }

    /// Move to `stage` (emits right away when it changes).
    pub fn set_stage(&self, stage: &str) {
        self.update(|d| d.stage = stage.into())
    }

    /// Reply text and reasoning so far; the stage follows from what is arriving.
    pub fn tokens(&self, text: &str, reasoning: &str) {
        self.update(|d| {
            d.stage = if text.trim().is_empty() && !reasoning.is_empty() {
                "thinking"
            } else {
                "writing"
            }
            .into();
            d.text = text.into();
            let skip = reasoning
                .chars()
                .count()
                .saturating_sub(Self::REASONING_TAIL);
            d.reasoning = reasoning.chars().skip(skip).collect();
        })
    }

    fn update(&self, f: impl FnOnce(&mut orbit_core::LlmProgress)) {
        let mut g = self.inner.lock().unwrap();
        let before = g.data.stage.clone();
        f(&mut g.data);
        let due = g.last.is_none_or(|t| t.elapsed() >= Self::INTERVAL);
        if g.data.stage != before || due {
            g.last = Some(std::time::Instant::now());
            let payload = serde_json::to_value(&g.data).unwrap_or_default();
            g.events.emit(orbit_core::Event::new(
                orbit_core::LLM_PROGRESS,
                g.node.clone(),
                payload,
            ));
        }
    }
}

/// Aborts a background task when dropped (e.g. when the request it watches is cancelled).
pub struct AbortOnDrop(pub tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort()
    }
}

/// The internal `llm.models` intent: chat models this node can run (for model pickers).
pub fn llm_models_def(adapter: &str, node: &str) -> IntentDef {
    intent(
        "llm.models",
        "Chat models",
        "Chat models downloaded on this node (no embedding models), with load state.",
        Permission::Read,
        empty_input(),
        json!({
            "type": "object",
            "properties": {
                "models": {"type": "array", "items": {"type": "object", "properties": {
                    "id": {"type": "string"}, "title": {"type": "string"}, "loaded": {"type": "boolean"},
                    "size_bytes": {"type": "integer"}, "vision": {"type": "boolean"},
                }, "required": ["id"]}},
            },
            "required": ["models"],
        }),
        adapter,
        node,
        true,
    )
}

/// The model a chat uses: the forced one (`ChatRequest.model`) or the tier's.
/// Returns `(model, forced)`.
pub fn chat_model(
    req: &orbit_core::ChatRequest,
    tier_model: impl FnOnce() -> String,
) -> (String, bool) {
    match req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        Some(m) => (m.to_string(), true),
        None => (tier_model(), false),
    }
}

/// The internal `llm.embed` intent.
pub fn llm_embed_def(adapter: &str, node: &str) -> IntentDef {
    intent(
        "llm.embed",
        "Embed text",
        "Embedding vectors from this node's embedding model, for semantic search.",
        Permission::Read,
        json!({
            "type": "object",
            "properties": {
                "texts": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": orbit_core::EMBED_MAX_TEXTS},
                "kind": {"enum": ["document", "query"], "default": "document"},
            },
            "required": ["texts"],
        }),
        json!({
            "type": "object",
            "properties": {
                "model": {"type": "string"},
                "dims": {"type": "integer"},
                "vectors": {"type": "array", "items": {"type": "array", "items": {"type": "number"}}},
            },
            "required": ["model", "dims", "vectors"],
        }),
        adapter,
        node,
        true,
    )
}

/// Parse and check `llm.embed` input.
pub fn embed_request(input: Value) -> Result<orbit_core::EmbedRequest> {
    let req: orbit_core::EmbedRequest = serde_json::from_value(input)
        .map_err(|e| OrbitError::invalid(format!("llm.embed: invalid input: {e}")))?;
    if req.texts.is_empty() || req.texts.len() > orbit_core::EMBED_MAX_TEXTS {
        return Err(OrbitError::invalid(format!(
            "llm.embed: send 1 to {} texts",
            orbit_core::EMBED_MAX_TEXTS
        )));
    }
    if !matches!(req.kind.as_str(), "" | "document" | "query") {
        return Err(OrbitError::invalid(
            "llm.embed: kind must be document or query",
        ));
    }
    Ok(req)
}

/// An embedding model by configured name: exact or without the publisher, else the first
/// embedding model whose id contains it (`qwen3-embedding-0.6b` finds
/// `text-embedding-qwen3-embedding-0.6b`).
pub fn find_embedding_model<'a, M>(
    models: &'a [M],
    wanted: &str,
    id: impl Fn(&M) -> &str,
    is_embedding: impl Fn(&M) -> bool,
) -> Option<&'a M> {
    let w = wanted.trim().to_ascii_lowercase();
    if w.is_empty() {
        return None;
    }
    let tail = |s: &str| s.rsplit('/').next().unwrap_or(s).to_ascii_lowercase();
    let embeds: Vec<&M> = models.iter().filter(|m| is_embedding(m)).collect();
    embeds
        .iter()
        .find(|m| id(m).eq_ignore_ascii_case(&w) || tail(id(m)) == tail(&w))
        .or_else(|| {
            embeds
                .iter()
                .find(|m| id(m).to_ascii_lowercase().contains(&tail(&w)))
        })
        .copied()
}
