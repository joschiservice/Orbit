//! Ollama adapter: `ollama.*` intents plus the internal `llm.chat` / `llm.status` that
//! back Orbit's model tiers. A drop-in alternative to the [`crate::lmstudio`] adapter.
//!
//! Settings: `base_url` (default `http://127.0.0.1:11434`). Ollama's local API has no auth.
//!
//! HTTP endpoints used:
//! * `GET /api/tags` (downloaded models) + `GET /api/ps` (loaded models)
//! * `GET /api/version` for `ollama.status`
//! * `POST /api/chat` (native API, `stream: false`) for `llm.chat`
//! * `POST /api/generate {"model", "keep_alive": -1 | 0}` (no prompt) to load / unload
//!
//! Tier handling: a resident quick tier is sent with `keep_alive: -1` (stays loaded);
//! everything else with `keep_alive: "<work_idle_unload_secs>s"`. `options.num_ctx` is
//! always set from the tier's `context` because Ollama's default context is small.

use crate::common::{self, empty_input, intent, json_response, map_reqwest, parse_input};
use crate::lmstudio::strip_think;
use async_trait::async_trait;
use base64::Engine;
use orbit_core::{
    now_ms, Adapter, AdapterContext, AdapterFactory, ChatRequest, ChatResponse, ErrorCode, Glance,
    GlanceMetric, IntentCtx, IntentDef, OrbitError, Permission, Result, SearchHit, Tier,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const KIND: &str = "ollama";
const CHAT_TIMEOUT: Duration = Duration::from_secs(600);
const LOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// Upper bound for an image fetched from an http(s) URL for `llm.chat`.
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

pub struct OllamaFactory;

impl AdapterFactory for OllamaFactory {
    fn kind(&self) -> &str {
        KIND
    }
    fn build(&self, ctx: AdapterContext) -> anyhow::Result<Arc<dyn Adapter>> {
        Ok(Arc::new(OllamaAdapter::new(ctx)?))
    }
}

/// One model known to Ollama (normalized from `/api/tags` + `/api/ps`).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ModelInfo {
    /// Ollama model name, `name:tag`.
    pub id: String,
    /// "llm" | "vlm" | "embeddings" (best effort from name/family)
    #[serde(rename = "type")]
    pub kind: String,
    pub family: String,
    pub parameter_size: String,
    pub quantization: String,
    pub size_bytes: u64,
    /// "loaded" | "not-loaded"
    pub state: String,
    pub loaded: bool,
    /// Context length of the loaded instance (from `/api/ps`, when reported).
    pub context_length: Option<u64>,
}

/// How long Ollama keeps a model loaded after a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepAlive {
    /// Never unload (`-1`).
    Forever,
    /// Unload after this many idle seconds (`"<n>s"`).
    Secs(u64),
    /// Ollama's server default (field omitted).
    Default,
}

impl KeepAlive {
    fn to_json(self) -> Option<Value> {
        match self {
            KeepAlive::Forever => Some(json!(-1)),
            KeepAlive::Secs(s) => Some(json!(format!("{s}s"))),
            KeepAlive::Default => None,
        }
    }
}

pub struct OllamaAdapter {
    ctx: AdapterContext,
    base: String,
    http: reqwest::Client,
    chat_http: reqwest::Client,
}

impl OllamaAdapter {
    pub fn new(ctx: AdapterContext) -> anyhow::Result<Self> {
        let s = &ctx.config.settings;
        let base = common::base_url(
            &common::settings_str(s, "base_url").unwrap_or_else(|| "http://127.0.0.1:11434".into()),
            "ollama",
        )?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()?;
        let chat_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(CHAT_TIMEOUT)
            .build()?;
        Ok(OllamaAdapter {
            base,
            http,
            chat_http,
            ctx,
        })
    }

    fn service_name(&self) -> String {
        if let Some(s) = &self.ctx.service {
            return s.name.clone();
        }
        if !self.ctx.config.service.is_empty() {
            return self.ctx.config.service.clone();
        }
        self.ctx.id.clone()
    }

    fn req(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        path: &str,
    ) -> reqwest::RequestBuilder {
        client
            .request(method, format!("{}{}", self.base, path))
            .header("Accept", "application/json")
    }

    async fn get_json(&self, path: &str) -> Result<Value> {
        let resp = self
            .req(&self.http, reqwest::Method::GET, path)
            .send()
            .await
            .map_err(|e| map_reqwest("ollama", e))?;
        json_response("ollama", resp).await
    }

    /// All downloaded models with load state.
    pub async fn models(&self) -> Result<Vec<ModelInfo>> {
        let (tags, ps) = tokio::join!(self.get_json("/api/tags"), self.get_json("/api/ps"));
        let tags = tags?;
        let ps = match ps {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "ollama: /api/ps failed; treating all models as not loaded");
                Value::Null
            }
        };
        Ok(parse_models(&tags, &ps))
    }

    async fn version(&self) -> Option<String> {
        let v = self.get_json("/api/version").await.ok()?;
        v.get("version")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }

    fn tier_model(&self, tier: Tier) -> String {
        let cfg = (self.ctx.config_snapshot)();
        match tier {
            Tier::Quick => cfg.models.quick.model.clone(),
            Tier::Work => cfg.models.work.model.clone(),
        }
    }

    /// `keep_alive` and `num_ctx` for a tier, from the current config.
    fn tier_params(&self, tier: Tier) -> (KeepAlive, u32) {
        let cfg = (self.ctx.config_snapshot)();
        let tc = match tier {
            Tier::Quick => &cfg.models.quick,
            Tier::Work => &cfg.models.work,
        };
        let keep_alive = if tier == Tier::Quick && tc.resident {
            KeepAlive::Forever
        } else if cfg.models.work_idle_unload_secs > 0 {
            KeepAlive::Secs(cfg.models.work_idle_unload_secs)
        } else {
            // `keep_alive: 0` would unload right after the reply; use Ollama's default.
            KeepAlive::Default
        };
        (keep_alive, tc.context)
    }

    async fn generate_keep_alive(&self, model: &str, keep_alive: Value) -> Result<Value> {
        let resp = self
            .req(&self.chat_http, reqwest::Method::POST, "/api/generate")
            .timeout(LOAD_TIMEOUT)
            .json(&json!({"model": model, "keep_alive": keep_alive}))
            .send()
            .await
            .map_err(|e| map_reqwest("ollama", e))?;
        json_response("ollama", resp).await
    }

    /// Explicitly load a model (`keep_alive: -1`: stays loaded until unloaded).
    pub async fn load(&self, model: &str) -> Result<Value> {
        let start = Instant::now();
        self.generate_keep_alive(model, json!(-1)).await?;
        tracing::info!(model, "ollama: loaded model");
        Ok(
            json!({"model": model, "loaded": true, "via": "http", "load_ms": start.elapsed().as_millis() as u64}),
        )
    }

    pub async fn unload(&self, model: &str) -> Result<Value> {
        self.generate_keep_alive(model, json!(0)).await?;
        tracing::info!(model, "ollama: unloaded model");
        Ok(json!({"model": model, "unloaded": true, "via": "http"}))
    }

    /// Per-tier status: `{available, model, loaded}`.
    fn tier_status(&self, models: Option<&[ModelInfo]>) -> Value {
        let mut out = serde_json::Map::new();
        for (name, tier) in [("quick", Tier::Quick), ("work", Tier::Work)] {
            let model = self.tier_model(tier);
            let found = models.and_then(|m| find_model(m, &model));
            out.insert(
                name.into(),
                json!({
                    "available": found.is_some(),
                    "model": model,
                    "loaded": found.map(|f| f.loaded).unwrap_or(false),
                }),
            );
        }
        Value::Object(out)
    }

    /// Turn `ChatRequest.images` (data URLs or http(s) URLs) into raw base64 for Ollama.
    async fn images_base64(&self, images: &[String]) -> Result<Vec<String>> {
        let mut out = Vec::with_capacity(images.len());
        for img in images {
            if let Some(b64) = data_url_base64(img) {
                out.push(b64.to_string());
                continue;
            }
            let resp = self
                .http
                .get(img)
                .send()
                .await
                .map_err(|e| map_reqwest("ollama: image fetch", e))?;
            let status = resp.status();
            if !status.is_success() {
                return Err(OrbitError::invalid(format!(
                    "llm.chat: image {img} returned HTTP {status}"
                )));
            }
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| map_reqwest("ollama: image fetch", e))?;
            if bytes.len() > MAX_IMAGE_BYTES {
                return Err(OrbitError::invalid(format!(
                    "llm.chat: image {img} is larger than {MAX_IMAGE_BYTES} bytes"
                )));
            }
            out.push(base64::engine::general_purpose::STANDARD.encode(&bytes));
        }
        Ok(out)
    }

    /// `llm.embed` through `/api/embed` with the configured embedding model.
    pub async fn embed(&self, req: orbit_core::EmbedRequest) -> Result<orbit_core::EmbedResponse> {
        let wanted = (self.ctx.config_snapshot)()
            .models
            .embed_model()
            .to_string();
        let models = self.models().await.map_err(|e| {
            if e.code == ErrorCode::Unavailable {
                e
            } else {
                OrbitError::unavailable(format!("llm.embed: {}", e.message))
            }
        })?;
        let info = common::find_embedding_model(
            &models,
            &wanted,
            |m| m.id.as_str(),
            |m| m.kind == "embeddings" || m.id.contains("embed"),
        )
        .cloned()
        .ok_or_else(|| {
            OrbitError::unavailable(format!(
                "llm.embed: embedding model {wanted} is not pulled in Ollama"
            ))
        })?;
        let input: Vec<String> = req
            .texts
            .iter()
            .map(|t| orbit_core::embed_input(&info.id, &req.kind, t))
            .collect();
        let (keep_alive, _) = self.tier_params(Tier::Work);
        let mut body = json!({"model": info.id, "input": input});
        if let Some(k) = keep_alive.to_json() {
            body["keep_alive"] = k;
        }
        let resp = self
            .req(&self.chat_http, reqwest::Method::POST, "/api/embed")
            .json(&body)
            .send()
            .await
            .map_err(|e| map_reqwest("ollama", e))?;
        let v = json_response("ollama", resp).await?;
        let vectors: Vec<Vec<f32>> = v["embeddings"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|e| {
                        e.as_array()
                            .map(|x| {
                                x.iter()
                                    .filter_map(|f| f.as_f64())
                                    .map(|f| f as f32)
                                    .collect()
                            })
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default();
        if vectors.len() != req.texts.len() || vectors.iter().any(|x: &Vec<f32>| x.is_empty()) {
            return Err(OrbitError::internal(format!(
                "ollama: {} embeddings for {} texts",
                vectors.len(),
                req.texts.len()
            )));
        }
        Ok(orbit_core::EmbedResponse {
            dims: vectors[0].len(),
            model: info.id,
            vectors,
        })
    }

    pub async fn chat(&self, req: ChatRequest) -> Result<ChatResponse> {
        validate_chat(&req)?;
        let tier = req.tier.unwrap_or(Tier::Quick);
        let (configured, forced) = common::chat_model(&req, || self.tier_model(tier));
        if configured.trim().is_empty() {
            return Err(OrbitError::unavailable(format!(
                "llm.chat: no model configured for tier {tier:?}"
            )));
        }
        let models = self.models().await.map_err(|e| {
            if e.code == ErrorCode::Unavailable {
                e
            } else {
                OrbitError::unavailable(format!("llm.chat: {}", e.message))
            }
        })?;
        let info = match find_model(&models, &configured) {
            Some(m) => m.clone(),
            None if forced => {
                return Err(OrbitError::invalid(format!(
                    "model {configured} is not downloaded in Ollama"
                )))
            }
            None => {
                return Err(OrbitError::unavailable(format!(
                    "llm.chat: model {configured} ({tier:?} tier) is not downloaded in Ollama"
                )))
            }
        };
        // A forced model other than the quick tier's is kept like the work tier.
        let param_tier = match forced {
            true if find_model(&models, &self.tier_model(Tier::Quick))
                .is_some_and(|q| q.id == info.id) =>
            {
                Tier::Quick
            }
            true => Tier::Work,
            false => tier,
        };
        let (keep_alive, num_ctx) = self.tier_params(param_tier);
        let images = self.images_base64(&req.images).await?;
        let body = build_chat_body(&req, &info.id, keep_alive, num_ctx, &images)?;
        let start = Instant::now();
        let resp = self
            .req(&self.chat_http, reqwest::Method::POST, "/api/chat")
            .json(&body)
            .send()
            .await
            .map_err(|e| map_reqwest("ollama", e))?;
        let v = json_response("ollama", resp)
            .await
            .map_err(|e| match e.code {
                ErrorCode::NotFound => OrbitError::unavailable(e.message),
                _ => e,
            })?;
        let duration_ms = start.elapsed().as_millis() as u64;
        let msg = v
            .get("message")
            .ok_or_else(|| OrbitError::internal("ollama: response has no message"))?;
        // `message.thinking` (separate reasoning) is deliberately ignored.
        let content = msg
            .get("content")
            .and_then(|c| c.as_str())
            .unwrap_or_default();
        let out = ChatResponse {
            content: strip_think(content),
            model: v
                .get("model")
                .and_then(|m| m.as_str())
                .unwrap_or(&info.id)
                .to_string(),
            tier: Some(tier),
            prompt_tokens: v
                .get("prompt_eval_count")
                .and_then(|t| t.as_u64())
                .unwrap_or(0) as u32,
            completion_tokens: v.get("eval_count").and_then(|t| t.as_u64()).unwrap_or(0) as u32,
            duration_ms,
        };
        tracing::info!(
            model = %out.model, ?tier, duration_ms, prompt_tokens = out.prompt_tokens,
            completion_tokens = out.completion_tokens, "llm.chat"
        );
        Ok(out)
    }

    async fn status(&self) -> Value {
        match self.models().await {
            Ok(models) => {
                let loaded: Vec<&str> = models
                    .iter()
                    .filter(|m| m.loaded)
                    .map(|m| m.id.as_str())
                    .collect();
                let tiers = self.tier_status(Some(&models));
                let mut v = json!({"reachable": true, "loaded": loaded, "tiers": tiers});
                if let Some(ver) = self.version().await {
                    v["version"] = json!(ver);
                }
                v
            }
            Err(e) => {
                let tiers = self.tier_status(None);
                json!({"reachable": false, "error": e.message, "loaded": [], "tiers": tiers})
            }
        }
    }

    fn defs(&self) -> Vec<IntentDef> {
        let a = &self.ctx.id;
        let n = &self.ctx.node_name;
        let tier_state = json!({
            "type": "object",
            "properties": {
                "available": {"type": "boolean", "description": "Server reachable and model downloaded"},
                "model": {"type": "string"},
                "loaded": {"type": "boolean"},
            },
            "required": ["available", "model", "loaded"],
        });
        let tiers = json!({
            "type": "object",
            "properties": {"quick": tier_state, "work": tier_state},
            "required": ["quick", "work"],
        });
        let model_input = json!({
            "type": "object",
            "properties": {"model": {"type": "string", "minLength": 1, "description": "Ollama model name (name:tag)"}},
            "required": ["model"],
            "additionalProperties": false,
        });
        vec![
            intent(
                "ollama.status",
                "Ollama status",
                "Whether Ollama is reachable, which models are loaded and the state of the quick/work tiers.",
                Permission::Read,
                empty_input(),
                json!({
                    "type": "object",
                    "properties": {
                        "reachable": {"type": "boolean"},
                        "error": {"type": "string"},
                        "version": {"type": "string"},
                        "loaded": {"type": "array", "items": {"type": "string"}},
                        "tiers": tiers,
                    },
                    "required": ["reachable", "loaded", "tiers"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "ollama.list_models",
                "List models",
                "Models downloaded in Ollama with their type, size and load state.",
                Permission::Read,
                empty_input(),
                json!({
                    "type": "object",
                    "properties": {
                        "models": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": {"type": "string"},
                                    "type": {"type": "string", "examples": ["llm", "vlm", "embeddings"]},
                                    "family": {"type": "string"},
                                    "parameter_size": {"type": "string"},
                                    "quantization": {"type": "string"},
                                    "size_bytes": {"type": "integer", "minimum": 0},
                                    "state": {"type": "string", "enum": ["loaded", "not-loaded"]},
                                    "loaded": {"type": "boolean"},
                                    "context_length": {"type": ["integer", "null"]},
                                },
                                "required": ["id", "type", "state", "loaded"],
                            },
                        },
                    },
                    "required": ["models"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "ollama.load_model",
                "Load model",
                "Load a model into memory (stays loaded until unloaded).",
                Permission::Write,
                model_input.clone(),
                json!({
                    "type": "object",
                    "properties": {
                        "model": {"type": "string"},
                        "loaded": {"const": true},
                        "via": {"const": "http"},
                        "load_ms": {"type": "integer", "minimum": 0},
                    },
                    "required": ["model", "loaded", "via"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "ollama.unload_model",
                "Unload model",
                "Unload a loaded model to free memory.",
                Permission::Write,
                model_input,
                json!({
                    "type": "object",
                    "properties": {
                        "model": {"type": "string"},
                        "unloaded": {"const": true},
                        "via": {"const": "http"},
                    },
                    "required": ["model", "unloaded", "via"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "llm.chat",
                "LLM chat",
                "Chat completion on a model tier (quick = resident, work = loaded on demand and unloaded after idle).",
                Permission::Read,
                json!({
                    "type": "object",
                    "properties": {
                        "tier": {"enum": ["quick", "work", null], "default": "quick"},
                        "messages": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "role": {"enum": ["system", "user", "assistant"]},
                                    "content": {"type": "string"},
                                },
                                "required": ["role", "content"],
                            },
                        },
                        "temperature": {"type": ["number", "null"], "minimum": 0, "maximum": 2},
                        "max_tokens": {"type": ["integer", "null"], "minimum": 1},
                        "json_schema": {"type": ["object", "null"], "description": "JSON Schema for structured output"},
                        "images": {"type": "array", "items": {"type": "string", "pattern": "^(data:image/|https?://)"}, "description": "Image data URLs attached to the last user message"},
                        "model": {"type": ["string", "null"], "description": "Use this model instead of the tier's"},
                    },
                    "required": ["messages"],
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "content": {"type": "string", "description": "Assistant reply with <think> blocks removed"},
                        "model": {"type": "string"},
                        "tier": {"enum": ["quick", "work", null]},
                        "prompt_tokens": {"type": "integer", "minimum": 0},
                        "completion_tokens": {"type": "integer", "minimum": 0},
                        "duration_ms": {"type": "integer", "minimum": 0},
                    },
                    "required": ["content", "model", "tier", "prompt_tokens", "completion_tokens", "duration_ms"],
                }),
                a,
                n,
                true,
            ),
            common::llm_models_def(a, n),
            common::llm_embed_def(a, n),
            intent(
                "llm.status",
                "LLM tier status",
                "Availability of the quick and work model tiers on this node.",
                Permission::Read,
                empty_input(),
                tiers,
                a,
                n,
                true,
            ),
        ]
    }
}

/// Best-effort model type from name and families.
fn model_kind(name: &str, families: &[String]) -> &'static str {
    let name = name.to_ascii_lowercase();
    let fam = |needle: &str| {
        families
            .iter()
            .any(|f| f.to_ascii_lowercase().contains(needle))
    };
    if name.contains("embed") || fam("bert") || fam("embed") {
        "embeddings"
    } else if fam("clip")
        || fam("mllama")
        || [
            "llava",
            "vision",
            "-vl",
            "vl:",
            "minicpm-v",
            "moondream",
            "bakllava",
        ]
        .iter()
        .any(|k| name.contains(k))
    {
        "vlm"
    } else {
        "llm"
    }
}

/// Normalize `/api/tags` (+ `/api/ps` for load state) into [`ModelInfo`]s.
pub fn parse_models(tags: &Value, ps: &Value) -> Vec<ModelInfo> {
    let name_of = |m: &Value| {
        m.get("name")
            .or_else(|| m.get("model"))
            .and_then(|n| n.as_str())
            .map(str::to_string)
    };
    let loaded: Vec<(String, Option<u64>)> = ps
        .get("models")
        .and_then(|m| m.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    Some((
                        name_of(m)?,
                        m.get("context_length").and_then(|c| c.as_u64()),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    tags.get("models")
        .and_then(|d| d.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let id = name_of(m)?;
                    let d = m.get("details").cloned().unwrap_or(Value::Null);
                    let ds = |k: &str| {
                        d.get(k)
                            .and_then(|x| x.as_str())
                            .unwrap_or_default()
                            .to_string()
                    };
                    let mut families: Vec<String> = d
                        .get("families")
                        .and_then(|f| f.as_array())
                        .map(|f| {
                            f.iter()
                                .filter_map(|x| x.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    families.push(ds("family"));
                    let key = normalize_name(&id);
                    let ps_entry = loaded.iter().find(|(n, _)| normalize_name(n) == key);
                    let is_loaded = ps_entry.is_some();
                    Some(ModelInfo {
                        kind: model_kind(&id, &families).into(),
                        family: ds("family"),
                        parameter_size: ds("parameter_size"),
                        quantization: ds("quantization_level"),
                        size_bytes: m.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                        state: if is_loaded {
                            "loaded".into()
                        } else {
                            "not-loaded".into()
                        },
                        loaded: is_loaded,
                        context_length: ps_entry.and_then(|(_, c)| *c),
                        id,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Lowercase and add the implicit `:latest` tag (`qwen3` -> `qwen3:latest`). The tag
/// separator is a `:` after the last `/` (a registry host may carry a port).
pub fn normalize_name(name: &str) -> String {
    let n = name.trim().to_ascii_lowercase();
    let last = n.rsplit('/').next().unwrap_or(&n);
    if last.contains(':') {
        n
    } else {
        format!("{n}:latest")
    }
}

/// Match a configured model name against Ollama names: exact first, then
/// case-insensitive with `:latest` normalization (`Qwen3` ~ `qwen3:latest`).
pub fn find_model<'a>(models: &'a [ModelInfo], wanted: &str) -> Option<&'a ModelInfo> {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return None;
    }
    if let Some(m) = models.iter().find(|m| m.id == wanted) {
        return Some(m);
    }
    let w = normalize_name(wanted);
    models.iter().find(|m| normalize_name(&m.id) == w)
}

/// The base64 payload of a `data:...;base64,` URL.
fn data_url_base64(s: &str) -> Option<&str> {
    let rest = s.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    meta.ends_with(";base64").then_some(data)
}

fn validate_chat(req: &ChatRequest) -> Result<()> {
    if req.messages.is_empty() {
        return Err(OrbitError::invalid("llm.chat: messages must not be empty"));
    }
    for m in &req.messages {
        if !matches!(m.role.as_str(), "system" | "user" | "assistant") {
            return Err(OrbitError::invalid(format!(
                "llm.chat: invalid role {:?}",
                m.role
            )));
        }
    }
    if let Some(t) = req.temperature {
        if !(0.0..=2.0).contains(&t) {
            return Err(OrbitError::invalid(
                "llm.chat: temperature must be within 0..2",
            ));
        }
    }
    if req.max_tokens == Some(0) {
        return Err(OrbitError::invalid("llm.chat: max_tokens must be >= 1"));
    }
    if let Some(s) = &req.json_schema {
        if !s.is_object() {
            return Err(OrbitError::invalid(
                "llm.chat: json_schema must be an object",
            ));
        }
    }
    for i in &req.images {
        if i.starts_with("data:") {
            if !i.starts_with("data:image/") || data_url_base64(i).is_none() {
                return Err(OrbitError::invalid(
                    "llm.chat: image data URLs must be data:image/...;base64,...",
                ));
            }
        } else if !(i.starts_with("http://") || i.starts_with("https://")) {
            return Err(OrbitError::invalid(
                "llm.chat: images must be data:image/... or http(s) URLs",
            ));
        }
    }
    if !req.images.is_empty() && !req.messages.iter().any(|m| m.role == "user") {
        return Err(OrbitError::invalid("llm.chat: images need a user message"));
    }
    Ok(())
}

/// Build the native `/api/chat` request body. `images` are raw base64 (no data-URL
/// prefix) and go on the last user message.
pub fn build_chat_body(
    req: &ChatRequest,
    model: &str,
    keep_alive: KeepAlive,
    num_ctx: u32,
    images: &[String],
) -> Result<Value> {
    validate_chat(req)?;
    let last_user = req.messages.iter().rposition(|m| m.role == "user");
    let messages: Vec<Value> = req
        .messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if Some(i) == last_user && !images.is_empty() {
                json!({"role": m.role, "content": m.content, "images": images})
            } else {
                json!({"role": m.role, "content": m.content})
            }
        })
        .collect();
    let mut options = serde_json::Map::new();
    if num_ctx > 0 {
        options.insert("num_ctx".into(), json!(num_ctx));
    }
    if let Some(t) = req.temperature {
        options.insert("temperature".into(), json!(t));
    }
    if let Some(t) = req.max_tokens {
        options.insert("num_predict".into(), json!(t));
    }
    let mut body = json!({"model": model, "messages": messages, "stream": false});
    if !options.is_empty() {
        body["options"] = Value::Object(options);
    }
    if let Some(schema) = &req.json_schema {
        body["format"] = schema.clone();
    }
    if let Some(k) = keep_alive.to_json() {
        body["keep_alive"] = k;
    }
    Ok(body)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelIn {
    model: String,
}

fn model_input(intent: &str, input: Value) -> Result<String> {
    let i: ModelIn = parse_input(intent, input)?;
    let m = i.model.trim().to_string();
    if m.is_empty() {
        return Err(OrbitError::invalid(format!(
            "{intent}: model must not be empty"
        )));
    }
    Ok(m)
}

#[async_trait]
impl Adapter for OllamaAdapter {
    fn id(&self) -> &str {
        &self.ctx.id
    }
    fn kind(&self) -> &str {
        KIND
    }
    fn intents(&self) -> Vec<IntentDef> {
        self.defs()
    }

    async fn invoke(&self, _ctx: &IntentCtx, intent: &str, input: Value) -> Result<Value> {
        match intent {
            "ollama.status" => Ok(self.status().await),
            "ollama.list_models" => {
                let models = self.models().await?;
                Ok(json!({"models": models}))
            }
            "ollama.load_model" => {
                let m = model_input(intent, input)?;
                self.load(&m).await
            }
            "ollama.unload_model" => {
                let m = model_input(intent, input)?;
                self.unload(&m).await
            }
            "llm.chat" => {
                let input = if input.is_null() { json!({}) } else { input };
                let req: ChatRequest = serde_json::from_value(input)
                    .map_err(|e| OrbitError::invalid(format!("llm.chat: invalid input: {e}")))?;
                Ok(serde_json::to_value(self.chat(req).await?)?)
            }
            "llm.status" => {
                let models = self.models().await.ok();
                Ok(self.tier_status(models.as_deref()))
            }
            "llm.embed" => Ok(serde_json::to_value(
                self.embed(common::embed_request(input)?).await?,
            )?),
            "llm.models" => {
                let models: Vec<orbit_core::LlmModel> = self
                    .models()
                    .await?
                    .into_iter()
                    .filter(|m| m.kind != "embeddings")
                    .map(|m| orbit_core::LlmModel {
                        title: m.id.clone(),
                        vision: m.kind == "vlm",
                        loaded: m.loaded,
                        size_bytes: m.size_bytes,
                        id: m.id,
                    })
                    .collect();
                Ok(json!({"models": models}))
            }
            _ => Err(OrbitError::not_found(format!(
                "ollama: unknown intent {intent}"
            ))),
        }
    }

    async fn glance(&self) -> Option<Glance> {
        let mut g = Glance {
            service: self.service_name(),
            adapter: self.ctx.id.clone(),
            title: "Ollama".into(),
            updated_ms: now_ms(),
            ..Default::default()
        };
        match self.models().await {
            Err(e) => {
                g.level = "error".into();
                g.summary = format!("unreachable: {}", e.message);
            }
            Ok(models) => {
                let loaded: Vec<&ModelInfo> = models.iter().filter(|m| m.loaded).collect();
                let tiers = self.tier_status(Some(&models));
                let quick_ok = tiers["quick"]["available"].as_bool().unwrap_or(false);
                g.level = if quick_ok { "ok".into() } else { "warn".into() };
                g.summary = if loaded.is_empty() {
                    format!("no models loaded · {} downloaded", models.len())
                } else {
                    format!(
                        "{} loaded: {}",
                        loaded.len(),
                        loaded
                            .iter()
                            .map(|m| m.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                g.metrics.push(GlanceMetric {
                    label: "Loaded".into(),
                    value: loaded.len().to_string(),
                });
                g.metrics.push(GlanceMetric {
                    label: "Downloaded".into(),
                    value: models.len().to_string(),
                });
                for t in ["quick", "work"] {
                    let st = &tiers[t];
                    let state = if !st["available"].as_bool().unwrap_or(false) {
                        "missing"
                    } else if st["loaded"].as_bool().unwrap_or(false) {
                        "loaded"
                    } else {
                        "idle"
                    };
                    g.metrics.push(GlanceMetric {
                        label: format!("{} tier", if t == "quick" { "Quick" } else { "Work" }),
                        value: format!("{} ({state})", st["model"].as_str().unwrap_or_default()),
                    });
                }
            }
        }
        Some(g)
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let q = query.trim().to_lowercase();
        if q.is_empty() || limit == 0 {
            return Ok(vec![]);
        }
        let models = match self.models().await {
            Ok(m) => m,
            Err(e) if e.code == ErrorCode::Unavailable => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        Ok(models
            .iter()
            .filter(|m| m.id.to_lowercase().contains(&q))
            .take(limit)
            .map(|m| {
                let mut snippet = format!("{} · {}", m.kind, m.state);
                for extra in [&m.parameter_size, &m.quantization] {
                    if !extra.is_empty() {
                        snippet.push_str(&format!(" · {extra}"));
                    }
                }
                let id_l = m.id.to_lowercase();
                SearchHit {
                    id: format!("ollama:{}:{}", self.ctx.id, m.id),
                    title: m.id.clone(),
                    snippet,
                    kind: "model".into(),
                    service: self.service_name(),
                    node: self.ctx.node_name.clone(),
                    url: String::new(),
                    score: if id_l == q || normalize_name(&id_l) == normalize_name(&q) {
                        1.0
                    } else {
                        0.6
                    },
                    open_intent: if m.loaded {
                        "ollama.status".into()
                    } else {
                        "ollama.load_model".into()
                    },
                    open_input: if m.loaded {
                        json!({})
                    } else {
                        json!({"model": m.id})
                    },
                }
            })
            .collect())
    }
}

#[cfg(test)]
mod tests;
