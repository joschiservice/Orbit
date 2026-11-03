//! paperless-ngx adapter (REST API, paperless-ngx 2.x and 3.x).
//!
//! Settings (`AdapterConfig.settings`):
//! * `base_url` (default `http://127.0.0.1:8000`)
//! * `public_url` for links shown to users (defaults to `base_url`)
//! * `token_secret`: secret name holding the API token (default `paperless_token`)
//! * `poll_secs`: `document_added` poll interval (default 30)
//! * `api_version`: value for `Accept: application/json; version=N` (default 9; paperless
//!   3.x accepts 9..10 and rejects older versions with 406, 2.x accepts up to its own
//!   maximum). On a 406 the adapter falls back to an unversioned `Accept` header.

use crate::common::{
    self, empty_input, intent, json_response, map_reqwest, parse_input, truncate_chars,
};
use async_trait::async_trait;
use base64::Engine;
use orbit_core::{
    now_ms, Adapter, AdapterContext, AdapterFactory, ErrorCode, Event, EventDef, Glance,
    GlanceMetric, IntentCtx, IntentDef, OrbitError, Permission, Result, SearchHit,
};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const KIND: &str = "paperless";
pub const EVENT_DOCUMENT_ADDED: &str = "paperless.document_added";
const CACHE_TTL: Duration = Duration::from_secs(300);
const EXCERPT_CHARS: usize = 2000;
const SNIPPET_CHARS: usize = 240;
const MAX_UPLOAD_BYTES: usize = 200 * 1024 * 1024;
const KV_LAST_SEEN: &str = "last_seen_id";

pub struct PaperlessFactory;

impl AdapterFactory for PaperlessFactory {
    fn kind(&self) -> &str {
        KIND
    }
    fn build(&self, ctx: AdapterContext) -> anyhow::Result<Arc<dyn Adapter>> {
        Ok(Arc::new(PaperlessAdapter::new(ctx)?))
    }
}

#[derive(Debug, Clone)]
struct TagInfo {
    id: i64,
    name: String,
    document_count: u64,
    is_inbox: bool,
}

struct Cached<T> {
    at: Instant,
    value: T,
}

pub struct PaperlessAdapter {
    ctx: AdapterContext,
    base: String,
    public: String,
    token_secret: String,
    poll: Duration,
    api_version: u32,
    versioned: AtomicBool,
    http: reqwest::Client,
    tags: Mutex<Option<Cached<Vec<TagInfo>>>>,
    correspondents: Mutex<Option<Cached<HashMap<i64, String>>>>,
}

impl PaperlessAdapter {
    pub fn new(ctx: AdapterContext) -> anyhow::Result<Self> {
        let s = &ctx.config.settings;
        let base = common::base_url(
            &common::settings_str(s, "base_url").unwrap_or_else(|| "http://127.0.0.1:8000".into()),
            "paperless",
        )?;
        let public = match common::settings_str(s, "public_url") {
            Some(p) => common::base_url(&p, "paperless public_url")?,
            None => base.clone(),
        };
        let token_secret =
            common::settings_str(s, "token_secret").unwrap_or_else(|| "paperless_token".into());
        let poll = Duration::from_secs(common::settings_u64(s, "poll_secs").unwrap_or(30).max(1));
        let api_version = common::settings_u64(s, "api_version").unwrap_or(9) as u32;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .user_agent(concat!("orbit-paperless/", env!("CARGO_PKG_VERSION")))
            .build()?;
        if ctx.secrets.get_or_env(&token_secret).is_none() {
            tracing::warn!(adapter = %ctx.id, secret = %token_secret, "paperless token secret not set");
        }
        Ok(PaperlessAdapter {
            ctx,
            base,
            public,
            token_secret,
            poll,
            api_version,
            versioned: AtomicBool::new(api_version > 0),
            http,
            tags: Mutex::new(None),
            correspondents: Mutex::new(None),
        })
    }

    fn kv_namespace(&self) -> String {
        format!("paperless:{}", self.ctx.id)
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

    pub fn document_url(&self, id: i64) -> String {
        format!("{}/documents/{id}/details", self.public)
    }

    fn token(&self) -> Result<String> {
        self.ctx
            .secrets
            .get_or_env(&self.token_secret)
            .ok_or_else(|| {
                OrbitError::new(
                    ErrorCode::Unauthenticated,
                    format!(
                        "paperless: API token secret '{}' is not configured on this node",
                        self.token_secret
                    ),
                )
            })
    }

    /// Send a request to the paperless API and parse the JSON response.
    async fn call<F>(&self, method: Method, path: &str, f: F) -> Result<Value>
    where
        F: Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    {
        let token = self.token()?;
        let url = format!("{}{}", self.base, path);
        for attempt in 0..2 {
            let versioned = self.versioned.load(Ordering::Relaxed);
            let accept = if versioned {
                format!("application/json; version={}", self.api_version)
            } else {
                "application/json".into()
            };
            let req = self
                .http
                .request(method.clone(), &url)
                .header("Authorization", format!("Token {token}"))
                .header("Accept", accept);
            let resp = f(req)
                .send()
                .await
                .map_err(|e| map_reqwest("paperless", e))?;
            if resp.status() == reqwest::StatusCode::NOT_ACCEPTABLE && versioned && attempt == 0 {
                tracing::warn!(
                    version = self.api_version,
                    "paperless rejected API version; using unversioned Accept"
                );
                self.versioned.store(false, Ordering::Relaxed);
                continue;
            }
            return json_response("paperless", resp).await;
        }
        unreachable!("loop returns")
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        self.call(Method::GET, path, |r| r.query(query)).await
    }

    /// Fetch all pages of a list endpoint.
    async fn get_all(&self, path: &str) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut page = 1u32;
        loop {
            let v = self
                .get(
                    path,
                    &[("page_size", "1000".into()), ("page", page.to_string())],
                )
                .await?;
            if let Some(results) = v.get("results").and_then(|r| r.as_array()) {
                out.extend(results.iter().cloned());
            }
            if v.get("next").map(|n| n.is_null()).unwrap_or(true) || page > 100 {
                break;
            }
            page += 1;
        }
        Ok(out)
    }

    async fn tags(&self, force: bool) -> Result<Vec<TagInfo>> {
        if !force {
            if let Some(c) = self.tags.lock().unwrap().as_ref() {
                if c.at.elapsed() < CACHE_TTL {
                    return Ok(c.value.clone());
                }
            }
        }
        let tags: Vec<TagInfo> = self
            .get_all("/api/tags/")
            .await?
            .iter()
            .filter_map(|t| {
                Some(TagInfo {
                    id: t.get("id")?.as_i64()?,
                    name: t
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    document_count: t
                        .get("document_count")
                        .and_then(|n| n.as_u64())
                        .unwrap_or(0),
                    is_inbox: t
                        .get("is_inbox_tag")
                        .and_then(|n| n.as_bool())
                        .unwrap_or(false),
                })
            })
            .collect();
        *self.tags.lock().unwrap() = Some(Cached {
            at: Instant::now(),
            value: tags.clone(),
        });
        Ok(tags)
    }

    async fn correspondents(&self, force: bool) -> Result<HashMap<i64, String>> {
        if !force {
            if let Some(c) = self.correspondents.lock().unwrap().as_ref() {
                if c.at.elapsed() < CACHE_TTL {
                    return Ok(c.value.clone());
                }
            }
        }
        let map: HashMap<i64, String> = self
            .get_all("/api/correspondents/")
            .await?
            .iter()
            .filter_map(|c| {
                Some((
                    c.get("id")?.as_i64()?,
                    c.get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or_default()
                        .to_string(),
                ))
            })
            .collect();
        *self.correspondents.lock().unwrap() = Some(Cached {
            at: Instant::now(),
            value: map.clone(),
        });
        Ok(map)
    }

    /// Names for tag ids; unknown ids trigger one cache refresh.
    async fn tag_names(&self, ids: &[i64]) -> Result<Vec<String>> {
        let mut tags = self.tags(false).await?;
        if ids.iter().any(|id| !tags.iter().any(|t| t.id == *id)) {
            tags = self.tags(true).await?;
        }
        Ok(ids
            .iter()
            .map(|id| {
                tags.iter()
                    .find(|t| t.id == *id)
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| format!("#{id}"))
            })
            .collect())
    }

    async fn correspondent_name(&self, id: Option<i64>) -> Result<Option<String>> {
        let Some(id) = id else { return Ok(None) };
        let mut map = self.correspondents(false).await?;
        if !map.contains_key(&id) {
            map = self.correspondents(true).await?;
        }
        Ok(Some(
            map.get(&id).cloned().unwrap_or_else(|| format!("#{id}")),
        ))
    }

    /// Resolve tag names to ids (case-insensitive), creating missing tags.
    async fn ensure_tags(&self, names: &[String]) -> Result<Vec<i64>> {
        let mut ids = Vec::new();
        let mut tags = self.tags(false).await?;
        for name in names {
            let name = name.trim();
            if name.is_empty() {
                return Err(OrbitError::invalid(
                    "paperless: tag names must not be empty",
                ));
            }
            let find = |tags: &[TagInfo]| {
                tags.iter()
                    .find(|t| t.name.eq_ignore_ascii_case(name))
                    .map(|t| t.id)
            };
            let id = match find(&tags) {
                Some(id) => id,
                None => {
                    tags = self.tags(true).await?;
                    match find(&tags) {
                        Some(id) => id,
                        None => {
                            let body = json!({"name": name, "matching_algorithm": 0});
                            let created = self
                                .call(Method::POST, "/api/tags/", |r| r.json(&body))
                                .await?;
                            let id =
                                created.get("id").and_then(|v| v.as_i64()).ok_or_else(|| {
                                    OrbitError::internal("paperless: tag create returned no id")
                                })?;
                            tracing::info!(tag = name, id, "paperless: created tag");
                            tags.push(TagInfo {
                                id,
                                name: name.to_string(),
                                document_count: 0,
                                is_inbox: false,
                            });
                            *self.tags.lock().unwrap() = Some(Cached {
                                at: Instant::now(),
                                value: tags.clone(),
                            });
                            id
                        }
                    }
                }
            };
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    async fn ensure_correspondent(&self, name: &str) -> Result<i64> {
        let name = name.trim();
        let find = |m: &HashMap<i64, String>| {
            m.iter()
                .find(|(_, n)| n.eq_ignore_ascii_case(name))
                .map(|(id, _)| *id)
        };
        if let Some(id) = find(&self.correspondents(false).await?) {
            return Ok(id);
        }
        if let Some(id) = find(&self.correspondents(true).await?) {
            return Ok(id);
        }
        let body = json!({"name": name, "matching_algorithm": 0});
        let created = self
            .call(Method::POST, "/api/correspondents/", |r| r.json(&body))
            .await?;
        let id = created.get("id").and_then(|v| v.as_i64()).ok_or_else(|| {
            OrbitError::internal("paperless: correspondent create returned no id")
        })?;
        *self.correspondents.lock().unwrap() = None;
        Ok(id)
    }

    /// Common document fields: id,title,created,correspondent,tags,url.
    async fn doc_base(&self, d: &Value) -> Result<serde_json::Map<String, Value>> {
        let id = d
            .get("id")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| OrbitError::internal("paperless: document without id"))?;
        let tag_ids: Vec<i64> = d
            .get("tags")
            .and_then(|t| t.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
            .unwrap_or_default();
        let tags = self.tag_names(&tag_ids).await?;
        let correspondent = self
            .correspondent_name(d.get("correspondent").and_then(|c| c.as_i64()))
            .await?;
        let mut m = serde_json::Map::new();
        m.insert("id".into(), json!(id));
        m.insert(
            "title".into(),
            json!(d.get("title").and_then(|v| v.as_str()).unwrap_or_default()),
        );
        m.insert(
            "created".into(),
            d.get("created").cloned().unwrap_or(Value::Null),
        );
        m.insert("correspondent".into(), json!(correspondent));
        m.insert("tags".into(), json!(tags));
        m.insert("url".into(), json!(self.document_url(id)));
        Ok(m)
    }

    async fn search_docs(&self, query: &str, limit: usize) -> Result<(u64, Vec<(Value, f64)>)> {
        let v = self
            .get(
                "/api/documents/",
                &[
                    ("query", query.to_string()),
                    ("page_size", limit.to_string()),
                    ("truncate_content", "true".into()),
                ],
            )
            .await?;
        let count = v.get("count").and_then(|c| c.as_u64()).unwrap_or(0);
        let mut docs = Vec::new();
        for d in v
            .get("results")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default()
            .iter()
            .take(limit)
        {
            let mut m = self.doc_base(d).await?;
            let hit = d.get("__search_hit__");
            let highlights = hit
                .and_then(|h| h.get("highlights"))
                .and_then(|h| h.as_str())
                .map(common::strip_tags);
            let snippet = match highlights.filter(|h| !h.is_empty()) {
                Some(h) => h,
                None => truncate_chars(
                    &d.get("content")
                        .and_then(|c| c.as_str())
                        .unwrap_or_default()
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" "),
                    SNIPPET_CHARS,
                ),
            };
            m.insert("snippet".into(), json!(snippet));
            let score = hit
                .and_then(|h| h.get("score"))
                .and_then(|s| s.as_f64())
                .unwrap_or(0.5);
            docs.push((Value::Object(m), score));
        }
        Ok((count, docs))
    }

    async fn get_doc_raw(&self, id: i64) -> Result<Value> {
        self.get(&format!("/api/documents/{id}/"), &[]).await
    }

    async fn event_payload(&self, d: &Value) -> Result<Value> {
        let mut m = self.doc_base(d).await?;
        let content = d
            .get("content")
            .and_then(|c| c.as_str())
            .unwrap_or_default();
        m.insert(
            "content_excerpt".into(),
            json!(truncate_chars(content.trim(), EXCERPT_CHARS)),
        );
        Ok(Value::Object(m))
    }

    /// One poll for new documents. The first successful poll (no state in kv) only
    /// records the highest id as a baseline. Returns the number of events emitted.
    pub async fn poll_once(&self) -> Result<usize> {
        let ns = self.kv_namespace();
        let last = self
            .ctx
            .kv
            .get(&ns, KV_LAST_SEEN)
            .await
            .and_then(|v| v.as_i64());
        let v = self
            .get(
                "/api/documents/",
                &[
                    ("ordering", "-added".into()),
                    ("page_size", "25".into()),
                    ("truncate_content", "true".into()),
                ],
            )
            .await?;
        let results = v
            .get("results")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        let max_id = results
            .iter()
            .filter_map(|d| d.get("id").and_then(|i| i.as_i64()))
            .max();
        let Some(last) = last else {
            let baseline = max_id.unwrap_or(0);
            self.ctx.kv.put(&ns, KV_LAST_SEEN, json!(baseline)).await;
            tracing::info!(adapter = %self.ctx.id, baseline, "paperless: recorded document baseline");
            return Ok(0);
        };
        let mut new_ids: Vec<i64> = results
            .iter()
            .filter_map(|d| d.get("id").and_then(|i| i.as_i64()))
            .filter(|id| *id > last)
            .collect();
        new_ids.sort_unstable();
        new_ids.dedup();
        let mut emitted = 0;
        let mut high = last;
        for id in new_ids {
            let doc = match self.get_doc_raw(id).await {
                Ok(d) => d,
                Err(e) if e.code == ErrorCode::NotFound => {
                    high = high.max(id);
                    continue;
                }
                Err(e) => {
                    // Persist progress so far and retry the rest next poll.
                    self.ctx.kv.put(&ns, KV_LAST_SEEN, json!(high)).await;
                    return Err(e);
                }
            };
            let payload = self.event_payload(&doc).await?;
            self.ctx.events.emit(Event::new(
                EVENT_DOCUMENT_ADDED,
                &self.ctx.node_name,
                payload,
            ));
            emitted += 1;
            high = high.max(id);
            self.ctx.kv.put(&ns, KV_LAST_SEEN, json!(high)).await;
        }
        Ok(emitted)
    }

    // ------------------------------------------------------------ intents

    async fn intent_search(&self, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct In {
            query: String,
            #[serde(default = "default_limit")]
            limit: u64,
        }
        let i: In = parse_input("paperless.search", input)?;
        if i.query.trim().is_empty() {
            return Err(OrbitError::invalid(
                "paperless.search: query must not be empty",
            ));
        }
        if !(1..=100).contains(&i.limit) {
            return Err(OrbitError::invalid(
                "paperless.search: limit must be 1..100",
            ));
        }
        let (count, docs) = self.search_docs(i.query.trim(), i.limit as usize).await?;
        Ok(
            json!({"count": count, "documents": docs.into_iter().map(|(d, _)| d).collect::<Vec<_>>()}),
        )
    }

    async fn intent_get_document(&self, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct In {
            id: i64,
            #[serde(default = "default_max_chars")]
            max_chars: u64,
        }
        let i: In = parse_input("paperless.get_document", input)?;
        validate_id(i.id)?;
        if i.max_chars > 1_000_000 {
            return Err(OrbitError::invalid(
                "paperless.get_document: max_chars must be <= 1000000",
            ));
        }
        let d = self.get_doc_raw(i.id).await?;
        let mut m = self.doc_base(&d).await?;
        let content = d
            .get("content")
            .and_then(|c| c.as_str())
            .unwrap_or_default();
        let total = content.chars().count();
        m.insert(
            "content".into(),
            json!(truncate_chars(content, i.max_chars as usize)),
        );
        m.insert("truncated".into(), json!(total > i.max_chars as usize));
        m.insert(
            "original_file_name".into(),
            d.get("original_file_name").cloned().unwrap_or(Value::Null),
        );
        Ok(Value::Object(m))
    }

    async fn intent_upload(&self, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct In {
            filename: String,
            content_base64: String,
            #[serde(default)]
            title: Option<String>,
            #[serde(default)]
            tags: Vec<String>,
            #[serde(default)]
            correspondent: Option<String>,
            #[serde(default)]
            created: Option<String>,
        }
        let i: In = parse_input("paperless.upload", input)?;
        let filename = i.filename.trim().to_string();
        if filename.is_empty()
            || filename.contains('/')
            || filename.contains('\\')
            || filename.len() > 255
        {
            return Err(OrbitError::invalid(
                "paperless.upload: filename must be a plain file name",
            ));
        }
        let bytes = decode_base64(&i.content_base64)?;
        if bytes.is_empty() {
            return Err(OrbitError::invalid("paperless.upload: content is empty"));
        }
        if bytes.len() > MAX_UPLOAD_BYTES {
            return Err(OrbitError::invalid(
                "paperless.upload: file too large (max 200 MB)",
            ));
        }
        if let Some(c) = &i.created {
            if chrono::NaiveDate::parse_from_str(c, "%Y-%m-%d").is_err()
                && chrono::DateTime::parse_from_rfc3339(c).is_err()
            {
                return Err(OrbitError::invalid(
                    "paperless.upload: created must be YYYY-MM-DD or RFC 3339",
                ));
            }
        }
        let tag_ids = self.ensure_tags(&i.tags).await?;
        let correspondent = match i
            .correspondent
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            Some(c) => Some(self.ensure_correspondent(c).await?),
            None => None,
        };
        let mime = mime_for(&filename);
        let title = i
            .title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let created = i.created.clone();
        let resp = self
            .call(Method::POST, "/api/documents/post_document/", |r| {
                let part = reqwest::multipart::Part::bytes(bytes.clone())
                    .file_name(filename.clone())
                    .mime_str(mime)
                    .expect("static mime type");
                let mut form = reqwest::multipart::Form::new().part("document", part);
                if let Some(t) = &title {
                    form = form.text("title", t.clone());
                }
                if let Some(c) = correspondent {
                    form = form.text("correspondent", c.to_string());
                }
                if let Some(c) = &created {
                    form = form.text("created", c.clone());
                }
                for t in &tag_ids {
                    form = form.text("tags", t.to_string());
                }
                r.multipart(form)
            })
            .await?;
        let task_id = match &resp {
            Value::String(s) => s.clone(),
            Value::Object(o) => o
                .get("task_id")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string(),
            _ => String::new(),
        };
        if task_id.is_empty() {
            return Err(OrbitError::internal(format!(
                "paperless: unexpected upload response: {resp}"
            )));
        }
        tracing::info!(adapter = %self.ctx.id, %filename, %task_id, "paperless: uploaded document");
        Ok(json!({"task_id": task_id}))
    }

    async fn intent_tag_document(&self, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct In {
            id: i64,
            tags: Vec<String>,
        }
        let i: In = parse_input("paperless.tag_document", input)?;
        validate_id(i.id)?;
        if i.tags.is_empty() {
            return Err(OrbitError::invalid(
                "paperless.tag_document: tags must not be empty",
            ));
        }
        // 404 if the document does not exist (bulk_edit would answer 400).
        self.get_doc_raw(i.id).await?;
        let ids = self.ensure_tags(&i.tags).await?;
        let body = json!({
            "documents": [i.id],
            "method": "modify_tags",
            "parameters": {"add_tags": ids, "remove_tags": []},
        });
        self.call(Method::POST, "/api/documents/bulk_edit/", |r| r.json(&body))
            .await?;
        let d = self.get_doc_raw(i.id).await?;
        let m = self.doc_base(&d).await?;
        Ok(json!({"id": i.id, "tags": m.get("tags").cloned().unwrap_or(json!([]))}))
    }

    async fn intent_list_tags(&self) -> Result<Value> {
        let tags = self.tags(true).await?;
        Ok(Value::Array(
            tags.iter()
                .map(|t| json!({"id": t.id, "name": t.name, "document_count": t.document_count, "is_inbox_tag": t.is_inbox}))
                .collect(),
        ))
    }

    async fn intent_delete_document(&self, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct In {
            id: i64,
        }
        let i: In = parse_input("paperless.delete_document", input)?;
        validate_id(i.id)?;
        self.call(Method::DELETE, &format!("/api/documents/{}/", i.id), |r| r)
            .await?;
        tracing::info!(adapter = %self.ctx.id, id = i.id, "paperless: deleted document");
        Ok(json!({"id": i.id, "deleted": true}))
    }

    async fn intent_task_status(&self, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct In {
            task_id: String,
        }
        let i: In = parse_input("paperless.task_status", input)?;
        let task_id = i.task_id.trim();
        if task_id.is_empty() || task_id.len() > 64 {
            return Err(OrbitError::invalid(
                "paperless.task_status: task_id is required",
            ));
        }
        let v = self
            .get("/api/tasks/", &[("task_id", task_id.to_string())])
            .await?;
        let list = match &v {
            Value::Array(a) => a.clone(),
            Value::Object(o) => o
                .get("results")
                .and_then(|r| r.as_array())
                .cloned()
                .unwrap_or_default(),
            _ => vec![],
        };
        let t = list
            .iter()
            .find(|t| t.get("task_id").and_then(|x| x.as_str()) == Some(task_id))
            .or_else(|| list.first())
            .ok_or_else(|| OrbitError::not_found(format!("paperless: no task {task_id}")))?;
        let status = t
            .get("status")
            .and_then(|s| s.as_str())
            .unwrap_or("UNKNOWN")
            .to_lowercase();
        let done = matches!(status.as_str(), "success" | "failure" | "revoked");
        let message = t
            .get("result")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string();
        let document_id = t
            .get("related_document")
            .and_then(|r| {
                r.as_i64()
                    .or_else(|| r.as_str().and_then(|s| s.parse().ok()))
            })
            .or_else(|| parse_new_document_id(&message));
        let document_id = if status == "success" {
            document_id
        } else {
            None
        };
        Ok(json!({
            "task_id": task_id,
            "status": status,
            "done": done,
            "document_id": document_id,
            "url": document_id.map(|id| self.document_url(id)),
            "message": message,
            "filename": t.get("task_file_name").cloned().unwrap_or(Value::Null),
        }))
    }
}

fn default_limit() -> u64 {
    10
}
fn default_max_chars() -> u64 {
    20_000
}

fn validate_id(id: i64) -> Result<()> {
    if id < 1 {
        return Err(OrbitError::invalid(
            "paperless: id must be a positive integer",
        ));
    }
    Ok(())
}

fn parse_new_document_id(msg: &str) -> Option<i64> {
    // "Success. New document id 5 created"
    let rest = msg.split("document id ").nth(1)?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn decode_base64(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    // Accept data URLs too.
    let s = if s.starts_with("data:") {
        s.split_once(',').map(|(_, b)| b).unwrap_or("")
    } else {
        s
    };
    let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let e = base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&cleaned))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(&cleaned))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&cleaned));
    e.map_err(|e| {
        OrbitError::invalid(format!(
            "paperless.upload: content_base64 is not valid base64: {e}"
        ))
    })
}

fn mime_for(filename: &str) -> &'static str {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "tif" | "tiff" => "image/tiff",
        "heic" => "image/heic",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "eml" => "message/rfc822",
        "html" | "htm" => "text/html",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "odt" => "application/vnd.oasis.opendocument.text",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------- schemas

fn doc_props() -> serde_json::Map<String, Value> {
    let v = json!({
        "id": {"type": "integer", "minimum": 1},
        "title": {"type": "string"},
        "created": {"type": ["string", "null"], "description": "Document date (YYYY-MM-DD or RFC 3339, depending on server version)"},
        "correspondent": {"type": ["string", "null"]},
        "tags": {"type": "array", "items": {"type": "string"}},
        "url": {"type": "string", "format": "uri", "description": "Document page in the paperless web UI"},
    });
    v.as_object().cloned().unwrap()
}

fn doc_schema(extra: Value, required_extra: &[&str]) -> Value {
    let mut props = doc_props();
    if let Value::Object(e) = extra {
        props.extend(e);
    }
    let mut required: Vec<&str> = vec!["id", "title", "created", "correspondent", "tags", "url"];
    required.extend_from_slice(required_extra);
    json!({"type": "object", "properties": props, "required": required})
}

fn id_input(desc: &str) -> Value {
    json!({
        "type": "object",
        "properties": {"id": {"type": "integer", "minimum": 1, "description": desc}},
        "required": ["id"],
        "additionalProperties": false,
    })
}

fn tag_names_schema() -> Value {
    json!({"type": "array", "items": {"type": "string", "minLength": 1}, "description": "Tag names; missing tags are created"})
}

impl PaperlessAdapter {
    fn defs(&self) -> Vec<IntentDef> {
        let a = &self.ctx.id;
        let n = &self.ctx.node_name;
        vec![
            intent(
                "paperless.search",
                "Search documents",
                "Full-text search over paperless-ngx documents (OCR text, titles, tags).",
                Permission::Read,
                json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "minLength": 1, "description": "Full-text query (paperless/whoosh syntax)"},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10},
                    },
                    "required": ["query"],
                    "additionalProperties": false,
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "count": {"type": "integer", "minimum": 0, "description": "Total matches on the server"},
                        "documents": {"type": "array", "items": doc_schema(json!({"snippet": {"type": "string"}}), &["snippet"])},
                    },
                    "required": ["count", "documents"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "paperless.get_document",
                "Get document",
                "Fetch a document's metadata and OCR text content (truncated to max_chars).",
                Permission::Read,
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "integer", "minimum": 1},
                        "max_chars": {"type": "integer", "minimum": 0, "maximum": 1000000, "default": 20000},
                    },
                    "required": ["id"],
                    "additionalProperties": false,
                }),
                doc_schema(
                    json!({
                        "content": {"type": "string", "description": "OCR text"},
                        "truncated": {"type": "boolean"},
                        "original_file_name": {"type": ["string", "null"]},
                    }),
                    &["content", "truncated", "original_file_name"],
                ),
                a,
                n,
                false,
            ),
            intent(
                "paperless.upload",
                "Upload document",
                "Upload a file to paperless-ngx for consumption. Returns the consumption task id (see paperless.task_status).",
                Permission::Write,
                json!({
                    "type": "object",
                    "properties": {
                        "filename": {"type": "string", "minLength": 1, "maxLength": 255, "pattern": "^[^/\\\\]+$"},
                        "content_base64": {"type": "string", "minLength": 1, "contentEncoding": "base64"},
                        "title": {"type": "string"},
                        "tags": tag_names_schema(),
                        "correspondent": {"type": "string", "description": "Correspondent name; created if missing"},
                        "created": {"type": "string", "description": "Document date, YYYY-MM-DD or RFC 3339"},
                    },
                    "required": ["filename", "content_base64"],
                    "additionalProperties": false,
                }),
                json!({
                    "type": "object",
                    "properties": {"task_id": {"type": "string", "minLength": 1}},
                    "required": ["task_id"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "paperless.tag_document",
                "Tag document",
                "Add tags (by name, created if missing) to a document.",
                Permission::Write,
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "integer", "minimum": 1},
                        "tags": {"type": "array", "items": {"type": "string", "minLength": 1}, "minItems": 1},
                    },
                    "required": ["id", "tags"],
                    "additionalProperties": false,
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "integer"},
                        "tags": {"type": "array", "items": {"type": "string"}, "description": "All tags after the change"},
                    },
                    "required": ["id", "tags"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "paperless.list_tags",
                "List tags",
                "All paperless tags with document counts.",
                Permission::Read,
                empty_input(),
                json!({
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "integer"},
                            "name": {"type": "string"},
                            "document_count": {"type": "integer", "minimum": 0},
                            "is_inbox_tag": {"type": "boolean"},
                        },
                        "required": ["id", "name", "document_count"],
                    },
                }),
                a,
                n,
                false,
            ),
            intent(
                "paperless.delete_document",
                "Delete document",
                "Delete a document (moves it to the paperless trash where enabled).",
                Permission::Destructive,
                id_input("Document id"),
                json!({
                    "type": "object",
                    "properties": {"id": {"type": "integer"}, "deleted": {"const": true}},
                    "required": ["id", "deleted"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "paperless.task_status",
                "Upload status",
                "Status of a consumption task started by paperless.upload; includes the new document id when done.",
                Permission::Read,
                json!({
                    "type": "object",
                    "properties": {"task_id": {"type": "string", "minLength": 1, "maxLength": 64}},
                    "required": ["task_id"],
                    "additionalProperties": false,
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "task_id": {"type": "string"},
                        "status": {"type": "string", "description": "pending | started | success | failure | revoked", "examples": ["pending", "started", "success", "failure"]},
                        "done": {"type": "boolean"},
                        "document_id": {"type": ["integer", "null"]},
                        "url": {"type": ["string", "null"]},
                        "message": {"type": "string"},
                        "filename": {"type": ["string", "null"]},
                    },
                    "required": ["task_id", "status", "done", "document_id", "message"],
                }),
                a,
                n,
                false,
            ),
        ]
    }
}

#[async_trait]
impl Adapter for PaperlessAdapter {
    fn id(&self) -> &str {
        &self.ctx.id
    }
    fn kind(&self) -> &str {
        KIND
    }

    fn intents(&self) -> Vec<IntentDef> {
        self.defs()
    }

    fn events(&self) -> Vec<EventDef> {
        vec![EventDef {
            name: EVENT_DOCUMENT_ADDED.into(),
            description: "A new document was consumed by paperless-ngx.".into(),
            payload_schema: common::schema(doc_schema(
                json!({"content_excerpt": {"type": "string", "description": "First ~2000 chars of the OCR text"}}),
                &["content_excerpt"],
            )),
            node: self.ctx.node_name.clone(),
        }]
    }

    async fn invoke(&self, _ctx: &IntentCtx, intent: &str, input: Value) -> Result<Value> {
        match intent {
            "paperless.search" => self.intent_search(input).await,
            "paperless.get_document" => self.intent_get_document(input).await,
            "paperless.upload" => self.intent_upload(input).await,
            "paperless.tag_document" => self.intent_tag_document(input).await,
            "paperless.list_tags" => self.intent_list_tags().await,
            "paperless.delete_document" => self.intent_delete_document(input).await,
            "paperless.task_status" => self.intent_task_status(input).await,
            _ => Err(OrbitError::not_found(format!(
                "paperless: unknown intent {intent}"
            ))),
        }
    }

    async fn glance(&self) -> Option<Glance> {
        let mut g = Glance {
            service: self.service_name(),
            adapter: self.ctx.id.clone(),
            title: "Paperless".into(),
            updated_ms: now_ms(),
            ..Default::default()
        };
        let latest = self
            .get(
                "/api/documents/",
                &[
                    ("ordering", "-added".into()),
                    ("page_size", "1".into()),
                    ("truncate_content", "true".into()),
                ],
            )
            .await;
        match latest {
            Err(e) => {
                g.level = "error".into();
                g.summary = format!("unreachable: {}", e.message);
            }
            Ok(v) => {
                let total = v.get("count").and_then(|c| c.as_u64()).unwrap_or(0);
                let last_title = v
                    .get("results")
                    .and_then(|r| r.get(0))
                    .and_then(|d| d.get("title"))
                    .and_then(|t| t.as_str())
                    .map(String::from);
                let mut inbox = None;
                if let Ok(tags) = self.tags(false).await {
                    let ids: Vec<String> = tags
                        .iter()
                        .filter(|t| t.is_inbox)
                        .map(|t| t.id.to_string())
                        .collect();
                    if !ids.is_empty() {
                        if let Ok(v) = self
                            .get(
                                "/api/documents/",
                                &[
                                    ("tags__id__in", ids.join(",")),
                                    ("page_size", "1".into()),
                                    ("truncate_content", "true".into()),
                                ],
                            )
                            .await
                        {
                            inbox = v.get("count").and_then(|c| c.as_u64());
                        }
                    }
                }
                g.level = "ok".into();
                g.summary = match inbox {
                    Some(n) => format!(
                        "{} documents · {} in inbox",
                        common::fmt_count(total),
                        common::fmt_count(n)
                    ),
                    None => format!("{} documents", common::fmt_count(total)),
                };
                g.metrics.push(GlanceMetric {
                    label: "Documents".into(),
                    value: common::fmt_count(total),
                });
                if let Some(n) = inbox {
                    g.metrics.push(GlanceMetric {
                        label: "Inbox".into(),
                        value: common::fmt_count(n),
                    });
                }
                if let Some(t) = last_title {
                    g.metrics.push(GlanceMetric {
                        label: "Last added".into(),
                        value: t,
                    });
                }
            }
        }
        Some(g)
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let query = query.trim();
        if query.is_empty() || limit == 0 {
            return Ok(vec![]);
        }
        let (_, docs) = self.search_docs(query, limit.min(50)).await?;
        Ok(docs
            .into_iter()
            .map(|(d, score)| {
                let id = d["id"].as_i64().unwrap_or_default();
                SearchHit {
                    id: format!("paperless:{}:{id}", self.ctx.id),
                    title: d["title"].as_str().unwrap_or_default().to_string(),
                    snippet: d["snippet"].as_str().unwrap_or_default().to_string(),
                    kind: "document".into(),
                    service: self.service_name(),
                    node: self.ctx.node_name.clone(),
                    url: d["url"].as_str().unwrap_or_default().to_string(),
                    score,
                    open_intent: "paperless.get_document".into(),
                    open_input: json!({"id": id}),
                }
            })
            .collect())
    }

    async fn run(self: Arc<Self>) {
        loop {
            match self.poll_once().await {
                Ok(n) if n > 0 => {
                    tracing::info!(adapter = %self.ctx.id, n, "paperless: new documents")
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::debug!(adapter = %self.ctx.id, error = %e, "paperless: poll failed")
                }
            }
            tokio::time::sleep(self.poll).await;
        }
    }
}

#[cfg(test)]
mod tests;
