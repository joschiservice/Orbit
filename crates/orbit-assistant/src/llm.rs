//! Thin wrapper over the internal `llm.chat` intent.

use orbit_core::{
    ChatMessage, ChatRequest, ChatResponse, ErrorCode, IntentCtx, IntentInvoker, OrbitError,
    Result, Tier,
};
use serde::de::DeserializeOwned;
use std::sync::{Arc, OnceLock};

/// Late-bound invoker: the gate must exist before the agent's router (which takes the
/// gate), and the assistant needs the router. The agent sets it once at startup.
#[derive(Clone, Default)]
pub struct InvokerCell(Arc<OnceLock<Arc<dyn IntentInvoker>>>);

impl InvokerCell {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set(&self, inv: Arc<dyn IntentInvoker>) -> bool {
        self.0.set(inv).is_ok()
    }
    pub fn get(&self) -> Result<Arc<dyn IntentInvoker>> {
        self.0
            .get()
            .cloned()
            .ok_or_else(|| OrbitError::unavailable("assistant not wired to an intent invoker yet"))
    }
}

pub fn is_unavailable(e: &OrbitError) -> bool {
    e.code == ErrorCode::Unavailable
}

#[derive(Clone)]
pub struct Llm {
    invoker: InvokerCell,
}

/// A structured reply plus which tier/model produced it.
#[derive(Debug, Clone)]
pub struct JsonReply<T> {
    pub value: T,
    pub tier: Tier,
    pub raw: String,
    /// Model that answered (as reported by the adapter).
    pub model: String,
}

/// Optional extras of a model call.
#[derive(Debug, Clone, Default)]
pub struct Stream {
    /// Emit `llm.progress` under this id.
    pub stream_id: Option<String>,
    /// Use this model instead of the tier's.
    pub model: Option<String>,
}

impl Llm {
    pub fn new(invoker: InvokerCell) -> Self {
        Llm { invoker }
    }

    /// Plain chat. `Unavailable` means the tier has no online model (retry later).
    pub async fn chat(
        &self,
        tier: Tier,
        messages: Vec<ChatMessage>,
        json_schema: Option<serde_json::Value>,
        max_tokens: Option<u32>,
    ) -> Result<ChatResponse> {
        self.chat_streamed(tier, messages, json_schema, max_tokens, Stream::default())
            .await
    }

    /// [`Llm::chat`] with streaming and/or a forced model.
    pub async fn chat_streamed(
        &self,
        tier: Tier,
        messages: Vec<ChatMessage>,
        json_schema: Option<serde_json::Value>,
        max_tokens: Option<u32>,
        stream: Stream,
    ) -> Result<ChatResponse> {
        let Stream { stream_id, model } = stream;
        let req = ChatRequest {
            tier: Some(tier),
            messages,
            temperature: Some(if json_schema.is_some() { 0.1 } else { 0.3 }),
            max_tokens,
            json_schema,
            images: vec![],
            stream_id,
            model,
        };
        let out = self
            .invoker
            .get()?
            .invoke(IntentCtx::system(), "llm.chat", serde_json::to_value(&req)?)
            .await?;
        serde_json::from_value(out)
            .map_err(|e| OrbitError::internal(format!("bad llm.chat response: {e}")))
    }

    /// Structured output: `system` + `user`, reply must match `schema`.
    pub async fn chat_json<T: DeserializeOwned>(
        &self,
        tier: Tier,
        system: &str,
        user: &str,
        schema: &serde_json::Value,
    ) -> Result<T> {
        Ok(self
            .chat_json_messages(
                tier,
                vec![ChatMessage::system(system), ChatMessage::user(user)],
                schema,
            )
            .await?
            .value)
    }

    /// Structured output over a full transcript. One repair retry on invalid JSON.
    pub async fn chat_json_messages<T: DeserializeOwned>(
        &self,
        tier: Tier,
        messages: Vec<ChatMessage>,
        schema: &serde_json::Value,
    ) -> Result<JsonReply<T>> {
        self.chat_json_streamed(tier, messages, schema, Stream::default())
            .await
    }

    /// [`Llm::chat_json_messages`] with streaming and/or a forced model.
    pub async fn chat_json_streamed<T: DeserializeOwned>(
        &self,
        tier: Tier,
        mut messages: Vec<ChatMessage>,
        schema: &serde_json::Value,
        stream: Stream,
    ) -> Result<JsonReply<T>> {
        let mut last_err = String::new();
        for attempt in 0..2 {
            let resp = self
                .chat_streamed(
                    tier,
                    messages.clone(),
                    Some(schema.clone()),
                    Some(4096),
                    stream.clone(),
                )
                .await?;
            match parse_structured::<T>(&resp.content, schema) {
                Ok(value) => {
                    return Ok(JsonReply {
                        value,
                        tier,
                        raw: resp.content,
                        model: resp.model,
                    })
                }
                Err(err) => {
                    tracing::debug!(attempt, %err, "invalid structured reply");
                    last_err = err.clone();
                    messages.push(ChatMessage::assistant(crate::truncate_chars(
                        &resp.content,
                        4000,
                    )));
                    messages.push(ChatMessage::user(format!(
                        "Your previous reply was not valid: {err}\nReply again with only one JSON object that matches the required schema. No prose, no code fences."
                    )));
                }
            }
        }
        Err(OrbitError::internal(format!(
            "model returned invalid JSON twice: {last_err}"
        )))
    }
}

/// Extract the JSON object from a model reply (tolerates `<think>` blocks, code fences, prose).
pub fn extract_json(content: &str) -> Option<serde_json::Value> {
    let mut s = content.trim();
    if let Some(end) = s.rfind("</think>") {
        s = s[end + "</think>".len()..].trim();
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) {
        return Some(v);
    }
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str(&s[start..=end]).ok()
}

pub fn parse_structured<T: DeserializeOwned>(
    content: &str,
    schema: &serde_json::Value,
) -> std::result::Result<T, String> {
    let v = extract_json(content).ok_or_else(|| "reply is not a JSON object".to_string())?;
    validate_schema(schema, &v)?;
    serde_json::from_value(v).map_err(|e| format!("JSON does not have the expected shape: {e}"))
}

pub fn validate_schema(
    schema: &serde_json::Value,
    v: &serde_json::Value,
) -> std::result::Result<(), String> {
    let validator = match jsonschema::validator_for(schema) {
        Ok(x) => x,
        Err(e) => {
            tracing::warn!("invalid internal JSON schema: {e}");
            return Ok(());
        }
    };
    let errs: Vec<String> = validator
        .iter_errors(v)
        .take(5)
        .map(|e| format!("at '{}': {}", e.instance_path, e))
        .collect();
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extract() {
        assert_eq!(extract_json(r#"{"a":1}"#), Some(serde_json::json!({"a":1})));
        assert_eq!(
            extract_json("```json\n{\"a\":1}\n```"),
            Some(serde_json::json!({"a":1}))
        );
        assert_eq!(
            extract_json("<think>hmm {x}</think>\nSure: {\"a\": 2} done"),
            Some(serde_json::json!({"a":2}))
        );
        assert_eq!(extract_json("no json"), None);
    }
    #[test]
    fn schema_validation() {
        let schema = serde_json::json!({"type":"object","required":["match"],"properties":{"match":{"type":"boolean"}}});
        assert!(validate_schema(&schema, &serde_json::json!({"match": true})).is_ok());
        let e = validate_schema(&schema, &serde_json::json!({"match": "yes"})).unwrap_err();
        assert!(e.contains("match"), "{e}");
    }
}
