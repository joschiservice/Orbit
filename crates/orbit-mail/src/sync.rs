//! Per-account sync engine.
//!
//! * Gmail: syncs only All Mail (found by its SPECIAL-USE `\All` attribute) and uses
//!   `X-GM-MSGID` (stable id, dedupe across labels), `X-GM-THRID` (thread) and
//!   `X-GM-LABELS` (labels). IDLE runs on INBOX; after a wake-up, All Mail is fetched.
//! * Generic IMAP: configured folders (default INBOX + the `\Sent` folder); messages are
//!   located by folder + UIDVALIDITY + UID and deduplicated by Message-ID.
//!
//! Incremental sync tracks UIDVALIDITY/UIDNEXT per folder and, when the server supports
//! CONDSTORE, HIGHESTMODSEQ for flag/label changes. A UIDVALIDITY change resyncs that
//! folder (re-found messages keep their ids). The initial backfill walks each folder
//! newest-first in batches, resumable after a restart, within a daily download cap.
//! `mail.received` is emitted only for messages whose UID is at or above the folder's
//! baseline (its UIDNEXT when the folder was first seen), so backfilled history never
//! produces events.
//!
//! Read-only: EXAMINE, `BODY.PEEK[]`, never STORE/EXPUNGE, so syncing never marks mail
//! as read.

use crate::account::Mode;
use crate::db::{FolderRow, MessageRow};
use crate::imap::{self, FetchedMsg, ImapError, ServerInfo, Session};
use crate::mime;
use crate::query::{self, Node};
use crate::service::{
    label_display, AccountHandle, Hit, Service, EVENT_ACCOUNT_ERROR, EVENT_MAIL_RECEIVED,
    EVENT_SYNC_PROGRESS,
};
use serde_json::json;
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Messages per backfill batch.
pub const BATCH: usize = 50;
/// Bytes per body FETCH command.
const CHUNK_BYTES: u64 = 8 * 1024 * 1024;
/// Light mode downloads at most this much of each message.
pub const LIGHT_PARTIAL_BYTES: u32 = 65_536;
/// Re-issue IDLE this often.
pub const IDLE_REISSUE: Duration = Duration::from_secs(25 * 60);
/// Poll interval without IDLE.
pub const POLL_INTERVAL: Duration = Duration::from_secs(120);
/// During the backfill, check for new mail this often.
const INCREMENTAL_EVERY: Duration = Duration::from_secs(30);
/// Expunge detection (UID SEARCH ALL vs known UIDs).
const EXPUNGE_EVERY: Duration = Duration::from_secs(10 * 60);
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// New mail older than this (by INTERNALDATE) produces no event (e.g. after downtime).
const EVENT_MAX_AGE_MS: i64 = 48 * 3600 * 1000;

fn short_hash(s: &str) -> String {
    hex::encode(&sha2::Sha256::digest(s.as_bytes())[..8])
}

/// Compress sorted UIDs into an IMAP sequence set ("1:5,7,9:12").
pub fn uid_set(uids: &[u32]) -> String {
    let mut v: Vec<u32> = uids.to_vec();
    v.sort_unstable();
    v.dedup();
    let mut out: Vec<String> = vec![];
    let mut i = 0;
    while i < v.len() {
        let start = v[i];
        let mut end = start;
        while i + 1 < v.len() && v[i + 1] == end + 1 {
            i += 1;
            end = v[i];
        }
        out.push(if start == end {
            start.to_string()
        } else {
            format!("{start}:{end}")
        });
        i += 1;
    }
    out.join(",")
}

fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

fn imap_date(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| d.format("%d-%b-%Y").to_string())
        .unwrap_or_default()
}

/// A message that only exists on the server (light-mode server search hit).
#[derive(Debug, Clone, PartialEq)]
pub struct ServerRef {
    pub account: String,
    pub folder: String,
    pub uidvalidity: u32,
    pub uid: u32,
}

impl ServerRef {
    /// `<account>.s<uidvalidity>.<uid>.<hex folder>`
    pub fn id(&self) -> String {
        format!(
            "{}.s{}.{}.{}",
            self.account,
            self.uidvalidity,
            self.uid,
            hex::encode(self.folder.as_bytes())
        )
    }
    pub fn parse(id: &str) -> Option<ServerRef> {
        let p: Vec<&str> = id.split('.').collect();
        if p.len() != 4 || !crate::account::valid_id(p[0]) {
            return None;
        }
        Some(ServerRef {
            account: p[0].into(),
            uidvalidity: p[1].strip_prefix('s')?.parse().ok()?,
            uid: p[2].parse().ok()?,
            folder: String::from_utf8(hex::decode(p[3]).ok()?).ok()?,
        })
    }
}

/// A message row for raw bytes that are not stored (server-only messages).
pub fn row_from_raw(account: &str, id: &str, raw: &[u8]) -> MessageRow {
    let p = mime::parse(raw);
    MessageRow {
        id: id.into(),
        account: account.into(),
        message_id: p.message_id.clone(),
        thread_id: String::new(),
        date_ms: p.date_ms.unwrap_or(0),
        from: p.from.clone(),
        to: p.to.clone(),
        cc: p.cc.clone(),
        subject: p.subject.clone(),
        snippet: mime::preview(&p.text, crate::service::FULL_SNIPPET_CHARS),
        has_attachments: p.has_attachments(),
        attachments: p.attachments.clone(),
        size: raw.len() as u64,
        ..Default::default()
    }
}

// ---------------------------------------------------------------- account loop

/// Run an account forever: connect, sync, idle; reconnect with exponential backoff.
pub async fn run(svc: Arc<Service>, h: Arc<AccountHandle>) {
    let mut backoff = Duration::from_secs(2);
    loop {
        if let Some(err) = h.spec.config_error.clone() {
            set_error(&svc, &h, &err);
            tokio::select! {
                _ = h.wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(600)) => {}
            }
            continue;
        }
        h.update(|s| s.state = "connecting".into());
        let started = Instant::now();
        let r = session(&svc, &h).await;
        if started.elapsed() > Duration::from_secs(120) {
            backoff = Duration::from_secs(2);
        }
        let e = match r {
            Ok(()) => continue,
            Err(e) => e,
        };
        set_error(&svc, &h, &e.to_string());
        let wait = if e.is_auth() {
            // Do not hammer the login (Google may lock the account): wait for a fix.
            Duration::from_secs(15 * 60)
        } else if e.is_throttled() {
            backoff.max(Duration::from_secs(60))
        } else {
            backoff
        };
        tracing::warn!(account = %h.spec.id, error = %e, retry_in = ?wait, "sync failed");
        tokio::select! {
            _ = h.wake.notified(), if !e.is_throttled() => {}
            _ = tokio::time::sleep(wait) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(if e.is_throttled() {
            1800
        } else {
            300
        }));
    }
}

fn set_error(svc: &Service, h: &AccountHandle, err: &str) {
    h.update(|s| {
        s.state = "error".into();
        s.last_error = Some(err.to_string());
    });
    svc.emit(
        EVENT_ACCOUNT_ERROR,
        json!({"account": h.spec.id, "error": err}),
    );
}

/// Folders to sync and their labels.
struct FolderPlan {
    folders: Vec<String>,
    labels: HashMap<String, String>,
    idle_folder: String,
}

async fn plan_folders(sess: &mut Session, h: &AccountHandle) -> Result<FolderPlan, ImapError> {
    let list = imap::list_folders(sess).await?;
    if h.spec.is_gmail() {
        let all = imap::all_mail_folder(&list).ok_or_else(|| {
            ImapError::Protocol("Gmail's All Mail folder (\\All) was not found; check that it is shown in IMAP (Gmail settings → Labels → Show in IMAP)".into())
        })?;
        return Ok(FolderPlan {
            folders: vec![all],
            labels: HashMap::new(),
            idle_folder: "INBOX".into(),
        });
    }
    let sent = imap::sent_folder(&list);
    let folders: Vec<String> = match &h.spec.folders {
        Some(f) if !f.is_empty() => f.clone(),
        _ => {
            let mut f = vec!["INBOX".to_string()];
            if let Some(s) = &sent {
                f.push(s.clone());
            }
            f
        }
    };
    let mut labels = HashMap::new();
    for f in &folders {
        let l = if f.eq_ignore_ascii_case("INBOX") {
            "Inbox".to_string()
        } else if Some(f) == sent.as_ref() {
            "Sent".to_string()
        } else {
            f.clone()
        };
        labels.insert(f.clone(), l);
    }
    Ok(FolderPlan {
        folders,
        labels,
        idle_folder: "INBOX".into(),
    })
}

/// State of one connected session.
struct Sess<'a> {
    svc: &'a Arc<Service>,
    h: &'a Arc<AccountHandle>,
    info: ServerInfo,
    condstore: bool,
    plan: FolderPlan,
    selected: Option<String>,
    /// Backfill candidates per folder (descending order consumed from the end).
    candidates: HashMap<String, Vec<u32>>,
    last_progress_emit: Instant,
    /// `mail.received` payloads, emitted after the index commit.
    pending_events: Vec<serde_json::Value>,
}

async fn session(svc: &Arc<Service>, h: &Arc<AccountHandle>) -> Result<(), ImapError> {
    let mut sess = h.open_session().await?;
    let info = imap::server_info(&mut sess).await?;
    let condstore = info.condstore() && imap::enable_condstore(&mut sess).await;
    let plan = plan_folders(&mut sess, h).await?;
    let _ = svc.db.delete_folders_except(&h.spec.id, &plan.folders);
    h.update(|s| {
        s.folders = plan.folders.clone();
        s.realtime = if info.idle() {
            "idle".into()
        } else {
            "poll".into()
        };
        s.last_error = None;
    });
    tracing::info!(account = %h.spec.id, folders = ?plan.folders, idle = info.idle(), condstore, gmail = info.gmail(), "connected");
    let mut st = Sess {
        svc,
        h,
        info,
        condstore,
        plan,
        selected: None,
        candidates: HashMap::new(),
        last_progress_emit: Instant::now() - Duration::from_secs(60),
        pending_events: vec![],
    };
    let mut last_expunge = Instant::now() - EXPUNGE_EVERY;
    let mut last_prune = Instant::now() - PRUNE_EVERY;
    let mut expunge_hint = false;
    loop {
        for f in st.plan.folders.clone() {
            st.incremental(&mut sess, &f).await?;
        }
        if expunge_hint || last_expunge.elapsed() >= EXPUNGE_EVERY {
            for f in st.plan.folders.clone() {
                st.expunge_check(&mut sess, &f).await?;
            }
            last_expunge = Instant::now();
            expunge_hint = false;
        }
        if h.spec.mode == Mode::Light && last_prune.elapsed() >= PRUNE_EVERY {
            prune_light(svc, h).await;
            last_prune = Instant::now();
        }
        // Backfill (newest first), checking for new mail every INCREMENTAL_EVERY.
        let backfill_started = Instant::now();
        let mut pending = st.backfill_pending()?;
        let mut paused = false;
        while pending && backfill_started.elapsed() < INCREMENTAL_EVERY {
            if st.budget_exhausted() {
                paused = true;
                break;
            }
            h.update(|s| s.state = "backfilling".into());
            let mut any = false;
            for f in st.plan.folders.clone() {
                any |= st.backfill_batch(&mut sess, &f).await?;
            }
            st.progress(false);
            pending = any && st.backfill_pending()?;
        }
        if pending && !paused {
            continue; // more backfill: check new mail first
        }
        let all_done = !st.backfill_pending()?;
        if all_done {
            let _ = svc.db.set_backfill_done(&h.spec.id, true);
        }
        let now = orbit_core::now_ms();
        let _ = svc.db.set_last_sync(&h.spec.id, now);
        let paused_until = paused.then(|| {
            let tomorrow = chrono::Utc::now()
                .date_naive()
                .succ_opt()
                .unwrap_or_default();
            tomorrow
                .and_hms_opt(0, 0, 0)
                .map(|t| t.and_utc().timestamp_millis())
                .unwrap_or(now)
        });
        // Searchable before the status says so.
        svc.commit()
            .await
            .map_err(|e| ImapError::Protocol(format!("index commit: {e}")))?;
        h.update(|s| {
            s.state = if paused {
                "backfilling".into()
            } else {
                "idle".into()
            };
            s.last_sync_ms = Some(now);
            s.paused_until_ms = paused_until;
            if paused {
                s.last_error =
                    Some("daily download limit reached; the backfill resumes at 00:00 UTC".into());
            } else {
                s.last_error = None;
            }
        });
        st.progress(true);

        // Wait for changes.
        let wait = if paused {
            Duration::from_secs(600).min(POLL_INTERVAL * 5)
        } else {
            IDLE_REISSUE
        };
        if st.info.idle() {
            let folder = st.plan.idle_folder.clone();
            st.select(&mut sess, &folder).await?;
            let (s2, wake) = idle(sess, h, wait).await?;
            sess = s2;
            st.selected = Some(folder); // IDLE keeps the mailbox selected
            expunge_hint |= wake.expunged;
        } else {
            tokio::select! {
                _ = h.wake.notified() => {}
                _ = tokio::time::sleep(POLL_INTERVAL.min(wait)) => {}
            }
            // Keep the connection alive / detect a dead one.
            imap::timed("NOOP", imap::COMMAND_TIMEOUT, sess.noop()).await?;
        }
    }
}

struct Wake {
    expunged: bool,
}

/// IDLE until the server reports something, `wait` elapses, or the account is woken.
async fn idle(
    sess: Session,
    h: &AccountHandle,
    wait: Duration,
) -> Result<(Session, Wake), ImapError> {
    use async_imap::extensions::idle::IdleResponse;
    use async_imap::imap_proto::Response;
    let mut handle = sess.idle();
    imap::timed("IDLE", imap::COMMAND_TIMEOUT, handle.init()).await?;
    let mut expunged = false;
    {
        let (fut, stop) = handle.wait_with_timeout(wait + Duration::from_secs(60));
        tokio::pin!(fut);
        let mut stop = Some(stop);
        let r = tokio::select! {
            r = &mut fut => r,
            _ = h.wake.notified() => {
                // A manual sync request also re-checks deletions.
                expunged = true;
                stop.take();
                (&mut fut).await
            }
            _ = tokio::time::sleep(wait) => { stop.take(); (&mut fut).await }
        };
        drop(stop);
        match r? {
            IdleResponse::NewData(d) => {
                if matches!(d.parsed(), Response::Expunge(_) | Response::Vanished { .. }) {
                    expunged = true;
                }
            }
            IdleResponse::Timeout | IdleResponse::ManualInterrupt => {}
        }
    }
    let sess = imap::timed("DONE", imap::COMMAND_TIMEOUT, handle.done()).await?;
    // Drain unsolicited responses collected while idling.
    while let Ok(u) = sess.unsolicited_responses.try_recv() {
        if matches!(u, async_imap::types::UnsolicitedResponse::Expunge(_)) {
            expunged = true;
        }
    }
    Ok((sess, Wake { expunged }))
}

impl Sess<'_> {
    fn account(&self) -> &str {
        &self.h.spec.id
    }

    fn gmail(&self) -> bool {
        self.h.spec.is_gmail() && self.info.gmail()
    }

    fn gm_items(&self) -> &'static str {
        if self.gmail() {
            " X-GM-MSGID X-GM-THRID X-GM-LABELS"
        } else {
            ""
        }
    }

    async fn select(
        &mut self,
        sess: &mut Session,
        folder: &str,
    ) -> Result<imap::FolderState, ImapError> {
        let st = imap::examine(sess, folder).await?;
        self.selected = Some(folder.to_string());
        Ok(st)
    }

    fn light_cutoff(&self) -> i64 {
        orbit_core::now_ms() - self.h.spec.light_days() as i64 * 86_400_000
    }

    fn budget_exhausted(&self) -> bool {
        self.svc.db.bandwidth(self.account(), &today()).unwrap_or(0)
            >= self.h.spec.max_download_bytes_per_day()
    }

    fn backfill_pending(&self) -> Result<bool, ImapError> {
        let folders = self.svc.db.folders(self.account()).map_err(db_err)?;
        Ok(self.plan.folders.iter().any(|f| {
            folders
                .iter()
                .find(|r| &r.name == f)
                .map(|r| !r.backfill_done)
                .unwrap_or(true)
        }))
    }

    fn progress(&mut self, force: bool) {
        if !force && self.last_progress_emit.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_progress_emit = Instant::now();
        let done = self.svc.db.count_messages(self.account()).unwrap_or(0);
        let remaining: u64 = self.candidates.values().map(|v| v.len() as u64).sum();
        let state = self.h.status().state;
        self.h.update(|s| {
            s.progress.done = done;
            s.progress.total = done + remaining;
            s.counts.messages = done;
        });
        self.svc.emit(EVENT_SYNC_PROGRESS, json!({"account": self.account(), "state": state, "done": done, "total": done + remaining}));
    }

    /// New mail, UIDVALIDITY changes and (CONDSTORE) flag/label changes for one folder.
    async fn incremental(&mut self, sess: &mut Session, folder: &str) -> Result<(), ImapError> {
        let st = self.select(sess, folder).await?;
        let acct = self.account().to_string();
        let row = self.svc.db.folder(&acct, folder).map_err(db_err)?;
        let Some(mut row) = row.filter(|r| r.uidvalidity == st.uidvalidity) else {
            let old = self.svc.db.folder(&acct, folder).map_err(db_err)?;
            if let Some(o) = &old {
                tracing::warn!(account = %acct, folder, old = o.uidvalidity, new = st.uidvalidity, "UIDVALIDITY changed: resyncing the folder");
            }
            let resync_from = old
                .as_ref()
                .map(|o| o.uidvalidity)
                .or(old.as_ref().and_then(|o| o.resync_from));
            let row = FolderRow {
                account: acct.clone(),
                name: folder.to_string(),
                uidvalidity: st.uidvalidity,
                uidnext: st.uidnext.max(1),
                baseline_uid: st.uidnext.max(1),
                highestmodseq: st.highestmodseq,
                backfill_cursor: st.uidnext.saturating_sub(1),
                backfill_done: st.uidnext <= 1 || st.exists == 0,
                total: st.exists as u64,
                resync_from,
                last_expunge_check_ms: 0,
            };
            self.candidates.remove(folder);
            self.svc.db.save_folder(&row).map_err(db_err)?;
            let _ = self.svc.db.set_backfill_done(&acct, false);
            if row.backfill_done {
                self.finish_folder_backfill(folder, row.uidvalidity).await?;
            }
            return Ok(());
        };
        // New messages since the last sync.
        if st.uidnext == 0 || st.uidnext > row.uidnext {
            let uids: Vec<u32> = imap::uid_search(sess, &format!("UID {}:*", row.uidnext))
                .await?
                .into_iter()
                .filter(|u| *u >= row.uidnext)
                .collect();
            if !uids.is_empty() {
                let max = *uids.iter().max().unwrap_or(&0);
                let stored = self
                    .fetch_and_store(sess, folder, &row, &uids, true)
                    .await?;
                row.uidnext = row.uidnext.max(max + 1);
                if stored > 0 {
                    tracing::info!(account = %acct, folder, stored, "new mail");
                }
            }
            row.uidnext = row.uidnext.max(st.uidnext);
        }
        // Flag / label changes.
        if self.condstore {
            if let (Some(old), Some(new)) = (row.highestmodseq, st.highestmodseq) {
                if new > old {
                    self.sync_flags(sess, folder, &row, old).await?;
                }
            }
            row.highestmodseq = st.highestmodseq;
        }
        self.svc.db.save_folder(&row).map_err(db_err)?;
        Ok(())
    }

    async fn sync_flags(
        &mut self,
        sess: &mut Session,
        folder: &str,
        row: &FolderRow,
        since: u64,
    ) -> Result<(), ImapError> {
        let items = if self.gmail() {
            "(UID FLAGS X-GM-LABELS)"
        } else {
            "(UID FLAGS)"
        };
        let changed =
            imap::uid_fetch(sess, "1:*", &format!("{items} (CHANGEDSINCE {since})")).await?;
        let mut n = 0;
        for m in changed {
            let Some(uid) = m.uid else { continue };
            let Some(id) = self
                .svc
                .db
                .location(self.account(), folder, row.uidvalidity, uid)
                .map_err(db_err)?
            else {
                continue;
            };
            let Some(msg) = self.svc.db.message(&id).map_err(db_err)? else {
                continue;
            };
            let labels = match &m.gm_labels {
                Some(l) => gmail_labels(l),
                None => msg.labels.clone(),
            };
            if self
                .svc
                .db
                .set_labels_flags(&id, &labels, &m.flags)
                .map_err(db_err)?
                && labels != msg.labels
            {
                let mut updated = msg.clone();
                updated.labels = labels;
                let svc = self.svc.clone();
                let _ = tokio::task::spawn_blocking(move || svc.reindex_message(&updated)).await;
                n += 1;
            }
        }
        if n > 0 {
            tracing::info!(account = %self.account(), folder, n, "labels changed");
        }
        Ok(())
    }

    /// One newest-first backfill batch for a folder. Returns whether work was done.
    async fn backfill_batch(
        &mut self,
        sess: &mut Session,
        folder: &str,
    ) -> Result<bool, ImapError> {
        let acct = self.account().to_string();
        let Some(mut row) = self.svc.db.folder(&acct, folder).map_err(db_err)? else {
            return Ok(false);
        };
        if row.backfill_done {
            return Ok(false);
        }
        if self.selected.as_deref() != Some(folder) {
            let st = self.select(sess, folder).await?;
            if st.uidvalidity != row.uidvalidity {
                return Ok(false); // handled by the next incremental pass
            }
        }
        if !self.candidates.contains_key(folder) {
            let mut criteria = format!("UID 1:{}", row.backfill_cursor.max(1));
            if self.h.spec.mode == Mode::Light {
                criteria.push_str(&format!(" SINCE {}", imap_date(self.light_cutoff())));
            }
            let mut uids = if row.backfill_cursor == 0 {
                vec![]
            } else {
                imap::uid_search(sess, &criteria).await?
            };
            uids.retain(|u| *u <= row.backfill_cursor);
            uids.sort_unstable();
            row.total = uids.len() as u64
                + self
                    .svc
                    .db
                    .count_folder_locations(&acct, folder, row.uidvalidity)
                    .unwrap_or(0);
            self.candidates.insert(folder.to_string(), uids);
        }
        let cands = self.candidates.get_mut(folder).expect("inserted");
        if cands.is_empty() {
            row.backfill_done = true;
            row.backfill_cursor = 0;
            self.svc.db.save_folder(&row).map_err(db_err)?;
            self.finish_folder_backfill(folder, row.uidvalidity).await?;
            return Ok(false);
        }
        let take = cands.len().min(BATCH);
        let batch: Vec<u32> = cands.split_off(cands.len() - take);
        let lowest = *batch.iter().min().unwrap_or(&1);
        self.fetch_and_store(sess, folder, &row, &batch, false)
            .await?;
        row.backfill_cursor = lowest.saturating_sub(1);
        if self
            .candidates
            .get(folder)
            .map(|c| c.is_empty())
            .unwrap_or(true)
        {
            row.backfill_done = true;
            row.backfill_cursor = 0;
        }
        self.svc.db.save_folder(&row).map_err(db_err)?;
        if row.backfill_done {
            self.finish_folder_backfill(folder, row.uidvalidity).await?;
        }
        Ok(true)
    }

    /// After a resync (UIDVALIDITY change) completes: drop the old locations; messages
    /// that were not found again were deleted on the server.
    async fn finish_folder_backfill(
        &mut self,
        folder: &str,
        uidvalidity: u32,
    ) -> Result<(), ImapError> {
        let acct = self.account().to_string();
        let affected = self
            .svc
            .db
            .drop_stale_locations(&acct, folder, uidvalidity)
            .map_err(db_err)?;
        for id in affected {
            if self.svc.db.location_count(&id).map_err(db_err)? == 0 {
                self.gone(&id).await?;
            }
        }
        if let Some(mut row) = self.svc.db.folder(&acct, folder).map_err(db_err)? {
            if row.resync_from.take().is_some() {
                self.svc.db.save_folder(&row).map_err(db_err)?;
            }
        }
        Ok(())
    }

    /// A message has no location on the server any more.
    async fn gone(&mut self, id: &str) -> Result<(), ImapError> {
        if self.h.spec.mode == Mode::Light {
            self.svc.db.delete_message(id).map_err(db_err)?;
            self.svc.index.delete(id);
        } else if let Some(mut m) = self.svc.db.message(id).map_err(db_err)? {
            if !m.deleted_on_server {
                self.svc.db.set_deleted(id, true).map_err(db_err)?;
                m.deleted_on_server = true;
                let svc = self.svc.clone();
                let _ = tokio::task::spawn_blocking(move || svc.reindex_message(&m)).await;
            }
        }
        Ok(())
    }

    /// Compare the server's UIDs with the known locations of a folder.
    async fn expunge_check(&mut self, sess: &mut Session, folder: &str) -> Result<(), ImapError> {
        let acct = self.account().to_string();
        let Some(mut row) = self.svc.db.folder(&acct, folder).map_err(db_err)? else {
            return Ok(());
        };
        let known = self
            .svc
            .db
            .folder_locations(&acct, folder, row.uidvalidity)
            .map_err(db_err)?;
        if known.is_empty() {
            return Ok(());
        }
        let st = self.select(sess, folder).await?;
        if st.uidvalidity != row.uidvalidity {
            return Ok(());
        }
        let server: HashSet<u32> = imap::uid_search(sess, "ALL").await?.into_iter().collect();
        let mut removed = 0;
        for (uid, id) in known {
            if server.contains(&uid) {
                continue;
            }
            self.svc
                .db
                .remove_location(&acct, folder, row.uidvalidity, uid)
                .map_err(db_err)?;
            removed += 1;
            if self.svc.db.location_count(&id).map_err(db_err)? == 0 {
                self.gone(&id).await?;
            } else if !self.gmail() {
                // Still in another folder: drop this folder's label.
                if let Some(mut m) = self.svc.db.message(&id).map_err(db_err)? {
                    if let Some(l) = self.plan.labels.get(folder) {
                        m.labels.retain(|x| x != l);
                        let _ = self.svc.db.set_labels_flags(&id, &m.labels, &m.flags);
                        let svc = self.svc.clone();
                        let _ = tokio::task::spawn_blocking(move || svc.reindex_message(&m)).await;
                    }
                }
            }
        }
        row.last_expunge_check_ms = orbit_core::now_ms();
        self.svc.db.save_folder(&row).map_err(db_err)?;
        if removed > 0 {
            tracing::info!(account = %acct, folder, removed, "messages removed on the server");
        }
        Ok(())
    }

    /// Fetch and store messages by UID: first ids and sizes (to skip known messages),
    /// then bodies in size-bounded chunks. Returns the number of new messages stored.
    async fn fetch_and_store(
        &mut self,
        sess: &mut Session,
        folder: &str,
        row: &FolderRow,
        uids: &[u32],
        incremental: bool,
    ) -> Result<usize, ImapError> {
        let acct = self.account().to_string();
        let mut todo: Vec<(u32, u32)> = vec![];
        let gm = if self.gmail() { " X-GM-MSGID" } else { "" };
        let head = imap::uid_fetch(
            sess,
            &uid_set(uids),
            &format!("(UID RFC822.SIZE BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)]{gm})"),
        )
        .await?;
        let mut head_bytes = 0u64;
        for m in head {
            let Some(uid) = m.uid else { continue };
            head_bytes += m.header.as_ref().map(|h| h.len() as u64).unwrap_or(0) + 64;
            if self
                .svc
                .db
                .location(&acct, folder, row.uidvalidity, uid)
                .map_err(db_err)?
                .is_some()
            {
                continue;
            }
            // Already stored (other folder, or before a UIDVALIDITY change)?
            let known = if let Some(g) = m.gm_msgid {
                let id = gmail_id(&acct, g);
                self.svc.db.exists(&id).map_err(db_err)?.then_some(id)
            } else {
                let msgid = m
                    .header
                    .as_deref()
                    .map(|h| mime::parse(h).message_id)
                    .unwrap_or_default();
                match msgid {
                    Some(mid) => self
                        .svc
                        .db
                        .find_by_message_id(&acct, &mid)
                        .map_err(db_err)?,
                    None => None,
                }
            };
            if let Some(id) = known {
                self.add_location(folder, row.uidvalidity, uid, &id).await?;
                continue;
            }
            todo.push((uid, m.size.unwrap_or(0)));
        }
        let _ = self.svc.db.add_bandwidth(&acct, &today(), head_bytes);
        // Light mode downloads only the start of large messages (`BODY.PEEK[]<0.N>`);
        // small ones are fetched whole (cheaper, and some servers mangle partial fetches).
        let partial = self.h.spec.mode == Mode::Light
            && !self
                .h
                .no_partial_fetch
                .load(std::sync::atomic::Ordering::Relaxed);
        let mut whole: Vec<(u32, u32)> = vec![];
        let mut large: Vec<(u32, u32)> = vec![];
        for t in todo {
            if partial && t.1 > LIGHT_PARTIAL_BYTES {
                large.push(t);
            } else {
                whole.push(t);
            }
        }
        let mut stored = 0;
        for (group, body_item) in [
            (whole, "BODY.PEEK[]".to_string()),
            (large, format!("BODY.PEEK[]<0.{LIGHT_PARTIAL_BYTES}>")),
        ] {
            let items = format!(
                "(UID FLAGS INTERNALDATE RFC822.SIZE {body_item}{})",
                self.gm_items()
            );
            let is_partial = body_item.contains('<');
            let mut group = group;
            group.sort_by_key(|a| std::cmp::Reverse(a.0)); // newest first
            let n = group.len();
            let mut chunk: Vec<u32> = vec![];
            let mut chunk_bytes = 0u64;
            for (i, (uid, size)) in group.into_iter().enumerate() {
                chunk.push(uid);
                chunk_bytes += size as u64;
                if chunk_bytes >= CHUNK_BYTES || chunk.len() >= 25 || i + 1 == n {
                    let fetched = match imap::uid_fetch(sess, &uid_set(&chunk), &items).await {
                        Ok(f) => f,
                        Err(e) if is_partial && e.to_string().contains("parsing") => {
                            // The connection is unusable now; reconnect and fetch whole messages.
                            tracing::warn!(account = %acct, "server sent an unparsable partial FETCH; falling back to whole messages");
                            self.h
                                .no_partial_fetch
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                            return Err(e);
                        }
                        Err(e) => return Err(e),
                    };
                    let bytes: u64 = fetched
                        .iter()
                        .map(|m| m.body.as_ref().map(|b| b.len() as u64).unwrap_or(0))
                        .sum();
                    let _ = self.svc.db.add_bandwidth(&acct, &today(), bytes);
                    let mut fetched = fetched;
                    fetched.sort_by_key(|a| std::cmp::Reverse(a.uid));
                    for mut m in fetched {
                        if self.h.spec.mode == Mode::Light {
                            if let Some(b) = m.body.as_mut() {
                                b.truncate(LIGHT_PARTIAL_BYTES as usize);
                            }
                        }
                        if self.store(folder, row, m, incremental).await? {
                            stored += 1;
                        }
                    }
                    chunk.clear();
                    chunk_bytes = 0;
                }
            }
        }
        if incremental && stored > 0 {
            // New mail: make it searchable before announcing it.
            self.svc
                .commit()
                .await
                .map_err(|e| ImapError::Protocol(format!("index commit: {e}")))?;
            self.flush_events();
        }
        Ok(stored)
    }

    async fn add_location(
        &mut self,
        folder: &str,
        uidvalidity: u32,
        uid: u32,
        id: &str,
    ) -> Result<(), ImapError> {
        let acct = self.account().to_string();
        self.svc
            .db
            .add_location(&acct, folder, uidvalidity, uid, id)
            .map_err(db_err)?;
        if self
            .svc
            .db
            .message(id)
            .map_err(db_err)?
            .map(|m| m.deleted_on_server)
            .unwrap_or(false)
        {
            self.svc.db.set_deleted(id, false).map_err(db_err)?;
        }
        if !self.gmail() {
            if let (Some(mut m), Some(l)) = (
                self.svc.db.message(id).map_err(db_err)?,
                self.plan.labels.get(folder),
            ) {
                if !m.labels.contains(l) {
                    m.labels.push(l.clone());
                    m.deleted_on_server = false;
                    let _ = self.svc.db.set_labels_flags(id, &m.labels, &m.flags);
                    let svc = self.svc.clone();
                    let _ = tokio::task::spawn_blocking(move || svc.reindex_message(&m)).await;
                }
            }
        }
        Ok(())
    }

    /// Store one fetched message. Returns true if it was new.
    async fn store(
        &mut self,
        folder: &str,
        row: &FolderRow,
        m: FetchedMsg,
        incremental: bool,
    ) -> Result<bool, ImapError> {
        let acct = self.account().to_string();
        let (Some(uid), Some(raw)) = (m.uid, m.body.clone()) else {
            return Ok(false);
        };
        let light = self.h.spec.mode == Mode::Light;
        let raw = Arc::new(raw);
        let r2 = raw.clone();
        let parsed = tokio::task::spawn_blocking(move || mime::parse(&r2))
            .await
            .map_err(|e| ImapError::Protocol(e.to_string()))?;
        let id = match m.gm_msgid.filter(|_| self.gmail()) {
            Some(g) => gmail_id(&acct, g),
            None => generic_id(
                &acct,
                parsed.message_id.as_deref(),
                folder,
                row.uidvalidity,
                uid,
            ),
        };
        if self.svc.db.exists(&id).map_err(db_err)? {
            self.add_location(folder, row.uidvalidity, uid, &id).await?;
            return Ok(false);
        }
        if !self.gmail() {
            if let Some(mid) = &parsed.message_id {
                if let Some(existing) =
                    self.svc.db.find_by_message_id(&acct, mid).map_err(db_err)?
                {
                    self.add_location(folder, row.uidvalidity, uid, &existing)
                        .await?;
                    return Ok(false);
                }
            }
        }
        let thread_id = match m.gm_thrid.filter(|_| self.gmail()) {
            Some(t) => format!("{acct}.t{t:016x}"),
            None => {
                let mut refs = parsed.references.clone();
                refs.extend(parsed.in_reply_to.clone());
                match self
                    .svc
                    .db
                    .thread_of_message_ids(&acct, &refs)
                    .map_err(db_err)?
                {
                    Some(t) => t,
                    None => {
                        let root = parsed
                            .references
                            .first()
                            .or(parsed.in_reply_to.first())
                            .or(parsed.message_id.as_ref())
                            .cloned()
                            .unwrap_or_else(|| id.clone());
                        format!("{acct}.t{}", short_hash(&root))
                    }
                }
            }
        };
        let labels = match &m.gm_labels {
            Some(l) if self.gmail() => gmail_labels(l),
            _ => self.plan.labels.get(folder).cloned().into_iter().collect(),
        };
        let date_ms = parsed
            .date_ms
            .or(m.internal_date_ms)
            .unwrap_or_else(orbit_core::now_ms);
        let lang = crate::index::detect_lang(&format!(
            "{}\n{}",
            parsed.subject,
            mime::truncate_chars(&parsed.text, 3000)
        ))
        .map(String::from);
        let (blob, attachment_text) = if light {
            (None, String::new())
        } else {
            let r3 = raw.clone();
            let svc = self.svc.clone();
            let has_att = parsed.has_attachments();
            tokio::task::spawn_blocking(move || {
                let sha = svc.blobs.put(&r3).map(|(s, _)| s);
                let att = if has_att {
                    mime::attachment_text(&r3)
                } else {
                    String::new()
                };
                (sha, att)
            })
            .await
            .map(|(sha, att)| (sha.ok(), att))
            .map_err(|e| ImapError::Protocol(e.to_string()))?
        };
        let snippet_len = if light {
            crate::service::LIGHT_SNIPPET_CHARS
        } else {
            crate::service::FULL_SNIPPET_CHARS
        };
        let msg = MessageRow {
            id: id.clone(),
            account: acct.clone(),
            message_id: parsed.message_id.clone(),
            gm_msgid: m.gm_msgid,
            thread_id,
            date_ms,
            from: parsed.from.clone(),
            to: parsed.to.clone(),
            cc: parsed.cc.clone(),
            subject: parsed.subject.clone(),
            snippet: mime::preview(&parsed.text, snippet_len),
            labels,
            flags: m.flags.clone(),
            has_attachments: parsed.has_attachments(),
            attachments: parsed.attachments.clone(),
            size: m.size.map(|s| s as u64).unwrap_or(raw.len() as u64),
            blob,
            deleted_on_server: false,
            lang,
            created_ms: orbit_core::now_ms(),
        };
        self.svc.db.put_message(&msg).map_err(db_err)?;
        self.svc.semantic_wake();
        self.svc
            .db
            .add_location(&acct, folder, row.uidvalidity, uid, &id)
            .map_err(db_err)?;
        let body = if light {
            msg.snippet.clone()
        } else {
            parsed.text.clone()
        };
        let doc = self.svc.index_doc(&msg, &body, &attachment_text);
        self.svc
            .index
            .upsert(&doc)
            .map_err(|e| ImapError::Protocol(format!("index: {e}")))?;

        // Genuinely new mail (not history): announce it.
        let is_new = incremental && uid >= row.baseline_uid;
        let fresh =
            m.internal_date_ms.unwrap_or(date_ms) >= orbit_core::now_ms() - EVENT_MAX_AGE_MS;
        let own = msg.from.address.eq_ignore_ascii_case(&self.h.spec.email);
        let sent_or_draft = msg.labels.iter().any(|l| {
            let l = l.trim_start_matches('\\').to_ascii_lowercase();
            l == "sent" || l == "draft" || l == "drafts"
        });
        let inbox_folder = self.gmail() || folder.eq_ignore_ascii_case(&self.plan.idle_folder);
        if is_new && fresh && !own && !sent_or_draft && inbox_folder {
            self.pending_events.push(json!({
                "id": msg.id,
                "account": msg.account,
                "date_ms": msg.date_ms,
                "from": msg.from.address,
                "from_name": msg.from.name,
                "subject": msg.subject,
                "snippet": mime::preview(&parsed.text, 280),
                "labels": msg.labels.iter().map(|l| label_display(l)).collect::<Vec<_>>(),
                "has_attachments": msg.has_attachments,
            }));
        }
        Ok(true)
    }

    fn flush_events(&mut self) {
        for e in self.pending_events.drain(..) {
            tracing::info!(id = %e["id"], subject = %e["subject"], "mail.received");
            self.svc.emit(EVENT_MAIL_RECEIVED, e);
        }
    }
}

fn gmail_id(account: &str, msgid: u64) -> String {
    format!("{account}.{msgid:016x}")
}

fn generic_id(
    account: &str,
    message_id: Option<&str>,
    folder: &str,
    uidvalidity: u32,
    uid: u32,
) -> String {
    let key = match message_id {
        Some(m) => format!("mid:{m}"),
        None => format!("loc:{folder}:{uidvalidity}:{uid}"),
    };
    format!("{account}.{}", short_hash(&key))
}

/// Gmail labels as stored (system labels without the backslash).
fn gmail_labels(l: &[String]) -> Vec<String> {
    let mut v: Vec<String> = l
        .iter()
        .map(|x| x.trim().trim_start_matches('\\').to_string())
        .filter(|x| !x.is_empty())
        .collect();
    v.sort();
    v.dedup();
    v
}

fn db_err(e: anyhow::Error) -> ImapError {
    ImapError::Protocol(format!("database: {e:#}"))
}

/// Light mode: drop messages older than `light_days` (they stay reachable via server search).
async fn prune_light(svc: &Arc<Service>, h: &AccountHandle) {
    let cutoff = orbit_core::now_ms() - h.spec.light_days() as i64 * 86_400_000;
    let n = prune_older_than(svc, &h.spec.id, cutoff);
    if n > 0 {
        tracing::info!(account = %h.spec.id, n, "light mode: pruned old messages");
        let _ = svc.commit().await;
    }
}

/// Delete an account's messages older than `cutoff_ms` from the database and index.
pub fn prune_older_than(svc: &Service, account: &str, cutoff_ms: i64) -> usize {
    let ids = svc
        .db
        .ids_older_than(account, cutoff_ms)
        .unwrap_or_default();
    for id in &ids {
        let _ = svc.db.delete_message(id);
        svc.index.delete(id);
    }
    ids.len()
}

// ---------------------------------------------------------------- on demand

/// Fetch one raw message from the server (light mode, server-search hits).
pub async fn fetch_raw(
    h: &AccountHandle,
    folder: &str,
    uidvalidity: u32,
    uid: u32,
) -> Result<Vec<u8>, ImapError> {
    let mut sess = h.open_session().await?;
    let st = imap::examine(&mut sess, folder).await?;
    if st.uidvalidity != uidvalidity {
        let _ = sess.logout().await;
        return Err(ImapError::Protocol(format!(
            "{folder} changed on the server (UIDVALIDITY); search again"
        )));
    }
    let msgs = imap::uid_fetch(&mut sess, &uid.to_string(), "(UID BODY.PEEK[])").await?;
    let _ = imap::timed("LOGOUT", Duration::from_secs(10), sess.logout()).await;
    msgs.into_iter()
        .find(|m| m.uid == Some(uid))
        .and_then(|m| m.body)
        .ok_or_else(|| ImapError::Protocol(format!("message {uid} is no longer in {folder}")))
}

/// Light-mode fallback: search the server for mail older than `cutoff_ms`. Gmail uses
/// `X-GM-RAW` with the user's query; generic IMAP uses SEARCH criteria built from it.
pub async fn server_search(
    svc: &Arc<Service>,
    h: &Arc<AccountHandle>,
    node: &Node,
    raw_q: &str,
    cutoff_ms: i64,
    limit: usize,
) -> Result<Vec<Hit>, ImapError> {
    let mut sess = h.open_session().await?;
    let info = imap::server_info(&mut sess).await?;
    let lp = info.literal_plus();
    let plan = plan_folders(&mut sess, h).await?;
    let gmail = h.spec.is_gmail() && info.gmail();
    let mut hits = vec![];
    for folder in &plan.folders {
        let criteria = if gmail {
            let cutoff = chrono::DateTime::from_timestamp_millis(cutoff_ms)
                .map(|d| d.format("%Y/%m/%d").to_string())
                .unwrap_or_default();
            let q = format!("{} before:{cutoff}", query::to_gmail_raw(raw_q));
            let arg = imap::search_string(&q, lp);
            if q.is_ascii() {
                format!("X-GM-RAW {arg}")
            } else {
                format!("CHARSET UTF-8 X-GM-RAW {arg}")
            }
        } else {
            match query::to_imap_search(node, lp) {
                Some(c) => format!("{c} BEFORE {}", imap_date(cutoff_ms)),
                None => continue,
            }
        };
        let st = imap::examine(&mut sess, folder).await?;
        let mut uids = imap::uid_search(&mut sess, &criteria).await?;
        uids.sort_unstable_by(|a, b| b.cmp(a));
        uids.truncate(limit);
        if uids.is_empty() {
            continue;
        }
        let gm = if gmail {
            " X-GM-MSGID X-GM-THRID X-GM-LABELS"
        } else {
            ""
        };
        let fetched = imap::uid_fetch(
            &mut sess,
            &uid_set(&uids),
            &format!("(UID INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER]{gm})"),
        )
        .await?;
        for m in fetched {
            let Some(uid) = m.uid else { continue };
            if svc
                .db
                .location(&h.spec.id, folder, st.uidvalidity, uid)
                .ok()
                .flatten()
                .is_some()
            {
                continue; // kept locally: already in the local results
            }
            let p = mime::parse(
                m.header
                    .as_deref()
                    .or(m.body.as_deref())
                    .unwrap_or_default(),
            );
            let labels = match &m.gm_labels {
                Some(l) => gmail_labels(l),
                None => plan.labels.get(folder).cloned().into_iter().collect(),
            };
            let r = ServerRef {
                account: h.spec.id.clone(),
                folder: folder.clone(),
                uidvalidity: st.uidvalidity,
                uid,
            };
            hits.push(Hit {
                id: r.id(),
                account: h.spec.id.clone(),
                date_ms: p.date_ms.or(m.internal_date_ms).unwrap_or(0),
                from: p.from.address.clone(),
                from_name: p.from.name.clone(),
                to: p.to.iter().map(mime::Addr::display).collect(),
                subject: p.subject.clone(),
                snippet: String::new(),
                labels: labels.iter().map(|l| label_display(l)).collect(),
                has_attachments: false,
                thread_id: m
                    .gm_thrid
                    .map(|t| format!("{}.t{t:016x}", h.spec.id))
                    .unwrap_or_default(),
                source: "server".into(),
                score: 0.0,
            });
        }
    }
    let _ = imap::timed("LOGOUT", Duration::from_secs(10), sess.logout()).await;
    hits.sort_by_key(|a| std::cmp::Reverse(a.date_ms));
    hits.truncate(limit);
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uid_sets() {
        assert_eq!(uid_set(&[5, 1, 2, 3, 9, 7, 8]), "1:3,5,7:9");
        assert_eq!(uid_set(&[4]), "4");
        assert_eq!(uid_set(&[]), "");
    }

    #[test]
    fn server_refs() {
        let r = ServerRef {
            account: "me".into(),
            folder: "[Gmail]/Alle Nachrichten".into(),
            uidvalidity: 7,
            uid: 42,
        };
        assert_eq!(ServerRef::parse(&r.id()), Some(r));
        assert_eq!(ServerRef::parse("me.0123456789abcdef"), None);
    }

    #[test]
    fn ids() {
        assert_eq!(gmail_id("me", 1278455344230334865), "me.11bdfc5cae0c8191");
        let a = generic_id("x", Some("a@b"), "INBOX", 1, 2);
        let b = generic_id("x", Some("a@b"), "Sent", 9, 9);
        assert_eq!(a, b, "same Message-ID, same id");
        assert_ne!(
            generic_id("x", None, "INBOX", 1, 2),
            generic_id("x", None, "INBOX", 1, 3)
        );
        assert_eq!(
            gmail_labels(&["\\Inbox".into(), "Work".into(), "\\Inbox".into()]),
            vec!["Inbox", "Work"]
        );
    }

    #[tokio::test]
    async fn light_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let svc = Service::open(dir.path()).unwrap();
        let now = orbit_core::now_ms();
        for (id, age_days) in [("acc.old", 120), ("acc.new", 10)] {
            let m = MessageRow {
                id: id.into(),
                account: "acc".into(),
                thread_id: format!("acc.t{id}"),
                date_ms: now - age_days * 86_400_000,
                subject: format!("message {id}"),
                snippet: "zebra".into(),
                ..Default::default()
            };
            svc.db.put_message(&m).unwrap();
            svc.db
                .add_location("acc", "INBOX", 1, if age_days > 100 { 1 } else { 2 }, id)
                .unwrap();
            svc.index.upsert(&svc.index_doc(&m, "zebra", "")).unwrap();
        }
        svc.index.commit().unwrap();
        assert_eq!(svc.index.num_docs(), 2);
        let n = prune_older_than(&svc, "acc", now - 90 * 86_400_000);
        svc.index.commit().unwrap();
        assert_eq!(n, 1);
        assert!(svc.db.message("acc.old").unwrap().is_none());
        assert!(svc.db.message("acc.new").unwrap().is_some());
        assert_eq!(svc.db.location_count("acc.old").unwrap(), 0);
        assert!(!svc.index.contains("acc.old"));
        assert!(svc.index.contains("acc.new"));
    }
}
