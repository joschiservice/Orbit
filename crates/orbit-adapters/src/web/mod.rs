//! Built-in `web` adapter: `web.fetch`.
//!
//! Settings: `min_interval_secs` (default 900), `user_agent`
//! (default `OrbitBot/0.1 (+personal; respects robots.txt)`).
//!
//! * robots.txt is honoured for the UA's product token (cached per origin for 1 h;
//!   missing/4xx → allow all; 5xx → disallow all, cached 10 min).
//! * At most one real fetch per URL per `min_interval_secs`; inside the window the cached
//!   result is returned with `cached: true`. The cache (page body + extracted text) is
//!   persisted in kv namespace `web:<instance>` so restarts keep it. The cache is per URL,
//!   so different selectors on the same URL share one fetch.
//! * Redirects: max 5. Timeout 20 s. Body capped at 5 MB.

pub mod html;
pub mod robots;

use crate::common::{self, intent, map_reqwest, map_status, parse_input, truncate_chars};
use async_trait::async_trait;
use orbit_core::{
    now_ms, Adapter, AdapterContext, AdapterFactory, IntentCtx, IntentDef, OrbitError, Permission,
    Result,
};
use robots::Robots;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Digest;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const KIND: &str = "web";
pub const DEFAULT_USER_AGENT: &str = "OrbitBot/0.1 (+personal; respects robots.txt)";
pub const MAX_BODY_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_TEXT_CHARS: usize = 50_000;
const ROBOTS_TTL: Duration = Duration::from_secs(3600);
const ROBOTS_ERROR_TTL: Duration = Duration::from_secs(600);
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);

pub struct WebFactory;

impl AdapterFactory for WebFactory {
    fn kind(&self) -> &str {
        KIND
    }
    fn build(&self, ctx: AdapterContext) -> anyhow::Result<Arc<dyn Adapter>> {
        Ok(Arc::new(WebAdapter::new(ctx)?))
    }
}

/// Persisted per-URL cache entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    url: String,
    status: u16,
    fetched_ms: i64,
    title: String,
    text: String,
    /// Raw HTML body (None for non-HTML text responses), used to evaluate selectors.
    html: Option<String>,
}

/// (fetched at, ttl, parsed rules) per origin.
type RobotsEntry = (Instant, Duration, Arc<Robots>);

pub struct WebAdapter {
    ctx: AdapterContext,
    min_interval: Duration,
    user_agent: String,
    agent_token: String,
    http: reqwest::Client,
    robots: Mutex<HashMap<String, RobotsEntry>>,
    locks: tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// sha256 hex of the normalized text (lowercased, whitespace collapsed).
pub fn content_hash(text: &str) -> String {
    let norm = text
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    hex::encode(sha2::Sha256::digest(norm.as_bytes()))
}

impl WebAdapter {
    pub fn new(ctx: AdapterContext) -> anyhow::Result<Self> {
        let s = &ctx.config.settings;
        let min_interval =
            Duration::from_secs(common::settings_u64(s, "min_interval_secs").unwrap_or(900));
        let user_agent =
            common::settings_str(s, "user_agent").unwrap_or_else(|| DEFAULT_USER_AGENT.into());
        let agent_token = user_agent
            .split(['/', ' '])
            .next()
            .unwrap_or("OrbitBot")
            .to_string();
        let http = reqwest::Client::builder()
            .user_agent(user_agent.clone())
            .redirect(reqwest::redirect::Policy::limited(5))
            .connect_timeout(Duration::from_secs(10))
            .timeout(FETCH_TIMEOUT)
            .build()?;
        Ok(WebAdapter {
            ctx,
            min_interval,
            user_agent,
            agent_token,
            http,
            robots: Mutex::new(HashMap::new()),
            locks: tokio::sync::Mutex::new(HashMap::new()),
        })
    }

    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    fn kv_namespace(&self) -> String {
        format!("web:{}", self.ctx.id)
    }

    fn cache_key(url: &str) -> String {
        hex::encode(sha2::Sha256::digest(url.as_bytes()))
    }

    async fn robots_for(&self, url: &url::Url) -> Result<Arc<Robots>> {
        let origin = url.origin().ascii_serialization();
        if let Some((at, ttl, r)) = self.robots.lock().unwrap().get(&origin) {
            if at.elapsed() < *ttl {
                return Ok(r.clone());
            }
        }
        let robots_url = format!("{origin}/robots.txt");
        let (robots, ttl) = match self.http.get(&robots_url).send().await {
            Err(e) => return Err(map_reqwest("web", e)),
            Ok(resp) => {
                let st = resp.status();
                if st.is_success() {
                    let body = read_capped(resp, 512 * 1024)
                        .await
                        .map(|(b, _)| b)
                        .unwrap_or_default();
                    (Robots::parse(&String::from_utf8_lossy(&body)), ROBOTS_TTL)
                } else if st.is_server_error() {
                    (Robots::disallow_all(), ROBOTS_ERROR_TTL)
                } else {
                    (Robots::allow_all(), ROBOTS_TTL)
                }
            }
        };
        let robots = Arc::new(robots);
        self.robots
            .lock()
            .unwrap()
            .insert(origin, (Instant::now(), ttl, robots.clone()));
        Ok(robots)
    }

    async fn lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().await;
        locks.retain(|_, l| Arc::strong_count(l) > 1);
        locks.entry(key.to_string()).or_default().clone()
    }

    pub async fn fetch(&self, raw_url: &str, selector: Option<&str>) -> Result<Value> {
        let mut url = url::Url::parse(raw_url.trim())
            .map_err(|e| OrbitError::invalid(format!("web.fetch: invalid url: {e}")))?;
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err(OrbitError::invalid(
                "web.fetch: only http and https URLs are supported",
            ));
        }
        if url.host_str().unwrap_or_default().is_empty() {
            return Err(OrbitError::invalid("web.fetch: url has no host"));
        }
        url.set_fragment(None);
        let selector = selector
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if let Some(s) = &selector {
            html::parse_selector(s)
                .map_err(|e| OrbitError::invalid(format!("web.fetch: invalid selector: {e}")))?;
        }
        let url_s = url.to_string();
        let key = Self::cache_key(&url_s);
        let ns = self.kv_namespace();
        let lock = self.lock_for(&key).await;
        let _guard = lock.lock().await;

        if let Some(entry) = self
            .ctx
            .kv
            .get(&ns, &key)
            .await
            .and_then(|v| serde_json::from_value::<CacheEntry>(v).ok())
        {
            let age_ms = now_ms() - entry.fetched_ms;
            if age_ms >= 0 && (age_ms as u128) < self.min_interval.as_millis() {
                tracing::debug!(url = %url_s, age_ms, "web.fetch: serving cache");
                return output(entry, selector, true).await;
            }
        }

        let robots = self.robots_for(&url).await?;
        let path = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_string(),
        };
        if !robots.allowed(&self.agent_token, &path) {
            return Err(OrbitError::denied(format!(
                "web.fetch: {url_s} is disallowed by robots.txt for {}",
                self.agent_token
            )));
        }

        let resp = self
            .http
            .get(url.clone())
            .header(
                "Accept",
                "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5",
            )
            .send()
            .await
            .map_err(|e| map_reqwest("web", e))?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !status.is_success() {
            let body = read_capped(resp, 4096)
                .await
                .map(|(b, _)| b)
                .unwrap_or_default();
            return Err(map_status("web", status, &String::from_utf8_lossy(&body)));
        }
        let mut is_html = content_type.is_empty()
            || content_type.contains("html")
            || content_type.contains("xml");
        let is_text = content_type.starts_with("text/") || content_type.contains("json");
        if !is_html && !is_text {
            return Err(OrbitError::invalid(format!(
                "web.fetch: unsupported content type {content_type}"
            )));
        }
        let (body, truncated) = read_capped(resp, MAX_BODY_BYTES).await?;
        if truncated {
            tracing::warn!(url = %url_s, "web.fetch: body truncated at 5 MB");
        }
        let body = String::from_utf8_lossy(&body).into_owned();
        if !is_html && content_type.starts_with("text/plain") && looks_like_html(&body) {
            is_html = true;
        }
        let entry = if is_html {
            let ex = tokio::task::spawn_blocking(move || {
                let ex = html::extract(&body, None);
                (ex, body)
            })
            .await
            .map_err(|e| OrbitError::internal(format!("web.fetch: {e}")))?;
            CacheEntry {
                url: url_s.clone(),
                status: status.as_u16(),
                fetched_ms: now_ms(),
                title: ex.0.title,
                text: truncate_chars(&ex.0.text, MAX_TEXT_CHARS),
                html: Some(ex.1),
            }
        } else {
            CacheEntry {
                url: url_s.clone(),
                status: status.as_u16(),
                fetched_ms: now_ms(),
                title: String::new(),
                text: truncate_chars(&html::normalize_lines(&body), MAX_TEXT_CHARS),
                html: None,
            }
        };
        self.ctx
            .kv
            .put(&ns, &key, serde_json::to_value(&entry)?)
            .await;
        tracing::info!(url = %url_s, status = entry.status, chars = entry.text.len(), "web.fetch");
        output(entry, selector, false).await
    }

    fn defs(&self) -> Vec<IntentDef> {
        vec![intent(
            "web.fetch",
            "Fetch web page",
            "Fetch a web page and return its readable text (and the text of a CSS-selected region). \
             Respects robots.txt; at most one real fetch per URL per interval, otherwise the cached result is returned.",
            Permission::Read,
            json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "format": "uri", "pattern": "^https?://", "description": "http(s) URL"},
                    "selector": {"type": "string", "description": "CSS selector of the region to watch (default: whole page)"},
                },
                "required": ["url"],
                "additionalProperties": false,
            }),
            json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "status": {"type": "integer", "description": "HTTP status of the (possibly cached) fetch"},
                    "title": {"type": "string"},
                    "text": {"type": "string", "description": "Readable page text, max 50k chars"},
                    "region_text": {"type": "string", "description": "Text of elements matching selector (equals text without selector)"},
                    "hash": {"type": "string", "pattern": "^[0-9a-f]{64}$", "description": "sha256 of normalized region_text"},
                    "fetched_ms": {"type": "integer", "description": "Unix ms of the real fetch"},
                    "cached": {"type": "boolean"},
                },
                "required": ["url", "status", "title", "text", "region_text", "hash", "fetched_ms", "cached"],
            }),
            &self.ctx.id,
            &self.ctx.node_name,
            false,
        )]
    }
}

async fn output(entry: CacheEntry, selector: Option<String>, cached: bool) -> Result<Value> {
    let region = match (&selector, &entry.html) {
        (Some(sel), Some(h)) => {
            let (sel, h) = (sel.clone(), h.clone());
            tokio::task::spawn_blocking(move || {
                let s = html::parse_selector(&sel).map_err(|e| {
                    OrbitError::invalid(format!("web.fetch: invalid selector: {e}"))
                })?;
                Ok::<_, OrbitError>(html::extract(&h, Some(&s)).region.unwrap_or_default())
            })
            .await
            .map_err(|e| OrbitError::internal(format!("web.fetch: {e}")))??
        }
        _ => entry.text.clone(),
    };
    let region = truncate_chars(&region, MAX_TEXT_CHARS);
    Ok(json!({
        "url": entry.url,
        "status": entry.status,
        "title": entry.title,
        "text": entry.text,
        "hash": content_hash(&region),
        "region_text": region,
        "fetched_ms": entry.fetched_ms,
        "cached": cached,
    }))
}

fn looks_like_html(body: &str) -> bool {
    let head: String = body
        .trim_start()
        .chars()
        .take(64)
        .collect::<String>()
        .to_ascii_lowercase();
    head.starts_with("<!doctype html") || head.starts_with("<html")
}

/// Read a body up to `cap` bytes. Returns (bytes, truncated).
async fn read_capped(mut resp: reqwest::Response, cap: usize) -> Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| map_reqwest("web", e))? {
        if out.len() + chunk.len() > cap {
            out.extend_from_slice(&chunk[..cap - out.len()]);
            return Ok((out, true));
        }
        out.extend_from_slice(&chunk);
    }
    Ok((out, false))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchIn {
    url: String,
    #[serde(default)]
    selector: Option<String>,
}

#[async_trait]
impl Adapter for WebAdapter {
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
            "web.fetch" => {
                let i: FetchIn = parse_input("web.fetch", input)?;
                self.fetch(&i.url, i.selector.as_deref()).await
            }
            _ => Err(OrbitError::not_found(format!(
                "web: unknown intent {intent}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests;
