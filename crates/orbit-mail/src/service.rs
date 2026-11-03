//! The orbit-mail service: owns the database, index and blob store, runs one sync task
//! per account, and answers the API (search, messages, threads, status, events).

use crate::account::{AccountSpec, AuthKind, Mode};
use crate::blobs::BlobStore;
use crate::db::{Db, MessageRow};
use crate::imap::{self, Creds, ImapError, Session};
use crate::index::{IndexDoc, MailIndex, SearchOpts};
use crate::mime::{self, Addr};
use crate::oauth::TokenSource;
use crate::query;
use anyhow::{anyhow, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{broadcast, Notify};

pub const EVENT_MAIL_RECEIVED: &str = "mail.received";
pub const EVENT_SYNC_PROGRESS: &str = "sync.progress";
pub const EVENT_ACCOUNT_ERROR: &str = "account.error";
/// Snippet kept for light-mode messages.
pub const LIGHT_SNIPPET_CHARS: usize = 2048;
/// Preview kept in the database for full-mode messages.
pub const FULL_SNIPPET_CHARS: usize = 300;
/// Default cap for message text returned by `GET /v1/messages/{id}`.
pub const DEFAULT_MAX_CHARS: usize = 20_000;
pub const COMMIT_INTERVAL: Duration = Duration::from_secs(3);

/// An event for `GET /v1/events` (SSE).
#[derive(Debug, Clone, Serialize)]
pub struct ServiceEvent {
    pub name: String,
    pub data: Value,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Counts {
    pub messages: u64,
    pub deleted_on_server: u64,
}

/// `GET /v1/accounts` element.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AccountStatus {
    pub id: String,
    pub email: String,
    pub provider: String,
    pub mode: String,
    /// connecting | backfilling | idle | error
    pub state: String,
    pub progress: Progress,
    pub counts: Counts,
    pub last_sync_ms: Option<i64>,
    pub last_error: Option<String>,
    pub folders: Vec<String>,
    /// Real-time updates: "idle" (IMAP IDLE) or "poll" (every 2 min).
    pub realtime: String,
    /// Backfill paused until this time (daily download cap), if any.
    pub paused_until_ms: Option<i64>,
}

/// A running account: its definition, live status and sync task.
pub struct AccountHandle {
    pub spec: AccountSpec,
    pub fingerprint: String,
    pub status: Mutex<AccountStatus>,
    /// Wakes the sync task (manual sync, shutdown of IDLE).
    pub wake: Notify,
    pub tokens: Option<TokenSource>,
    /// The server mangled a partial FETCH once: fetch whole messages from now on.
    pub no_partial_fetch: std::sync::atomic::AtomicBool,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl AccountHandle {
    pub fn new(spec: AccountSpec) -> Arc<Self> {
        let tokens = (spec.auth == AuthKind::Oauth)
            .then(|| TokenSource::new(&spec.oauth.clone().unwrap_or_default()));
        let status = AccountStatus {
            id: spec.id.clone(),
            email: spec.email.clone(),
            provider: format!("{:?}", spec.provider).to_lowercase(),
            mode: spec.mode.as_str().into(),
            state: "connecting".into(),
            ..Default::default()
        };
        Arc::new(AccountHandle {
            fingerprint: spec.fingerprint(),
            spec,
            status: Mutex::new(status),
            wake: Notify::new(),
            tokens,
            no_partial_fetch: std::sync::atomic::AtomicBool::new(false),
            task: Mutex::new(None),
        })
    }

    pub fn status(&self) -> AccountStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn update(&self, f: impl FnOnce(&mut AccountStatus)) {
        f(&mut self.status.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn stop(&self) {
        if let Some(t) = self.task.lock().unwrap_or_else(|e| e.into_inner()).take() {
            t.abort();
        }
    }

    /// Log in (refreshing the OAuth access token when needed).
    pub async fn open_session(&self) -> Result<Session, ImapError> {
        let spec = &self.spec;
        let creds = match spec.auth {
            AuthKind::Oauth => {
                let t = self
                    .tokens
                    .as_ref()
                    .ok_or_else(|| ImapError::Auth("OAuth credentials missing".into()))?;
                Creds::AccessToken(
                    t.access_token()
                        .await
                        .map_err(|e| ImapError::Auth(e.to_string()))?,
                )
            }
            AuthKind::AppPassword | AuthKind::Password => {
                Creds::Password(spec.password.clone().filter(|p| !p.is_empty()).ok_or_else(
                    || ImapError::Auth("no password configured for this account".into()),
                )?)
            }
        };
        let client = imap::connect(&spec.host(), spec.port(), spec.tls()).await?;
        match imap::login(client, spec, &creds).await {
            Err(e) if e.is_auth() => {
                if let Some(t) = &self.tokens {
                    t.invalidate().await;
                }
                Err(e)
            }
            r => r,
        }
    }
}

/// `POST /v1/search` hit.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Hit {
    pub id: String,
    pub account: String,
    pub date_ms: i64,
    pub from: String,
    pub from_name: String,
    pub to: Vec<String>,
    pub subject: String,
    pub snippet: String,
    pub labels: Vec<String>,
    pub has_attachments: bool,
    pub thread_id: String,
    /// "local" | "server"
    pub source: String,
    pub score: f32,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SearchResponse {
    pub total: usize,
    pub hits: Vec<Hit>,
    /// The fuzzy retry was used.
    pub fuzzy: bool,
    /// Matches by meaning were fused in.
    pub semantic: bool,
    /// Server-side search errors (light-mode fallback), per account.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub server_errors: Vec<String>,
}

/// Messages considered from the semantic side of a search.
const SEMANTIC_CANDIDATES: usize = 50;
/// Cosine below this is not a match; nor is anything this far below the best match.
const SEMANTIC_MIN: f32 = 0.3;
const SEMANTIC_SPREAD: f32 = 0.15;

pub struct Service {
    pub data_dir: PathBuf,
    pub db: Db,
    pub index: MailIndex,
    pub blobs: BlobStore,
    pub events: broadcast::Sender<ServiceEvent>,
    accounts: RwLock<HashMap<String, Arc<AccountHandle>>>,
    accounts_rev: RwLock<String>,
    pub started_ms: i64,
    /// Serializes index writes that must be committed together with an event.
    pub commit_lock: tokio::sync::Mutex<()>,
    /// Semantic search, once [`Service::enable_semantic`] ran.
    pub semantic: std::sync::OnceLock<Arc<crate::semantic::Semantic>>,
}

pub fn label_display(l: &str) -> String {
    let l = l.trim().trim_start_matches('\\');
    if l.eq_ignore_ascii_case("inbox") {
        "Inbox".into()
    } else {
        l.to_string()
    }
}

impl Service {
    /// Open `data_dir` (`state.db`, `index/`, `blobs/`).
    pub fn open(data_dir: &Path) -> Result<Arc<Self>> {
        Self::open_with(data_dir, false)
    }

    /// Open without the index writer (inspection while the service runs).
    pub fn open_readonly(data_dir: &Path) -> Result<Arc<Self>> {
        Self::open_with(data_dir, true)
    }

    fn open_with(data_dir: &Path, readonly: bool) -> Result<Arc<Self>> {
        std::fs::create_dir_all(data_dir)?;
        let db = Db::open(&data_dir.join("state.db"))?;
        let index = if readonly {
            MailIndex::open_readonly(&data_dir.join("index"))?
        } else {
            MailIndex::open(&data_dir.join("index"))?
        };
        let blobs = BlobStore::open(&data_dir.join("blobs"))?;
        let (events, _) = broadcast::channel(1024);
        let svc = Arc::new(Service {
            data_dir: data_dir.to_path_buf(),
            db,
            index,
            blobs,
            events,
            accounts: RwLock::new(HashMap::new()),
            accounts_rev: RwLock::new(String::new()),
            started_ms: orbit_core::now_ms(),
            commit_lock: tokio::sync::Mutex::new(()),
            semantic: std::sync::OnceLock::new(),
        });
        let s = svc.clone();
        tokio::task::spawn_blocking(move || {
            if s.index.recreated {
                if let Err(e) = s.reindex() {
                    tracing::error!("reindex after index recreation failed: {e:#}");
                }
            }
            match s.repair_charsets() {
                Ok(0) => {}
                Ok(n) => tracing::info!(n, "re-decoded messages stored with undecoded charsets"),
                Err(e) => tracing::warn!("charset repair failed: {e:#}"),
            }
        });
        Ok(svc)
    }

    /// Background index commits (batches are committed at least every few seconds).
    pub fn spawn_commit_loop(self: &Arc<Self>) {
        let svc = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(COMMIT_INTERVAL).await;
                let Some(s) = svc.upgrade() else { return };
                if s.index.pending() > 0 {
                    if let Err(e) = s.commit().await {
                        tracing::warn!("index commit failed: {e:#}");
                    }
                }
            }
        });
    }

    pub async fn commit(self: &Arc<Self>) -> Result<()> {
        let _g = self.commit_lock.lock().await;
        let s = self.clone();
        tokio::task::spawn_blocking(move || s.index.commit())
            .await
            .map_err(|e| anyhow!("commit task: {e}"))?
    }

    pub fn emit(&self, name: &str, data: Value) {
        let _ = self.events.send(ServiceEvent {
            name: name.into(),
            data,
        });
    }

    pub fn accounts_rev(&self) -> String {
        self.accounts_rev
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn handle(&self, id: &str) -> Option<Arc<AccountHandle>> {
        self.accounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub fn handles(&self) -> Vec<Arc<AccountHandle>> {
        let mut v: Vec<_> = self
            .accounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        v.sort_by(|a, b| a.spec.id.cmp(&b.spec.id));
        v
    }

    /// Replace the account list (`PUT /v1/accounts`). Unchanged accounts keep running;
    /// changed ones restart; removed ones stop (their data stays, excluded from search).
    pub fn set_accounts(self: &Arc<Self>, specs: Vec<AccountSpec>) -> Result<String> {
        let mut seen = std::collections::HashSet::new();
        for s in &specs {
            s.validate().map_err(|e| anyhow!(e))?;
            if !seen.insert(s.id.clone()) {
                return Err(anyhow!("duplicate account id {}", s.id));
            }
        }
        let ids: Vec<String> = specs.iter().map(|s| s.id.clone()).collect();
        let mut map = self.accounts.write().unwrap_or_else(|e| e.into_inner());
        for (id, h) in map.iter() {
            if !ids.contains(id) {
                tracing::info!(account = %id, "account removed: stopping sync");
                h.stop();
            }
        }
        map.retain(|id, _| ids.contains(id));
        for spec in specs {
            let fp = spec.fingerprint();
            if map
                .get(&spec.id)
                .map(|h| h.fingerprint == fp)
                .unwrap_or(false)
            {
                continue;
            }
            if let Some(old) = map.remove(&spec.id) {
                tracing::info!(account = %spec.id, "account changed: restarting sync");
                old.stop();
            }
            let provider = format!("{:?}", spec.provider).to_lowercase();
            self.db
                .upsert_account(&spec.id, &spec.email, &provider, spec.mode.as_str())?;
            let h = AccountHandle::new(spec);
            self.refresh_counts(&h);
            let task = tokio::spawn(crate::sync::run(self.clone(), h.clone()));
            *h.task.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
            map.insert(h.spec.id.clone(), h);
        }
        drop(map);
        self.db.deactivate_others(&ids)?;
        let mut fps: Vec<String> = self
            .handles()
            .iter()
            .map(|h| format!("{}={}", h.spec.id, h.fingerprint))
            .collect();
        fps.sort();
        let rev = {
            use sha2::Digest;
            hex::encode(&sha2::Sha256::digest(fps.join(",").as_bytes())[..8])
        };
        *self.accounts_rev.write().unwrap_or_else(|e| e.into_inner()) = rev.clone();
        Ok(rev)
    }

    /// Stop every sync task and commit the index.
    pub async fn shutdown(self: &Arc<Self>) {
        let hs: Vec<_> = self
            .accounts
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, h)| h)
            .collect();
        for h in hs {
            h.stop();
        }
        // Give aborted tasks a moment to drop their connections.
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Err(e) = self.commit().await {
            tracing::warn!("final index commit failed: {e:#}");
        }
        let s = self.clone();
        if let Ok(Err(e)) = tokio::task::spawn_blocking(move || s.index.close()).await {
            tracing::warn!("closing the index failed: {e:#}");
        }
    }

    pub fn refresh_counts(&self, h: &AccountHandle) {
        let messages = self.db.count_messages(&h.spec.id).unwrap_or(0);
        let deleted = self.db.count_deleted(&h.spec.id).unwrap_or(0);
        let last = self
            .db
            .account(&h.spec.id)
            .ok()
            .flatten()
            .and_then(|a| a.last_sync_ms);
        h.update(|s| {
            s.counts = Counts {
                messages,
                deleted_on_server: deleted,
            };
            if s.last_sync_ms.is_none() {
                s.last_sync_ms = last;
            }
        });
    }

    pub fn statuses(&self) -> Vec<AccountStatus> {
        self.handles()
            .iter()
            .map(|h| {
                self.refresh_counts(h);
                h.status()
            })
            .collect()
    }

    /// Wake one account's (or every account's) sync task.
    pub fn request_sync(&self, id: Option<&str>) -> Result<usize> {
        let hs: Vec<_> = match id {
            Some(id) => vec![self
                .handle(id)
                .ok_or_else(|| anyhow!("unknown account {id}"))?],
            None => self.handles(),
        };
        for h in &hs {
            h.wake.notify_one();
        }
        Ok(hs.len())
    }

    // ------------------------------------------------------------ indexing

    /// Build the index document for a stored message.
    pub fn index_doc(&self, m: &MessageRow, body: &str, attachment_text: &str) -> IndexDoc {
        let folders = self.db.location_folders(&m.id).unwrap_or_default();
        IndexDoc {
            id: m.id.clone(),
            account: m.account.clone(),
            thread: m.thread_id.clone(),
            date_ms: m.date_ms,
            from: m.from.clone(),
            to: m.to.clone(),
            cc: m.cc.clone(),
            subject: m.subject.clone(),
            body: body.to_string(),
            attachment_names: m
                .attachments
                .iter()
                .filter(|a| !a.filename.is_empty())
                .map(|a| a.filename.clone())
                .collect(),
            attachment_text: attachment_text.to_string(),
            labels: m.labels.clone(),
            has_attachment: m.has_attachments,
            folders,
            deleted: m.deleted_on_server,
            lang: m.lang.clone(),
        }
    }

    /// Re-decode messages stored before their charset was supported (ISO-2022-JP,
    /// Shift_JIS, EUC-KR, …): headers and snippet from the archived blob, or the raw
    /// ISO-2022-JP headers in place for light mode. Returns how many rows changed.
    pub fn repair_charsets(&self) -> Result<u64> {
        let mut n = 0;
        for id in self.db.undecoded_ids()? {
            let Some(old) = self.db.message(&id)? else {
                continue;
            };
            let mut m = old.clone();
            let raw = m.blob.as_ref().and_then(|sha| self.blobs.get(sha).ok());
            match &raw {
                Some(raw) => {
                    let p = mime::parse(raw);
                    m.subject = p.subject;
                    m.from = p.from;
                    m.to = p.to;
                    m.cc = p.cc;
                    m.snippet = mime::preview(&p.text, FULL_SNIPPET_CHARS);
                    m.lang = crate::index::detect_lang(&format!(
                        "{}\n{}",
                        m.subject,
                        mime::truncate_chars(&p.text, 3000)
                    ))
                    .map(String::from);
                }
                None => {
                    m.subject = mime::header_text(&m.subject);
                    m.from.name = mime::header_text(&m.from.name);
                    for a in m.to.iter_mut().chain(m.cc.iter_mut()) {
                        a.name = mime::header_text(&a.name);
                    }
                }
            }
            if m == old {
                continue;
            }
            self.db.put_message(&m)?;
            if let Err(e) = self.reindex_message(&m) {
                tracing::warn!(id = %m.id, "charset repair: reindex: {e:#}");
            }
            n += 1;
        }
        if n > 0 {
            self.index.commit()?;
        }
        Ok(n)
    }

    /// Start semantic search: embed messages through `embedder` in the background.
    pub fn enable_semantic(self: &Arc<Self>, embedder: crate::semantic::Embedder) {
        let sem = crate::semantic::Semantic::new(embedder);
        if self.semantic.set(sem.clone()).is_ok() {
            tokio::spawn(crate::semantic::run(self.clone(), sem));
        }
    }

    /// New mail arrived: embed it soon.
    pub fn semantic_wake(&self) {
        if let Some(s) = self.semantic.get() {
            s.wake.notify_one();
        }
    }

    pub fn semantic_status(&self) -> Option<crate::semantic::SemanticStatus> {
        self.semantic.get().map(|s| s.status())
    }

    /// Plain text of a message for embedding: from the archived blob, else the stored snippet.
    pub(crate) fn body_text(&self, m: &MessageRow) -> String {
        match m.blob.as_ref().and_then(|sha| self.blobs.get(sha).ok()) {
            Some(raw) => mime::parse(&raw).text,
            None => m.snippet.clone(),
        }
    }

    /// Matches by meaning for `node`'s free text that satisfy its filters, best first, plus
    /// every message's similarity (to score keyword hits). `None` when semantic search
    /// can't run (not enabled, nothing indexed yet, Local AI away); keyword search then
    /// works alone.
    async fn semantic_ids(
        self: &Arc<Self>,
        node: &query::Node,
        accounts: &[String],
    ) -> Option<(Vec<(String, f32)>, HashMap<String, f32>)> {
        let sem = self.semantic.get()?;
        let model = {
            let idx = sem.index.read().unwrap();
            if idx.chunks() == 0 {
                return None;
            }
            idx.model.clone()
        };
        let text = node.free_text();
        let (got, v) = match tokio::time::timeout(
            Duration::from_secs(10),
            sem.embedder.embed(&[text], "query"),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                tracing::debug!("semantic search skipped: {e}");
                return None;
            }
            Err(_) => return None,
        };
        if crate::semantic::model_key(&got) != model {
            return None;
        }
        let all = sem.index.read().unwrap().similarities(&v[0]);
        // Weak matches only add noise: keep those close to the best one.
        let best = all.first().map(|c| c.1).unwrap_or(0.0);
        let cands: Vec<(String, f32)> = all
            .iter()
            .take(SEMANTIC_CANDIDATES)
            .filter(|c| c.1 >= SEMANTIC_MIN && c.1 >= best - SEMANTIC_SPREAD)
            .cloned()
            .collect();
        let s = self.clone();
        let ids: Vec<String> = cands.iter().map(|c| c.0.clone()).collect();
        let (filter, accounts2) = (node.without_free_text(), accounts.to_vec());
        let allowed =
            tokio::task::spawn_blocking(move || s.index.filter_ids(&filter, &accounts2, &ids))
                .await
                .ok()?
                .ok()?;
        Some((
            cands
                .into_iter()
                .filter(|c| allowed.contains(&c.0))
                .collect(),
            all.into_iter().collect(),
        ))
    }

    /// Re-derive the index document of a message from its blob (full) or snippet (light).
    pub fn reindex_message(&self, m: &MessageRow) -> Result<()> {
        let (body, att) = match &m.blob {
            Some(sha) => {
                let raw = self.blobs.get(sha)?;
                let p = mime::parse(&raw);
                let att = if m.has_attachments {
                    mime::attachment_text(&raw)
                } else {
                    String::new()
                };
                (p.text, att)
            }
            None => (m.snippet.clone(), String::new()),
        };
        self.index.upsert(&self.index_doc(m, &body, &att))
    }

    /// Rebuild the whole index from the database and the blobs (`orbit-mail reindex`).
    pub fn reindex(&self) -> Result<u64> {
        self.index.delete_all()?;
        let mut after = 0;
        let mut n = 0u64;
        loop {
            let page = self.db.messages_page(after, 500)?;
            if page.is_empty() {
                break;
            }
            for (rowid, m) in page {
                after = rowid;
                if let Err(e) = self.reindex_message(&m) {
                    tracing::warn!(id = %m.id, "reindex: {e:#}");
                    continue;
                }
                n += 1;
                if n.is_multiple_of(2000) {
                    self.index.commit()?;
                    tracing::info!(n, "reindexed");
                }
            }
        }
        self.index.commit()?;
        Ok(n)
    }

    // ------------------------------------------------------------ search

    fn active_accounts(&self) -> Vec<String> {
        // Accounts pushed by the adapter; before the first push (orbit-mail restarted),
        // fall back to the accounts that were active last time.
        let live: Vec<String> = self.handles().iter().map(|h| h.spec.id.clone()).collect();
        if !live.is_empty() {
            return live;
        }
        self.db
            .accounts()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.active)
            .map(|a| a.id)
            .collect()
    }

    pub fn hit_from_row(m: &MessageRow, snippet: String, score: f32, source: &str) -> Hit {
        Hit {
            id: m.id.clone(),
            account: m.account.clone(),
            date_ms: m.date_ms,
            from: m.from.address.clone(),
            from_name: m.from.name.clone(),
            to: m.to.iter().map(Addr::display).collect(),
            subject: m.subject.clone(),
            snippet,
            labels: m.labels.iter().map(|l| label_display(l)).collect(),
            has_attachments: m.has_attachments,
            thread_id: m.thread_id.clone(),
            source: source.into(),
            score,
        }
    }

    /// `POST /v1/search`.
    pub async fn search(
        self: &Arc<Self>,
        q: &str,
        account: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<SearchResponse> {
        self.search_with(q, account, limit, offset, true).await
    }

    /// [`Service::search`]; `semantic: false` uses keywords only.
    pub async fn search_with(
        self: &Arc<Self>,
        q: &str,
        account: Option<&str>,
        limit: usize,
        offset: usize,
        semantic: bool,
    ) -> Result<SearchResponse> {
        let node = query::parse(q)?;
        let mut allowed = self.active_accounts();
        if let Some(a) = account.filter(|a| !a.is_empty()) {
            allowed.retain(|x| x == a);
        }
        let named = node.accounts();
        if !named.is_empty() {
            allowed.retain(|x| named.contains(x));
        }
        let limit = limit.clamp(1, 200);
        // Free-text searches on the first page also match by meaning (fused with keywords).
        let semantic = if semantic && offset == 0 && node.has_free_text() {
            self.semantic_ids(&node, &allowed).await
        } else {
            None
        };
        let kw_limit = if semantic.is_some() {
            limit.max(SEMANTIC_CANDIDATES)
        } else {
            limit
        };
        let s = self.clone();
        let (n2, allowed2) = (node.clone(), allowed.clone());
        let res = tokio::task::spawn_blocking(move || {
            s.index.search(
                &n2,
                &SearchOpts {
                    accounts: allowed2,
                    limit: kw_limit,
                    offset,
                },
            )
        })
        .await??;
        let mut out = SearchResponse {
            total: res.total,
            fuzzy: res.fuzzy,
            semantic: semantic.is_some(),
            ..Default::default()
        };
        let snippets: HashMap<String, String> = res
            .hits
            .iter()
            .map(|h| (h.id.clone(), h.snippet.clone()))
            .collect();
        let ranked: Vec<(String, f32)> = match semantic {
            Some((meaning, sims)) => {
                let kw: Vec<String> = res.hits.iter().map(|h| h.id.clone()).collect();
                let ranked = crate::semantic::rank(&kw, res.fuzzy, &meaning, &sims, SEMANTIC_MIN);
                out.total = out.total.max(ranked.len());
                ranked.into_iter().take(limit).collect()
            }
            None => res.hits.iter().map(|h| (h.id.clone(), h.score)).collect(),
        };
        for (id, score) in ranked {
            if let Some(m) = self.db.message(&id)? {
                let snippet = snippets
                    .get(&id)
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| m.snippet.chars().take(220).collect());
                out.hits
                    .push(Self::hit_from_row(&m, snippet, score, "local"));
            }
        }
        // Light accounts: older mail lives only on the server.
        if offset == 0 && !node.is_empty() {
            let light: Vec<Arc<AccountHandle>> = self
                .handles()
                .into_iter()
                .filter(|h| h.spec.mode == Mode::Light && allowed.contains(&h.spec.id))
                .collect();
            for h in light {
                let cutoff = orbit_core::now_ms() - h.spec.light_days() as i64 * 86_400_000;
                if node
                    .lower_date_bound()
                    .map(|b| b >= cutoff)
                    .unwrap_or(false)
                {
                    continue; // the query only covers the locally kept window
                }
                match tokio::time::timeout(
                    Duration::from_secs(25),
                    crate::sync::server_search(self, &h, &node, q, cutoff, limit),
                )
                .await
                {
                    Ok(Ok(hits)) => {
                        out.total += hits.len();
                        let room = limit.saturating_sub(out.hits.len());
                        out.hits.extend(hits.into_iter().take(room));
                    }
                    Ok(Err(e)) => out.server_errors.push(format!("{}: {e}", h.spec.id)),
                    Err(_) => out
                        .server_errors
                        .push(format!("{}: server search timed out", h.spec.id)),
                }
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------ messages

    /// Raw RFC 5322 bytes: from the blob archive, else fetched from the server.
    pub async fn raw(self: &Arc<Self>, id: &str) -> Result<Vec<u8>> {
        if let Some(loc) = crate::sync::ServerRef::parse(id) {
            let h = self
                .handle(&loc.account)
                .ok_or_else(|| anyhow!("account {} is not configured", loc.account))?;
            return crate::sync::fetch_raw(&h, &loc.folder, loc.uidvalidity, loc.uid)
                .await
                .map_err(|e| anyhow!("{e}"));
        }
        let m = self
            .db
            .message(id)?
            .ok_or_else(|| NotFound(format!("no message {id}")))?;
        if let Some(sha) = &m.blob {
            return Ok(self.blobs.get(sha)?);
        }
        let h = self
            .handle(&m.account)
            .ok_or_else(|| anyhow!("account {} is not configured", m.account))?;
        let mut last = anyhow!("message {id} is not on the server any more");
        for (folder, uidvalidity, uid) in self.db.locations_of(id)? {
            match crate::sync::fetch_raw(&h, &folder, uidvalidity, uid).await {
                Ok(r) => return Ok(r),
                Err(e) => last = anyhow!("{e}"),
            }
        }
        Err(last)
    }

    fn web_url(&self, m: &MessageRow) -> Option<String> {
        let h = self.handle(&m.account);
        let email = h
            .as_ref()
            .map(|h| h.spec.email.clone())
            .or_else(|| self.db.account(&m.account).ok().flatten().map(|a| a.email))?;
        let gmail = h.map(|h| h.spec.is_gmail()).unwrap_or(m.gm_msgid.is_some());
        match (gmail, m.gm_msgid) {
            (true, Some(g)) => Some(format!("https://mail.google.com/mail/u/{email}/#all/{g:x}")),
            _ => None,
        }
    }

    /// `GET /v1/messages/{id}`.
    pub async fn message(self: &Arc<Self>, id: &str, max_chars: usize) -> Result<Value> {
        let (row, source) = match self.db.message(id)? {
            Some(m) => (m, "local"),
            None => {
                let loc = crate::sync::ServerRef::parse(id)
                    .ok_or_else(|| NotFound(format!("no message {id}")))?;
                let raw = self.raw(id).await?;
                (crate::sync::row_from_raw(&loc.account, id, &raw), "server")
            }
        };
        let mut text_source = "archive";
        let (text, attachments) = if row.blob.is_some() || source == "server" {
            let raw = self.raw(id).await?;
            let p = mime::parse(&raw);
            (p.text, p.attachments)
        } else {
            match self.raw(id).await {
                Ok(raw) => {
                    text_source = "server";
                    let p = mime::parse(&raw);
                    (p.text, p.attachments)
                }
                Err(e) => {
                    tracing::debug!(id, "light message not fetchable from the server: {e:#}");
                    text_source = "snippet";
                    (row.snippet.clone(), row.attachments.clone())
                }
            }
        };
        let total = text.chars().count();
        Ok(json!({
            "id": row.id,
            "account": row.account,
            "thread_id": row.thread_id,
            "date_ms": row.date_ms,
            "from": row.from.address,
            "from_name": row.from.name,
            "to": row.to.iter().map(Addr::display).collect::<Vec<_>>(),
            "cc": row.cc.iter().map(Addr::display).collect::<Vec<_>>(),
            "subject": row.subject,
            "message_id": row.message_id,
            "text": mime::truncate_chars(&text, max_chars),
            "text_truncated": total > max_chars,
            "text_source": text_source,
            "attachments": attachments.iter().map(|a| json!({"index": a.index, "filename": a.filename, "mime": a.mime, "size": a.size})).collect::<Vec<_>>(),
            "labels": row.labels.iter().map(|l| label_display(l)).collect::<Vec<_>>(),
            "has_attachments": row.has_attachments || attachments.iter().any(|a| !a.inline),
            "web_url": self.web_url(&row),
            "source": source,
            "deleted_on_server": row.deleted_on_server,
            "size": row.size,
        }))
    }

    /// `GET /v1/messages/{id}/attachments/{index}` → (info, bytes).
    pub async fn attachment(
        self: &Arc<Self>,
        id: &str,
        index: usize,
    ) -> Result<(mime::AttachmentInfo, Vec<u8>)> {
        let raw = self.raw(id).await?;
        tokio::task::spawn_blocking(move || mime::attachment(&raw, index))
            .await?
            .ok_or_else(|| NotFound(format!("message {id} has no attachment {index}")).into())
    }

    /// `GET /v1/threads/{thread_id}`.
    pub fn thread(&self, thread_id: &str) -> Result<Value> {
        let msgs = self.db.thread(thread_id)?;
        if msgs.is_empty() {
            return Err(NotFound(format!("no thread {thread_id}")).into());
        }
        let items: Vec<Hit> = msgs
            .iter()
            .map(|m| Self::hit_from_row(m, m.snippet.chars().take(220).collect(), 0.0, "local"))
            .collect();
        Ok(
            json!({"thread_id": thread_id, "subject": msgs[0].subject, "count": items.len(), "messages": items}),
        )
    }

    /// `orbit-mail stats`.
    pub fn stats(&self) -> Result<Value> {
        let (blobs, blob_bytes) = self.blobs.usage();
        let dir_size = |p: &Path| -> u64 {
            fn rec(p: &Path) -> u64 {
                std::fs::read_dir(p)
                    .map(|rd| {
                        rd.flatten()
                            .map(|e| {
                                if e.path().is_dir() {
                                    rec(&e.path())
                                } else {
                                    e.metadata().map(|m| m.len()).unwrap_or(0)
                                }
                            })
                            .sum()
                    })
                    .unwrap_or(0)
            }
            rec(p)
        };
        let db_bytes: u64 = ["state.db", "state.db-wal"]
            .iter()
            .map(|f| {
                std::fs::metadata(self.data_dir.join(f))
                    .map(|m| m.len())
                    .unwrap_or(0)
            })
            .sum();
        let accounts: Vec<Value> = self
            .db
            .accounts()?
            .into_iter()
            .map(|a| {
                json!({
                    "id": a.id, "email": a.email, "mode": a.mode, "active": a.active, "backfill_done": a.backfill_done,
                    "messages": self.db.count_messages(&a.id).unwrap_or(0),
                    "deleted_on_server": self.db.count_deleted(&a.id).unwrap_or(0),
                })
            })
            .collect();
        Ok(json!({
            "data_dir": self.data_dir.display().to_string(),
            "accounts": accounts,
            "index_docs": self.index.num_docs(),
            "index_bytes": dir_size(&self.data_dir.join("index")),
            "blobs": blobs,
            "blob_bytes": blob_bytes,
            "db_bytes": db_bytes,
        }))
    }
}

/// A not-found error (mapped to HTTP 404).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct NotFound(pub String);
