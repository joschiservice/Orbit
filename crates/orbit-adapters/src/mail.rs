//! `mail` adapter: the agent-side face of the `orbit-mail` service (a separate process on
//! the same node, see `crates/orbit-mail`).
//!
//! Settings (`adapters.mail.settings`, replicated, no secrets):
//!
//! * `base_url` (default `http://127.0.0.1:7480`), `token_secret` (default `mail_api_token`)
//! * `accounts`: `[{id, email, provider: "gmail"|"imap", host?, port?, tls?: "tls"|"starttls",
//!   auth: "app_password"|"oauth"|"password", mode: "full"|"light", light_days?, folders?,
//!   username?, max_download_mb_per_day?, password_secret?, oauth_client_id?,
//!   oauth_client_secret?, oauth_refresh_secret?}]`
//!
//! Secrets (`password_secret`, default `mail_<id>_password`; `oauth_client_secret`, default
//! `mail_<id>_oauth_client_secret`; `oauth_refresh_secret`, default `mail_<id>_oauth_refresh`)
//! are resolved from this node's `secrets.toml` and pushed with the account list
//! (`PUT /v1/accounts`) on start and whenever orbit-mail reports a different account
//! revision (e.g. after it restarted). Config or secret changes rebuild the adapter, which
//! pushes again. orbit-mail keeps the secrets in memory only.
//!
//! `mail.received` events are forwarded from orbit-mail's SSE stream (`GET /v1/events`),
//! reconnecting with backoff.

use crate::common::{self, empty_input, intent, json_response, map_reqwest, parse_input};
use async_trait::async_trait;
use base64::Engine;
use futures::StreamExt;
use orbit_core::{
    now_ms, Adapter, AdapterContext, AdapterFactory, ErrorCode, Event, EventDef, Glance,
    GlanceMetric, IntentCtx, IntentDef, OrbitError, Permission, Result, SearchHit,
};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const KIND: &str = "mail";
pub const EVENT_MAIL_RECEIVED: &str = "mail.received";
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:7480";
pub const DEFAULT_TOKEN_SECRET: &str = "mail_api_token";
/// How often the adapter checks that orbit-mail still has the current account list.
const RECHECK: Duration = Duration::from_secs(30);
/// Largest attachment `mail.to_paperless` uploads.
const MAX_UPLOAD_BYTES: usize = 100 * 1024 * 1024;

pub struct MailFactory;

impl AdapterFactory for MailFactory {
    fn kind(&self) -> &str {
        KIND
    }
    fn build(&self, ctx: AdapterContext) -> anyhow::Result<Arc<dyn Adapter>> {
        Ok(Arc::new(MailAdapter::new(ctx)?))
    }
}

/// An account as configured in the replicated config (secrets by name only).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountDef {
    pub id: String,
    pub email: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<String>,
    pub auth: String,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folders: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_download_mb_per_day: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_insecure: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_refresh_secret: Option<String>,
    /// Token endpoint override (tests).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_token_url: Option<String>,
}

impl AccountDef {
    pub fn password_secret_name(&self) -> String {
        self.password_secret
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("mail_{}_password", self.id))
    }
    pub fn oauth_client_secret_name(&self) -> String {
        self.oauth_client_secret
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("mail_{}_oauth_client_secret", self.id))
    }
    pub fn oauth_refresh_secret_name(&self) -> String {
        self.oauth_refresh_secret
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("mail_{}_oauth_refresh", self.id))
    }
}

pub struct MailAdapter {
    ctx: AdapterContext,
    base: String,
    token_secret: String,
    accounts: Vec<AccountDef>,
    http: reqwest::Client,
    /// Long-lived SSE connection (no overall timeout).
    sse_http: reqwest::Client,
    /// Account revision orbit-mail returned for our last push.
    pushed_rev: Mutex<Option<String>>,
}

impl MailAdapter {
    pub fn new(ctx: AdapterContext) -> anyhow::Result<Self> {
        let s = &ctx.config.settings;
        let base = common::base_url(
            &common::settings_str(s, "base_url").unwrap_or_else(|| DEFAULT_BASE_URL.into()),
            "mail",
        )?;
        let token_secret =
            common::settings_str(s, "token_secret").unwrap_or_else(|| DEFAULT_TOKEN_SECRET.into());
        let accounts: Vec<AccountDef> = match s.get("accounts") {
            None | Some(Value::Null) => vec![],
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|e| anyhow::anyhow!("mail: invalid accounts setting: {e}"))?,
        };
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(90))
            .user_agent(concat!("orbit-mail-adapter/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let sse_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        if ctx.secrets.get_or_env(&token_secret).is_none() {
            tracing::warn!(adapter = %ctx.id, secret = %token_secret, "mail API token secret not set (run `orbit mail setup`)");
        }
        Ok(MailAdapter {
            ctx,
            base,
            token_secret,
            accounts,
            http,
            sse_http,
            pushed_rev: Mutex::new(None),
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

    fn token(&self) -> Result<String> {
        self.ctx.secrets.get_or_env(&self.token_secret).ok_or_else(|| {
            OrbitError::new(ErrorCode::Unauthenticated, format!("mail: API token secret '{}' is not configured on this node (run `orbit mail setup`)", self.token_secret))
        })
    }

    fn request(&self, method: Method, path: &str) -> Result<reqwest::RequestBuilder> {
        Ok(self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(self.token()?))
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let mut r = self.request(method, path)?;
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.map_err(|e| map_reqwest("orbit-mail", e))?;
        json_response("orbit-mail", resp).await
    }

    async fn bytes(&self, path: &str) -> Result<(Vec<u8>, String)> {
        let resp = self
            .request(Method::GET, path)?
            .send()
            .await
            .map_err(|e| map_reqwest("orbit-mail", e))?;
        let status = resp.status();
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(common::map_status("orbit-mail", status, &text));
        }
        let b = resp
            .bytes()
            .await
            .map_err(|e| map_reqwest("orbit-mail", e))?;
        Ok((b.to_vec(), ct))
    }

    /// The account list with secrets resolved (the `PUT /v1/accounts` body).
    pub fn resolved_accounts(&self) -> Vec<Value> {
        let sec = |name: &str| self.ctx.secrets.get_or_env(name).filter(|v| !v.is_empty());
        self.accounts
            .iter()
            .map(|a| {
                let mut v = json!({
                    "id": a.id, "email": a.email,
                    "provider": if a.provider.is_empty() { "gmail" } else { a.provider.as_str() },
                    "auth": if a.auth.is_empty() { "app_password" } else { a.auth.as_str() },
                    "mode": if a.mode.is_empty() { "full" } else { a.mode.as_str() },
                    "host": a.host, "port": a.port, "tls": a.tls, "light_days": a.light_days, "folders": a.folders,
                    "username": a.username, "max_download_mb_per_day": a.max_download_mb_per_day, "allow_insecure": a.allow_insecure,
                });
                let mut missing = vec![];
                if a.auth == "oauth" {
                    let refresh = sec(&a.oauth_refresh_secret_name());
                    if refresh.is_none() {
                        missing.push(a.oauth_refresh_secret_name());
                    }
                    v["oauth"] = json!({
                        "client_id": a.oauth_client_id.clone().unwrap_or_default(),
                        "client_secret": sec(&a.oauth_client_secret_name()).unwrap_or_default(),
                        "refresh_token": refresh.unwrap_or_default(),
                        "token_url": a.oauth_token_url.clone().unwrap_or_default(),
                    });
                } else {
                    match sec(&a.password_secret_name()) {
                        Some(p) => v["password"] = json!(p),
                        None => missing.push(a.password_secret_name()),
                    }
                }
                if !missing.is_empty() {
                    v["config_error"] = json!(format!(
                        "secret {} is not set on node {} (run `orbit mail account add` again)",
                        missing.join(", "),
                        self.ctx.node_name
                    ));
                }
                v
            })
            .collect()
    }

    /// `PUT /v1/accounts`; returns orbit-mail's account revision.
    pub async fn push_accounts(&self) -> Result<String> {
        let body = json!({"accounts": self.resolved_accounts()});
        let r = self.call(Method::PUT, "/v1/accounts", Some(body)).await?;
        let rev = r
            .get("accounts_rev")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        *self.pushed_rev.lock().unwrap() = Some(rev.clone());
        tracing::info!(adapter = %self.ctx.id, accounts = self.accounts.len(), %rev, "mail: pushed accounts to orbit-mail");
        Ok(rev)
    }

    /// Push when orbit-mail does not have our account list (first run, or it restarted).
    pub async fn ensure_pushed(&self) -> Result<bool> {
        let health = self.call(Method::GET, "/v1/health", None).await?;
        let rev = health
            .get("accounts_rev")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let pushed = self.pushed_rev.lock().unwrap().clone();
        if !rev.is_empty() && pushed.as_deref() == Some(rev.as_str()) {
            return Ok(false);
        }
        self.push_accounts().await?;
        Ok(true)
    }

    /// Forward `mail.received` from one SSE connection until it ends.
    pub async fn forward_events_once(&self) -> Result<usize> {
        let resp = self
            .sse_http
            .get(format!("{}/v1/events", self.base))
            .bearer_auth(self.token()?)
            .header("Accept", "text/event-stream")
            .send()
            .await
            .map_err(|e| map_reqwest("orbit-mail", e))?;
        if !resp.status().is_success() {
            let st = resp.status();
            return Err(common::map_status(
                "orbit-mail",
                st,
                &resp.text().await.unwrap_or_default(),
            ));
        }
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut n = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| map_reqwest("orbit-mail", e))?;
            buf.push_str(&String::from_utf8_lossy(&chunk).replace("\r\n", "\n"));
            while let Some(i) = buf.find("\n\n") {
                let block: String = buf.drain(..i + 2).collect();
                let (mut name, mut data) = (String::new(), String::new());
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        name = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("data:") {
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(v.strip_prefix(' ').unwrap_or(v));
                    }
                }
                if name == EVENT_MAIL_RECEIVED {
                    match serde_json::from_str::<Value>(&data) {
                        Ok(payload) => {
                            self.ctx.events.emit(Event::new(
                                EVENT_MAIL_RECEIVED,
                                &self.ctx.node_name,
                                payload,
                            ));
                            n += 1;
                        }
                        Err(e) => tracing::warn!("mail: bad event payload: {e}"),
                    }
                }
            }
        }
        Ok(n)
    }

    async fn sse_loop(self: Arc<Self>) {
        let mut backoff = Duration::from_secs(1);
        loop {
            let started = std::time::Instant::now();
            match self.forward_events_once().await {
                Ok(_) => {
                    tracing::debug!(adapter = %self.ctx.id, "mail: event stream ended; reconnecting")
                }
                Err(e) => {
                    tracing::debug!(adapter = %self.ctx.id, error = %e, "mail: event stream failed")
                }
            }
            if started.elapsed() > Duration::from_secs(60) {
                backoff = Duration::from_secs(1);
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }

    // ------------------------------------------------------------ intents

    async fn intent_search(&self, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct In {
            query: String,
            #[serde(default)]
            account: Option<String>,
            #[serde(default = "default_limit")]
            limit: u64,
            #[serde(default)]
            offset: u64,
        }
        let i: In = parse_input("mail.search", input)?;
        if !(1..=100).contains(&i.limit) {
            return Err(OrbitError::invalid("mail.search: limit must be 1..100"));
        }
        self.call(
            Method::POST,
            "/v1/search",
            Some(json!({"q": i.query, "account": i.account, "limit": i.limit, "offset": i.offset})),
        )
        .await
    }

    async fn intent_get(&self, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct In {
            id: String,
            #[serde(default = "default_max_chars")]
            max_chars: u64,
        }
        let i: In = parse_input("mail.get", input)?;
        validate_id(&i.id)?;
        self.call(
            Method::GET,
            &format!(
                "/v1/messages/{}?max_chars={}",
                i.id,
                i.max_chars.min(1_000_000)
            ),
            None,
        )
        .await
    }

    async fn intent_thread(&self, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct In {
            thread_id: String,
        }
        let i: In = parse_input("mail.thread", input)?;
        validate_id(&i.thread_id)?;
        self.call(Method::GET, &format!("/v1/threads/{}", i.thread_id), None)
            .await
    }

    async fn intent_sync(&self, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct In {
            #[serde(default)]
            account: Option<String>,
        }
        let i: In = parse_input("mail.sync", input)?;
        match i.account.filter(|a| !a.is_empty()) {
            Some(a) => {
                validate_id(&a)?;
                self.call(
                    Method::POST,
                    &format!("/v1/accounts/{a}/sync"),
                    Some(json!({})),
                )
                .await
            }
            None => self.call(Method::POST, "/v1/sync", Some(json!({}))).await,
        }
    }

    async fn intent_to_paperless(&self, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Which {
            All(String),
            Some(Vec<u64>),
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct In {
            id: String,
            #[serde(default)]
            attachments: Option<Which>,
            #[serde(default)]
            include_message: Option<bool>,
        }
        let i: In = parse_input("mail.to_paperless", input)?;
        validate_id(&i.id)?;
        let msg = self
            .call(
                Method::GET,
                &format!("/v1/messages/{}?max_chars=0", i.id),
                None,
            )
            .await?;
        let subject = msg["subject"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string();
        let title = if subject.is_empty() {
            "E-mail".to_string()
        } else {
            subject.clone()
        };
        let created = msg["date_ms"]
            .as_i64()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|d| d.format("%Y-%m-%d").to_string());
        let atts: Vec<Value> = msg["attachments"].as_array().cloned().unwrap_or_default();
        let wanted: Vec<u64> = match &i.attachments {
            Some(Which::All(s)) if s == "all" => {
                atts.iter().filter_map(|a| a["index"].as_u64()).collect()
            }
            Some(Which::All(s)) => {
                return Err(OrbitError::invalid(format!(
                "mail.to_paperless: attachments must be \"all\" or a list of indexes, got {s:?}"
            )))
            }
            Some(Which::Some(v)) => v.clone(),
            // Default: the attachments if there are any, else the message itself.
            None if i.include_message != Some(true) => {
                atts.iter().filter_map(|a| a["index"].as_u64()).collect()
            }
            None => vec![],
        };
        for w in &wanted {
            if !atts.iter().any(|a| a["index"].as_u64() == Some(*w)) {
                return Err(OrbitError::invalid(format!(
                    "mail.to_paperless: message has no attachment {w}"
                )));
            }
        }
        let include_message = i.include_message.unwrap_or(wanted.is_empty());
        if wanted.is_empty() && !include_message {
            return Err(OrbitError::invalid("mail.to_paperless: nothing to upload (no attachments selected and include_message is false)"));
        }
        let mut uploaded = vec![];
        for idx in &wanted {
            let a = atts
                .iter()
                .find(|a| a["index"].as_u64() == Some(*idx))
                .cloned()
                .unwrap_or_default();
            let filename = safe_filename(
                a["filename"].as_str().unwrap_or_default(),
                &format!("attachment-{idx}"),
            );
            let (bytes, _) = self
                .bytes(&format!("/v1/messages/{}/attachments/{idx}", i.id))
                .await?;
            if bytes.len() > MAX_UPLOAD_BYTES {
                return Err(OrbitError::invalid(format!(
                    "mail.to_paperless: {filename} is too large ({} MB)",
                    bytes.len() / 1024 / 1024
                )));
            }
            let t = if wanted.len() > 1 {
                format!("{title} – {filename}")
            } else {
                title.clone()
            };
            let task = self
                .upload(&filename, &bytes, &t, created.as_deref())
                .await?;
            uploaded.push(
                json!({"kind": "attachment", "index": idx, "filename": filename, "task_id": task}),
            );
        }
        if include_message {
            // paperless-ngx consumes .eml natively (with its Tika/Gotenberg integration).
            let (raw, _) = self.bytes(&format!("/v1/messages/{}/raw", i.id)).await?;
            let filename = format!(
                "{}.eml",
                safe_filename(&title, "message")
                    .chars()
                    .take(100)
                    .collect::<String>()
            );
            let task = self
                .upload(&filename, &raw, &title, created.as_deref())
                .await?;
            uploaded.push(json!({"kind": "message", "filename": filename, "task_id": task}));
        }
        let task_ids: Vec<Value> = uploaded.iter().map(|u| u["task_id"].clone()).collect();
        Ok(json!({"id": i.id, "uploaded": uploaded, "task_ids": task_ids}))
    }

    async fn upload(
        &self,
        filename: &str,
        bytes: &[u8],
        title: &str,
        created: Option<&str>,
    ) -> Result<String> {
        let mut input = json!({
            "filename": filename,
            "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
            "title": title,
        });
        if let Some(c) = created {
            input["created"] = json!(c);
        }
        // The user (or an approval/grant) authorized mail.to_paperless; the nested upload
        // is adapter-to-adapter plumbing.
        let out = self
            .ctx
            .invoker
            .invoke(IntentCtx::system(), "paperless.upload", input)
            .await?;
        out.get("task_id")
            .and_then(|t| t.as_str())
            .map(String::from)
            .ok_or_else(|| {
                OrbitError::internal(format!("paperless.upload returned no task_id: {out}"))
            })
    }
}

fn default_limit() -> u64 {
    10
}
fn default_max_chars() -> u64 {
    20_000
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 200
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(OrbitError::invalid(format!("mail: invalid id {id:?}")));
    }
    Ok(())
}

fn safe_filename(name: &str, fallback: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() {
        fallback.to_string()
    } else {
        s
    }
}

// ---------------------------------------------------------------- schemas

fn hit_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": "Message id (pass to mail.get)"},
            "account": {"type": "string"},
            "date_ms": {"type": "integer"},
            "from": {"type": "string", "description": "Sender address"},
            "from_name": {"type": "string"},
            "to": {"type": "array", "items": {"type": "string"}},
            "subject": {"type": "string"},
            "snippet": {"type": "string", "description": "Text around the best match"},
            "labels": {"type": "array", "items": {"type": "string"}},
            "has_attachments": {"type": "boolean"},
            "thread_id": {"type": "string"},
            "source": {"type": "string", "enum": ["local", "server"], "description": "server = found by server-side search (light mode, older mail)"},
        },
        "required": ["id", "account", "date_ms", "from", "subject", "snippet", "source"],
    })
}

fn received_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string"},
            "account": {"type": "string"},
            "date_ms": {"type": "integer"},
            "from": {"type": "string", "description": "Sender address, e.g. landlord@example.com"},
            "from_name": {"type": "string", "description": "Sender display name"},
            "subject": {"type": "string"},
            "snippet": {"type": "string", "description": "Start of the text body (~280 chars)"},
            "labels": {"type": "array", "items": {"type": "string"}},
            "has_attachments": {"type": "boolean"},
        },
        "required": ["id", "account", "date_ms", "from", "from_name", "subject", "snippet", "labels", "has_attachments"],
    })
}

const QUERY_HELP: &str = "Gmail-like syntax: words (all must match, stemmed German/English, typo-tolerant), \"exact phrase\", from:, to:, cc:, subject:, label:/in:, account:, has:attachment, filename:, before:/after: YYYY/MM/DD, newer_than:/older_than: 7d|2w|3m|1y, -exclude, a OR b. `*` alone matches all mail; queries without words return newest first (\"most recent mail\" = `*` with a small limit). Words also match by meaning (other languages, synonyms) once Local AI has indexed the mail, so describe what the mail is about in plain words rather than guessing exact phrasing; operators still filter.";

impl MailAdapter {
    fn defs(&self) -> Vec<IntentDef> {
        let a = &self.ctx.id;
        let n = &self.ctx.node_name;
        vec![
            intent(
                "mail.search",
                "Search email",
                &format!(
                    "Search the user's email (all synced mail accounts) — use for \"find the email from …\", \"when did X write about Y\", invoices or letters that arrived by mail. Returns hits with id, sender, subject, date and a snippet; read one with mail.get. {QUERY_HELP}"
                ),
                Permission::Read,
                json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "minLength": 1, "description": QUERY_HELP},
                        "account": {"type": "string", "description": "Only this mail account id"},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10},
                        "offset": {"type": "integer", "minimum": 0, "default": 0},
                    },
                    "required": ["query"],
                    "additionalProperties": false,
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "total": {"type": "integer", "minimum": 0},
                        "hits": {"type": "array", "items": hit_schema()},
                        "fuzzy": {"type": "boolean", "description": "Typo-tolerant retry was used"},
                    },
                    "required": ["total", "hits"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "mail.get",
                "Read email",
                "Read one email by id (from mail.search or a mail.received event): headers, text body (capped to max_chars), attachment list, labels, thread id and a link to open it in Gmail.",
                Permission::Read,
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "minLength": 1},
                        "max_chars": {"type": "integer", "minimum": 0, "maximum": 1000000, "default": 20000},
                    },
                    "required": ["id"],
                    "additionalProperties": false,
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"}, "account": {"type": "string"}, "thread_id": {"type": "string"},
                        "date_ms": {"type": "integer"}, "from": {"type": "string"}, "from_name": {"type": "string"},
                        "to": {"type": "array", "items": {"type": "string"}}, "cc": {"type": "array", "items": {"type": "string"}},
                        "subject": {"type": "string"}, "text": {"type": "string"}, "text_truncated": {"type": "boolean"},
                        "attachments": {"type": "array", "items": {"type": "object", "properties": {
                            "index": {"type": "integer"}, "filename": {"type": "string"}, "mime": {"type": "string"}, "size": {"type": "integer"}}}},
                        "labels": {"type": "array", "items": {"type": "string"}},
                        "web_url": {"type": ["string", "null"], "description": "Gmail web link (Gmail accounts)"},
                        "source": {"type": "string", "enum": ["local", "server"]},
                        "deleted_on_server": {"type": "boolean"},
                    },
                    "required": ["id", "account", "subject", "from", "text", "attachments"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "mail.thread",
                "Read email thread",
                "All messages of a conversation (thread_id from mail.search or mail.get), oldest first, with snippets.",
                Permission::Read,
                json!({
                    "type": "object",
                    "properties": {"thread_id": {"type": "string", "minLength": 1}},
                    "required": ["thread_id"],
                    "additionalProperties": false,
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "thread_id": {"type": "string"}, "subject": {"type": "string"}, "count": {"type": "integer"},
                        "messages": {"type": "array", "items": hit_schema()},
                    },
                    "required": ["thread_id", "messages"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "mail.accounts",
                "Mail accounts",
                "Status of the synced mail accounts: state (connecting, backfilling, idle, error), progress, message counts, last sync, last error, mode.",
                Permission::Read,
                empty_input(),
                json!({
                    "type": "object",
                    "properties": {"accounts": {"type": "array", "items": {"type": "object", "properties": {
                        "id": {"type": "string"}, "email": {"type": "string"}, "mode": {"type": "string"},
                        "state": {"type": "string", "enum": ["connecting", "backfilling", "idle", "error"]},
                        "progress": {"type": "object", "properties": {"done": {"type": "integer"}, "total": {"type": "integer"}}},
                        "counts": {"type": "object"}, "last_sync_ms": {"type": ["integer", "null"]}, "last_error": {"type": ["string", "null"]},
                    }}}},
                    "required": ["accounts"],
                }),
                a,
                n,
                false,
            ),
            intent(
                "mail.sync",
                "Sync mail now",
                "Ask orbit-mail to check for new mail now (one account or all). Read-only towards the mailbox.",
                Permission::Write,
                json!({
                    "type": "object",
                    "properties": {"account": {"type": "string", "description": "Account id (default: all)"}},
                    "additionalProperties": false,
                }),
                json!({"type": "object", "properties": {"requested": {"type": "integer"}}, "required": ["requested"]}),
                a,
                n,
                false,
            ),
            intent(
                "mail.to_paperless",
                "Send email to Paperless",
                "Archive an email in paperless-ngx: upload its attachments (default: all of them) and/or the message itself as .eml (include_message; the default when it has no attachments). Titles come from the subject. Returns the paperless consumption task ids.",
                Permission::Write,
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "minLength": 1, "description": "Message id"},
                        "attachments": {
                            "oneOf": [
                                {"type": "string", "const": "all"},
                                {"type": "array", "items": {"type": "integer", "minimum": 0}},
                            ],
                            "description": "\"all\" or attachment indexes (from mail.get)",
                        },
                        "include_message": {"type": "boolean", "description": "Also upload the message as .eml"},
                    },
                    "required": ["id"],
                    "additionalProperties": false,
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "uploaded": {"type": "array", "items": {"type": "object", "properties": {
                            "kind": {"type": "string", "enum": ["attachment", "message"]}, "filename": {"type": "string"}, "task_id": {"type": "string"}}}},
                        "task_ids": {"type": "array", "items": {"type": "string"}},
                    },
                    "required": ["uploaded", "task_ids"],
                }),
                a,
                n,
                false,
            ),
        ]
    }
}

#[async_trait]
impl Adapter for MailAdapter {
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
            name: EVENT_MAIL_RECEIVED.into(),
            description: "A new email arrived in one of the synced mail accounts (not emitted for older mail found during the initial sync). Payload: sender (from, from_name), subject, snippet of the text, labels, has_attachments, id for mail.get.".into(),
            payload_schema: common::schema(received_schema()),
            node: self.ctx.node_name.clone(),
        }]
    }

    async fn invoke(&self, _ctx: &IntentCtx, intent: &str, input: Value) -> Result<Value> {
        match intent {
            "mail.search" => self.intent_search(input).await,
            "mail.get" => self.intent_get(input).await,
            "mail.thread" => self.intent_thread(input).await,
            "mail.accounts" => self.call(Method::GET, "/v1/accounts", None).await,
            "mail.sync" => self.intent_sync(input).await,
            "mail.to_paperless" => self.intent_to_paperless(input).await,
            _ => Err(OrbitError::not_found(format!(
                "mail: unknown intent {intent}"
            ))),
        }
    }

    async fn glance(&self) -> Option<Glance> {
        let mut g = Glance {
            service: self.service_name(),
            adapter: self.ctx.id.clone(),
            title: "Mail".into(),
            updated_ms: now_ms(),
            ..Default::default()
        };
        match self.call(Method::GET, "/v1/accounts", None).await {
            Err(e) => {
                g.level = "error".into();
                g.summary = format!("orbit-mail unreachable: {}", e.message);
            }
            Ok(v) => {
                let accounts = v["accounts"].as_array().cloned().unwrap_or_default();
                let total: u64 = accounts
                    .iter()
                    .filter_map(|a| a["counts"]["messages"].as_u64())
                    .sum();
                let errors: Vec<&Value> =
                    accounts.iter().filter(|a| a["state"] == "error").collect();
                let syncing: Vec<&Value> = accounts
                    .iter()
                    .filter(|a| a["state"] == "backfilling" || a["state"] == "connecting")
                    .collect();
                let state = if !errors.is_empty() {
                    format!("{} with errors", errors.len())
                } else if !syncing.is_empty() {
                    let (d, t) = syncing.iter().fold((0u64, 0u64), |(d, t), a| {
                        (
                            d + a["progress"]["done"].as_u64().unwrap_or(0),
                            t + a["progress"]["total"].as_u64().unwrap_or(0),
                        )
                    });
                    if t > 0 {
                        format!("syncing {}%", d * 100 / t.max(1))
                    } else {
                        "syncing".into()
                    }
                } else {
                    "up to date".into()
                };
                g.level = if !errors.is_empty() {
                    "error".into()
                } else if accounts.is_empty() {
                    "warn".into()
                } else {
                    "ok".into()
                };
                g.summary = if accounts.is_empty() {
                    "no accounts (orbit mail account add)".into()
                } else {
                    format!(
                        "{} account{} · {} messages · {state}",
                        accounts.len(),
                        if accounts.len() == 1 { "" } else { "s" },
                        common::fmt_count(total)
                    )
                };
                g.metrics.push(GlanceMetric {
                    label: "Messages".into(),
                    value: common::fmt_count(total),
                });
                for a in &accounts {
                    let st = a["state"].as_str().unwrap_or("?");
                    let value = match st {
                        "backfilling" => format!(
                            "backfilling {}/{}",
                            common::fmt_count(a["progress"]["done"].as_u64().unwrap_or(0)),
                            common::fmt_count(a["progress"]["total"].as_u64().unwrap_or(0))
                        ),
                        "error" => format!("error: {}", a["last_error"].as_str().unwrap_or("")),
                        other => other.to_string(),
                    };
                    g.metrics.push(GlanceMetric {
                        label: a["email"].as_str().unwrap_or_default().to_string(),
                        value,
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
        let r = self
            .call(
                Method::POST,
                "/v1/search",
                Some(json!({"q": query, "limit": limit.min(50)})),
            )
            .await?;
        Ok(r["hits"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|h| {
                let id = h["id"].as_str().unwrap_or_default().to_string();
                let from = if h["from_name"].as_str().unwrap_or_default().is_empty() {
                    h["from"].as_str()
                } else {
                    h["from_name"].as_str()
                };
                let snippet = h["snippet"].as_str().unwrap_or_default();
                let raw = h["score"].as_f64().unwrap_or(0.0);
                SearchHit {
                    id: format!("mail:{id}"),
                    title: h["subject"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("(no subject)")
                        .to_string(),
                    snippet: format!("{} — {snippet}", from.unwrap_or_default()),
                    kind: "email".into(),
                    service: self.service_name(),
                    node: self.ctx.node_name.clone(),
                    url: String::new(),
                    score: if raw > 0.0 {
                        (raw / (raw + 10.0)).min(0.95)
                    } else {
                        0.3
                    },
                    open_intent: "mail.get".into(),
                    open_input: json!({"id": id}),
                }
            })
            .collect())
    }

    async fn run(self: Arc<Self>) {
        struct Abort(tokio::task::JoinHandle<()>);
        impl Drop for Abort {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _sse = Abort(tokio::spawn(self.clone().sse_loop()));
        let mut backoff = Duration::from_secs(2);
        loop {
            match self.ensure_pushed().await {
                Ok(_) => {
                    backoff = Duration::from_secs(2);
                    tokio::time::sleep(RECHECK).await;
                }
                Err(e) => {
                    tracing::debug!(adapter = %self.ctx.id, error = %e, "mail: orbit-mail not reachable");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(RECHECK);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
