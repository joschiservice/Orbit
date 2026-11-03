//! LM Studio adapter: `lmstudio.*` intents plus the internal `llm.chat` / `llm.status`
//! that back Orbit's model tiers.
//!
//! Settings: `base_url` (default `http://127.0.0.1:1234`), `api_token_secret` (optional
//! secret name for LM Studio's API auth; sent as a bearer token), `lms_path` (optional
//! path of the `lms` CLI, used only when the HTTP load/unload endpoints are missing).
//!
//! HTTP endpoints used:
//! * `GET /api/v0/models` (fallback `GET /api/v1/models`) for downloaded/loaded models
//! * `POST /v1/chat/completions` (OpenAI-compatible) for `llm.chat`
//! * `POST /api/v1/models/load` / `POST /api/v1/models/unload` (LM Studio 0.4+); on 404/405
//!   it falls back to `lms load <key> --yes --identifier <key>` / `lms unload <key>`.

use crate::common::{self, empty_input, intent, json_response, map_reqwest, parse_input};
use async_trait::async_trait;
use orbit_core::{
    now_ms, Adapter, AdapterContext, AdapterFactory, ChatRequest, ChatResponse, ErrorCode, Glance,
    GlanceMetric, IntentCtx, IntentDef, OrbitError, Permission, Result, SearchHit, Tier,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const KIND: &str = "lmstudio";
const CHAT_TIMEOUT: Duration = Duration::from_secs(600);
const LOAD_TIMEOUT: Duration = Duration::from_secs(600);

pub struct LmStudioFactory;

impl AdapterFactory for LmStudioFactory {
    fn kind(&self) -> &str {
        KIND
    }
    fn build(&self, ctx: AdapterContext) -> anyhow::Result<Arc<dyn Adapter>> {
        Ok(Arc::new(LmStudioAdapter::new(ctx)?))
    }
}

/// One model known to LM Studio (normalized from /api/v0 or /api/v1).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ModelInfo {
    pub id: String,
    /// "llm" | "vlm" | "embeddings"
    #[serde(rename = "type")]
    pub kind: String,
    pub publisher: String,
    pub arch: String,
    pub quantization: String,
    /// "loaded" | "not-loaded"
    pub state: String,
    pub loaded: bool,
    pub max_context_length: Option<u64>,
}

pub struct LmStudioAdapter {
    ctx: AdapterContext,
    base: String,
    token_secret: Option<String>,
    lms_path: Option<String>,
    http: reqwest::Client,
    chat_http: reqwest::Client,
}

impl LmStudioAdapter {
    pub fn new(ctx: AdapterContext) -> anyhow::Result<Self> {
        let s = &ctx.config.settings;
        let base = common::base_url(
            &common::settings_str(s, "base_url").unwrap_or_else(|| "http://127.0.0.1:1234".into()),
            "lmstudio",
        )?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()?;
        let chat_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(CHAT_TIMEOUT)
            .build()?;
        Ok(LmStudioAdapter {
            base,
            token_secret: common::settings_str(s, "api_token_secret"),
            lms_path: common::settings_str(s, "lms_path"),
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
        let mut r = client
            .request(method, format!("{}{}", self.base, path))
            .header("Accept", "application/json");
        if let Some(t) = self
            .token_secret
            .as_ref()
            .and_then(|n| self.ctx.secrets.get_or_env(n))
        {
            r = r.bearer_auth(t);
        }
        r
    }

    /// All downloaded models with load state.
    pub async fn models(&self) -> Result<Vec<ModelInfo>> {
        let resp = self
            .req(&self.http, reqwest::Method::GET, "/api/v0/models")
            .send()
            .await
            .map_err(|e| map_reqwest("lmstudio", e))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            let resp = self
                .req(&self.http, reqwest::Method::GET, "/api/v1/models")
                .send()
                .await
                .map_err(|e| map_reqwest("lmstudio", e))?;
            let v = json_response("lmstudio", resp).await?;
            return Ok(parse_models_v1(&v));
        }
        let v = json_response("lmstudio", resp).await?;
        Ok(parse_models_v0(&v))
    }

    fn tier_model(&self, tier: Tier) -> String {
        let cfg = (self.ctx.config_snapshot)();
        match tier {
            Tier::Quick => cfg.models.quick.model.clone(),
            Tier::Work => cfg.models.work.model.clone(),
        }
    }

    fn lms_bin(&self) -> String {
        if let Some(p) = &self.lms_path {
            return p.clone();
        }
        if let Some(home) = std::env::var_os("HOME") {
            let p = std::path::Path::new(&home).join(".lmstudio/bin/lms");
            if p.exists() {
                return p.to_string_lossy().into_owned();
            }
        }
        "lms".into()
    }

    async fn lms(&self, args: &[&str]) -> Result<String> {
        let bin = self.lms_bin();
        let fut = tokio::process::Command::new(&bin)
            .args(args)
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(LOAD_TIMEOUT, fut)
            .await
            .map_err(|_| OrbitError::unavailable("lmstudio: lms CLI timed out"))?
            .map_err(|e| OrbitError::unavailable(format!("lmstudio: cannot run {bin}: {e}")))?;
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(OrbitError::unavailable(format!(
                "lmstudio: lms {} failed: {}",
                args.join(" "),
                common::truncate_chars(format!("{stderr} {stdout}").trim(), 400)
            )));
        }
        Ok(stdout)
    }

    /// Explicitly load a model (no TTL: stays loaded until unloaded).
    pub async fn load(&self, model: &str) -> Result<Value> {
        let start = Instant::now();
        let body = json!({"model": model});
        let resp = self
            .req(
                &self.chat_http,
                reqwest::Method::POST,
                "/api/v1/models/load",
            )
            .json(&body)
            .send()
            .await
            .map_err(|e| map_reqwest("lmstudio", e))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
        {
            let text = resp.text().await.unwrap_or_default();
            // A 404 that names the model means the model is missing, not the endpoint.
            if text.contains(model) && text.to_lowercase().contains("not found") {
                return Err(OrbitError::not_found(format!(
                    "lmstudio: model {model} not found"
                )));
            }
            self.lms(&["load", model, "--yes", "--identifier", model])
                .await?;
            return Ok(
                json!({"model": model, "loaded": true, "via": "cli", "load_ms": start.elapsed().as_millis() as u64}),
            );
        }
        let v = json_response("lmstudio", resp).await?;
        let instance = v
            .get("instance_id")
            .and_then(|i| i.as_str())
            .unwrap_or(model)
            .to_string();
        tracing::info!(model, instance, "lmstudio: loaded model");
        Ok(
            json!({"model": model, "instance_id": instance, "loaded": true, "via": "http", "load_ms": start.elapsed().as_millis() as u64}),
        )
    }

    pub async fn unload(&self, model: &str) -> Result<Value> {
        let body = json!({"instance_id": model});
        let resp = self
            .req(&self.http, reqwest::Method::POST, "/api/v1/models/unload")
            .json(&body)
            .send()
            .await
            .map_err(|e| map_reqwest("lmstudio", e))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
        {
            let text = resp.text().await.unwrap_or_default();
            if text.contains(model) {
                return Err(OrbitError::not_found(format!(
                    "lmstudio: model {model} is not loaded"
                )));
            }
            self.lms(&["unload", model]).await?;
            return Ok(json!({"model": model, "unloaded": true, "via": "cli"}));
        }
        json_response("lmstudio", resp).await?;
        tracing::info!(model, "lmstudio: unloaded model");
        Ok(json!({"model": model, "unloaded": true, "via": "http"}))
    }

    /// Per-tier status: `{available, model, loaded}` (+ resolved `id` when found).
    async fn tier_status(&self, models: Option<&[ModelInfo]>) -> Value {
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
            // A model the user picked that is gone won't come back by waiting.
            None if forced => {
                return Err(OrbitError::invalid(format!(
                    "model {configured} is not downloaded in LM Studio"
                )))
            }
            None => {
                return Err(OrbitError::unavailable(format!(
                    "llm.chat: model {configured} ({tier:?} tier) is not downloaded in LM Studio"
                )))
            }
        };
        // The quick tier's model stays loaded; anything else unloads after the idle time.
        let resident = match forced {
            false => tier == Tier::Quick,
            true => {
                find_model(&models, &self.tier_model(Tier::Quick)).is_some_and(|q| q.id == info.id)
            }
        };
        let progress = req.stream_id.as_deref().map(|id| {
            common::Progress::new(self.ctx.events.clone(), &self.ctx.node_name, id, &info.id)
        });
        if let Some(p) = &progress {
            p.set_stage(if info.loaded { "reading" } else { "loading" });
        }
        let cfg = (self.ctx.config_snapshot)();
        let ttl = if resident {
            // Resident: load explicitly (explicit loads have no idle TTL).
            if !info.loaded {
                if let Err(e) = self.load(&info.id).await {
                    tracing::warn!(model = %info.id, error = %e, "lmstudio: explicit load of quick tier failed; relying on JIT");
                }
            }
            None
        } else {
            Some(cfg.models.work_idle_unload_secs).filter(|t| *t > 0)
        };
        let body = build_chat_body(&req, &info.id, ttl)?;
        let start = Instant::now();
        let out = match &progress {
            Some(p) => {
                // The work tier loads just in time inside the request: watch for the end of
                // the load to switch "loading" to "reading".
                let _watch =
                    (p.stage() == "loading").then(|| self.watch_load(p.clone(), info.id.clone()));
                if resident {
                    p.set_stage("reading");
                }
                self.chat_streamed(body, p).await?
            }
            None => self.chat_once(body).await?,
        };
        let out = ChatResponse {
            model: if out.model.is_empty() {
                info.id.clone()
            } else {
                out.model
            },
            tier: Some(tier),
            duration_ms: start.elapsed().as_millis() as u64,
            ..out
        };
        tracing::info!(
            model = %out.model, ?tier, duration_ms = out.duration_ms, prompt_tokens = out.prompt_tokens,
            completion_tokens = out.completion_tokens, streamed = progress.is_some(), "llm.chat"
        );
        Ok(out)
    }

    async fn post_chat(&self, body: &Value) -> Result<reqwest::Response> {
        let resp = self
            .req(
                &self.chat_http,
                reqwest::Method::POST,
                "/v1/chat/completions",
            )
            .json(body)
            .send()
            .await
            .map_err(|e| map_reqwest("lmstudio", e))?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        let err = json_response("lmstudio", resp)
            .await
            .err()
            .unwrap_or_else(|| OrbitError::internal("lmstudio: request failed"));
        Err(chat_error(err))
    }

    async fn chat_once(&self, body: Value) -> Result<ChatResponse> {
        let resp = self.post_chat(&body).await?;
        let v = json_response("lmstudio", resp).await.map_err(chat_error)?;
        let msg = v
            .pointer("/choices/0/message")
            .ok_or_else(|| OrbitError::internal("lmstudio: response has no choices"))?;
        let content = match msg.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        };
        Ok(ChatResponse {
            content: strip_think(&content),
            model: v
                .get("model")
                .and_then(|m| m.as_str())
                .unwrap_or_default()
                .to_string(),
            prompt_tokens: v
                .pointer("/usage/prompt_tokens")
                .and_then(|t| t.as_u64())
                .unwrap_or(0) as u32,
            completion_tokens: v
                .pointer("/usage/completion_tokens")
                .and_then(|t| t.as_u64())
                .unwrap_or(0) as u32,
            ..Default::default()
        })
    }

    /// Server-sent events from `/v1/chat/completions` with `stream: true`.
    async fn chat_streamed(
        &self,
        mut body: Value,
        progress: &common::Progress,
    ) -> Result<ChatResponse> {
        body["stream"] = json!(true);
        body["stream_options"] = json!({"include_usage": true});
        let mut resp = self.post_chat(&body).await?;
        let mut acc = StreamAcc::default();
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| map_reqwest("lmstudio", e))? {
            buf.extend_from_slice(&chunk);
            while let Some(nl) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=nl).collect();
                if acc.line(&String::from_utf8_lossy(&line))? {
                    progress.tokens(&acc.visible(), &acc.reasoning());
                }
            }
            if acc.done {
                break;
            }
        }
        if !buf.is_empty() && acc.line(&String::from_utf8_lossy(&buf))? {
            progress.tokens(&acc.visible(), &acc.reasoning());
        }
        Ok(ChatResponse {
            content: strip_think(&acc.content),
            model: acc.model.clone(),
            prompt_tokens: acc.prompt_tokens,
            completion_tokens: if acc.completion_tokens > 0 {
                acc.completion_tokens
            } else {
                acc.deltas
            },
            ..Default::default()
        })
    }

    /// Poll the model list until `model` is loaded, then move "loading" to "reading".
    fn watch_load(&self, progress: common::Progress, model: String) -> common::AbortOnDrop {
        let this = LmStudioAdapter {
            ctx: self.ctx.clone(),
            base: self.base.clone(),
            token_secret: self.token_secret.clone(),
            lms_path: self.lms_path.clone(),
            http: self.http.clone(),
            chat_http: self.chat_http.clone(),
        };
        common::AbortOnDrop(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(700)).await;
                if progress.stage() != "loading" {
                    return;
                }
                if let Ok(models) = this.models().await {
                    if find_model(&models, &model).is_some_and(|m| m.loaded) {
                        if progress.stage() == "loading" {
                            progress.set_stage("reading");
                        }
                        return;
                    }
                }
            }
        }))
    }

    /// `llm.embed` through `/v1/embeddings` with the configured embedding model. It is
    /// loaded explicitly and stays loaded: LM Studio keeps only one just-in-time loaded
    /// model, so a JIT-loaded embedding model and the work tier would evict each other —
    /// mid-answer — while mail is being indexed. It is small (~0.6 GB).
    pub async fn embed(&self, req: orbit_core::EmbedRequest) -> Result<orbit_core::EmbedResponse> {
        let cfg = (self.ctx.config_snapshot)();
        let wanted = cfg.models.embed_model().to_string();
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
            |m| m.kind.starts_with("embedding"),
        )
        .cloned()
        .ok_or_else(|| {
            OrbitError::unavailable(format!(
                "llm.embed: embedding model {wanted} is not downloaded in LM Studio"
            ))
        })?;
        if !info.loaded {
            if let Err(e) = self.load(&info.id).await {
                tracing::warn!(model = %info.id, error = %e, "lmstudio: explicit load of the embedding model failed; relying on JIT");
            }
        }
        let input: Vec<String> = req
            .texts
            .iter()
            .map(|t| orbit_core::embed_input(&info.id, &req.kind, t))
            .collect();
        let body = json!({"model": info.id, "input": input});
        let resp = self
            .req(&self.chat_http, reqwest::Method::POST, "/v1/embeddings")
            .json(&body)
            .send()
            .await
            .map_err(|e| map_reqwest("lmstudio", e))?;
        let v = json_response("lmstudio", resp).await.map_err(chat_error)?;
        let vectors = parse_embeddings(&v, req.texts.len())?;
        Ok(orbit_core::EmbedResponse {
            dims: vectors.first().map(|x| x.len()).unwrap_or(0),
            model: info.id,
            vectors,
        })
    }

    async fn status(&self) -> Value {
        match self.models().await {
            Ok(models) => {
                let loaded: Vec<&str> = models
                    .iter()
                    .filter(|m| m.loaded)
                    .map(|m| m.id.as_str())
                    .collect();
                let tiers = self.tier_status(Some(&models)).await;
                json!({"reachable": true, "loaded": loaded, "tiers": tiers})
            }
            Err(e) => {
                let tiers = self.tier_status(None).await;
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
            "properties": {"model": {"type": "string", "minLength": 1, "description": "LM Studio model key"}},
            "required": ["model"],
            "additionalProperties": false,
        });
        vec![
            intent(
                "lmstudio.status",
                "LM Studio status",
                "Whether LM Studio is reachable, which models are loaded and the state of the quick/work tiers.",
                Permission::Read,
                empty_input(),
                json!({
                    "type": "object",
                    "properties": {
                        "reachable": {"type": "boolean"},
                        "error": {"type": "string"},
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
                "lmstudio.list_models",
                "List models",
                "Models downloaded in LM Studio with their type and load state.",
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
                                    "publisher": {"type": "string"},
                                    "arch": {"type": "string"},
                                    "quantization": {"type": "string"},
                                    "state": {"type": "string", "enum": ["loaded", "not-loaded"]},
                                    "loaded": {"type": "boolean"},
                                    "max_context_length": {"type": ["integer", "null"]},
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
                "lmstudio.load_model",
                "Load model",
                "Load a model into memory (stays loaded until unloaded).",
                Permission::Write,
                model_input.clone(),
                json!({
                    "type": "object",
                    "properties": {
                        "model": {"type": "string"},
                        "instance_id": {"type": "string"},
                        "loaded": {"const": true},
                        "via": {"enum": ["http", "cli"]},
                        "load_ms": {"type": "integer", "minimum": 0},
                    },
                    "required": ["model", "loaded", "via"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "lmstudio.unload_model",
                "Unload model",
                "Unload a loaded model to free memory.",
                Permission::Write,
                model_input,
                json!({
                    "type": "object",
                    "properties": {
                        "model": {"type": "string"},
                        "unloaded": {"const": true},
                        "via": {"enum": ["http", "cli"]},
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
                        "stream_id": {"type": ["string", "null"], "description": "Stream the reply and emit llm.progress events with this id"},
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

/// OpenAI-style `{data: [{index, embedding}]}` → vectors in input order.
pub fn parse_embeddings(v: &Value, expected: usize) -> Result<Vec<Vec<f32>>> {
    let mut rows: Vec<(usize, Vec<f32>)> = v["data"]
        .as_array()
        .ok_or_else(|| OrbitError::internal("embeddings response has no data"))?
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let idx = d["index"].as_u64().map(|x| x as usize).unwrap_or(i);
            let e = d["embedding"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_f64())
                        .map(|x| x as f32)
                        .collect()
                })
                .unwrap_or_default();
            (idx, e)
        })
        .collect();
    rows.sort_by_key(|r| r.0);
    if rows.len() != expected || rows.iter().any(|r| r.1.is_empty()) {
        return Err(OrbitError::internal(format!(
            "embeddings response has {} vectors for {expected} texts",
            rows.len()
        )));
    }
    Ok(rows.into_iter().map(|r| r.1).collect())
}

/// A failed chat request: a missing model means the tier is unavailable (retry later).
fn chat_error(e: OrbitError) -> OrbitError {
    match e.code {
        ErrorCode::NotFound => OrbitError::unavailable(e.message),
        _ => e,
    }
}

/// Accumulates an OpenAI-style SSE chat stream.
#[derive(Debug, Default)]
pub struct StreamAcc {
    pub content: String,
    /// `reasoning_content` deltas (models whose template separates reasoning).
    pub reasoning_field: String,
    pub model: String,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub deltas: u32,
    pub done: bool,
}

impl StreamAcc {
    /// Feed one SSE line; true when text or reasoning grew.
    pub fn line(&mut self, line: &str) -> Result<bool> {
        let Some(data) = line.trim().strip_prefix("data:") else {
            return Ok(false);
        };
        let data = data.trim();
        if data == "[DONE]" {
            self.done = true;
            return Ok(false);
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return Ok(false);
        };
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .map(String::from)
                .unwrap_or_else(|| err.to_string());
            return Err(OrbitError::internal(format!("lmstudio: {msg}")));
        }
        if let Some(m) = v.get("model").and_then(|m| m.as_str()) {
            self.model = m.into();
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            self.prompt_tokens =
                u.get("prompt_tokens").and_then(|t| t.as_u64()).unwrap_or(0) as u32;
            self.completion_tokens = u
                .get("completion_tokens")
                .and_then(|t| t.as_u64())
                .unwrap_or(0) as u32;
        }
        let Some(delta) = v.pointer("/choices/0/delta") else {
            return Ok(false);
        };
        let mut grew = false;
        for (key, target) in [
            ("reasoning_content", &mut self.reasoning_field),
            ("content", &mut self.content),
        ] {
            if let Some(t) = delta
                .get(key)
                .and_then(|t| t.as_str())
                .filter(|t| !t.is_empty())
            {
                target.push_str(t);
                grew = true;
            }
        }
        if grew {
            self.deltas += 1;
        }
        Ok(grew)
    }

    /// The reply so far without reasoning (an unterminated `<think>` hides the rest).
    pub fn visible(&self) -> String {
        strip_think(&self.content)
    }

    /// Reasoning so far: the separate field, or an inline `<think>` block still open.
    pub fn reasoning(&self) -> String {
        let mut r = self.reasoning_field.clone();
        if let Some(open) = self.content.rfind("<think>") {
            if !self.content[open..].contains("</think>") {
                r.push_str(&self.content[open + "<think>".len()..]);
            }
        }
        r
    }
}

fn parse_models_v0(v: &Value) -> Vec<ModelInfo> {
    let s = |m: &Value, k: &str| {
        m.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string()
    };
    v.get("data")
        .and_then(|d| d.as_array())
        .map(|a| {
            a.iter()
                .filter(|m| m.get("id").and_then(|i| i.as_str()).is_some())
                .map(|m| {
                    let state = s(m, "state");
                    ModelInfo {
                        id: s(m, "id"),
                        kind: s(m, "type"),
                        publisher: s(m, "publisher"),
                        arch: s(m, "arch"),
                        quantization: s(m, "quantization"),
                        loaded: state == "loaded",
                        state: if state.is_empty() {
                            "not-loaded".into()
                        } else {
                            state
                        },
                        max_context_length: m.get("max_context_length").and_then(|c| c.as_u64()),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_models_v1(v: &Value) -> Vec<ModelInfo> {
    let s = |m: &Value, k: &str| {
        m.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string()
    };
    v.get("models")
        .or_else(|| v.get("data"))
        .and_then(|d| d.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let id = m
                        .get("key")
                        .or_else(|| m.get("id"))
                        .and_then(|i| i.as_str())?
                        .to_string();
                    let loaded = m
                        .get("loaded_instances")
                        .and_then(|l| l.as_array())
                        .map(|l| !l.is_empty())
                        .unwrap_or(false);
                    let quant = match m.get("quantization") {
                        Some(Value::String(q)) => q.clone(),
                        Some(Value::Object(q)) => q
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        _ => String::new(),
                    };
                    Some(ModelInfo {
                        id,
                        kind: s(m, "type"),
                        publisher: s(m, "publisher"),
                        arch: m
                            .get("architecture")
                            .or_else(|| m.get("arch"))
                            .and_then(|x| x.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        quantization: quant,
                        state: if loaded {
                            "loaded".into()
                        } else {
                            "not-loaded".into()
                        },
                        loaded,
                        max_context_length: m.get("max_context_length").and_then(|c| c.as_u64()),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Match a configured model name against LM Studio ids: exact (case-insensitive) first,
/// then ignoring the publisher prefix (`google/gemma-x` ~ `gemma-x`).
pub fn find_model<'a>(models: &'a [ModelInfo], wanted: &str) -> Option<&'a ModelInfo> {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return None;
    }
    if let Some(m) = models.iter().find(|m| m.id.eq_ignore_ascii_case(wanted)) {
        return Some(m);
    }
    let tail = |s: &str| s.rsplit('/').next().unwrap_or(s).to_ascii_lowercase();
    let w = tail(wanted);
    models.iter().find(|m| tail(&m.id) == w)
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
        if !(i.starts_with("data:image/") || i.starts_with("http://") || i.starts_with("https://"))
        {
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

/// Appended to the system prompt when a reply must match a JSON schema.
pub const SCHEMA_RULE: &str =
    "Reply with only one JSON object that matches this JSON Schema. No prose, no code fences.";

/// Build the OpenAI-compatible request body.
pub fn build_chat_body(req: &ChatRequest, model: &str, ttl: Option<u64>) -> Result<Value> {
    validate_chat(req)?;
    let last_user = req.messages.iter().rposition(|m| m.role == "user");
    let messages: Vec<Value> = req
        .messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if Some(i) == last_user && !req.images.is_empty() {
                let mut parts = vec![json!({"type": "text", "text": m.content})];
                parts.extend(
                    req.images
                        .iter()
                        .map(|u| json!({"type": "image_url", "image_url": {"url": u}})),
                );
                json!({"role": m.role, "content": parts})
            } else {
                json!({"role": m.role, "content": m.content})
            }
        })
        .collect();
    let mut body = json!({"model": model, "messages": messages, "stream": false});
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(t) = req.max_tokens {
        body["max_tokens"] = json!(t);
    }
    // The schema goes into the prompt, not `response_format`: LM Studio's constrained
    // decoding derails some models (Gemma 4 on MLX loops on a phrase until max_tokens at
    // any temperature). Callers validate the reply and ask again when it doesn't match.
    if let Some(schema) = &req.json_schema {
        let rule = format!("{SCHEMA_RULE}\n{schema}");
        let messages = body["messages"].as_array_mut().expect("messages array");
        match messages.first_mut().filter(|m| m["role"] == "system") {
            Some(first) => {
                let text = first["content"].as_str().unwrap_or("").to_string();
                first["content"] = json!(format!("{text}\n\n{rule}"));
            }
            None => messages.insert(0, json!({"role": "system", "content": rule})),
        }
    }
    if let Some(ttl) = ttl {
        body["ttl"] = json!(ttl);
    }
    Ok(body)
}

/// Remove `<think>...</think>` reasoning blocks. A leading orphan `</think>` (template
/// put the opening tag in the prompt) drops everything before it; an unterminated
/// `<think>` drops the rest.
pub fn strip_think(s: &str) -> String {
    let mut s = s.to_string();
    if let (Some(close), open) = (s.find("</think>"), s.find("<think>")) {
        if open.map(|o| o > close).unwrap_or(true) {
            s = s[close + "</think>".len()..].to_string();
        }
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(start) = rest.find("<think>") {
        out.push_str(&rest[..start]);
        match rest[start..].find("</think>") {
            Some(end) => rest = &rest[start + end + "</think>".len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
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
impl Adapter for LmStudioAdapter {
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
            "lmstudio.status" => Ok(self.status().await),
            "lmstudio.list_models" => {
                let models = self.models().await?;
                Ok(json!({"models": models}))
            }
            "lmstudio.load_model" => {
                let m = model_input(intent, input)?;
                self.load(&m).await
            }
            "lmstudio.unload_model" => {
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
                Ok(self.tier_status(models.as_deref()).await)
            }
            "llm.embed" => Ok(serde_json::to_value(
                self.embed(common::embed_request(input)?).await?,
            )?),
            "llm.models" => {
                let models: Vec<orbit_core::LlmModel> = self
                    .models()
                    .await?
                    .into_iter()
                    .filter(|m| m.kind != "embeddings" && m.kind != "embedding")
                    .map(|m| orbit_core::LlmModel {
                        title: m.id.clone(),
                        vision: m.kind == "vlm",
                        loaded: m.loaded,
                        id: m.id,
                        size_bytes: 0,
                    })
                    .collect();
                Ok(json!({"models": models}))
            }
            _ => Err(OrbitError::not_found(format!(
                "lmstudio: unknown intent {intent}"
            ))),
        }
    }

    async fn glance(&self) -> Option<Glance> {
        let mut g = Glance {
            service: self.service_name(),
            adapter: self.ctx.id.clone(),
            title: "LM Studio".into(),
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
                let tiers = self.tier_status(Some(&models)).await;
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
            .map(|m| SearchHit {
                id: format!("lmstudio:{}:{}", self.ctx.id, m.id),
                title: m.id.clone(),
                snippet: format!(
                    "{} · {}{}",
                    m.kind,
                    m.state,
                    if m.quantization.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", m.quantization)
                    }
                ),
                kind: "model".into(),
                service: self.service_name(),
                node: self.ctx.node_name.clone(),
                url: String::new(),
                score: if m.id.to_lowercase() == q { 1.0 } else { 0.6 },
                open_intent: if m.loaded {
                    "lmstudio.status".into()
                } else {
                    "lmstudio.load_model".into()
                },
                open_input: if m.loaded {
                    json!({})
                } else {
                    json!({"model": m.id})
                },
            })
            .collect())
    }
}

#[cfg(test)]
mod tests;
