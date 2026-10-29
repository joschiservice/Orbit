//! Default notifier: APNs (when push is configured and the key secret exists on this
//! node) plus an in-memory [`LogNotifier`]. The APNs client is rebuilt when the push
//! config or the key secret changes, so `orbit push configure` needs no restart.
//!
//! [`HistoryNotifier`] wraps whatever notifier the agent uses and persists every
//! notification in SQLite (`notifications.list`, the ambient feed).

use async_trait::async_trait;
use orbit_core::paths::{Paths, Secrets};
use orbit_core::{ConfigStore, Notification, Notifier, NotifyReport, Result};
use orbit_push::{ApnsNotifier, LogNotifier, MultiNotifier};
use orbit_store::Store;
use std::sync::{Arc, Mutex};

pub struct AgentNotifier {
    paths: Paths,
    config: Arc<dyn ConfigStore>,
    log: Arc<LogNotifier>,
    /// (fingerprint of push config + key, notifier)
    apns: Mutex<Option<(String, Arc<ApnsNotifier>)>>,
}

impl AgentNotifier {
    pub fn new(paths: Paths, config: Arc<dyn ConfigStore>) -> Self {
        AgentNotifier {
            paths,
            config,
            log: Arc::new(LogNotifier::new(100)),
            apns: Mutex::new(None),
        }
    }

    /// Recent notifications (all of them, delivered or not).
    pub fn log(&self) -> Arc<LogNotifier> {
        self.log.clone()
    }

    fn apns(&self) -> Option<Arc<ApnsNotifier>> {
        let cfg = self.config.snapshot();
        let p = &cfg.push;
        if p.apns_team_id.is_empty()
            || p.apns_key_id.is_empty()
            || p.apns_topic.is_empty()
            || p.apns_key_secret.is_empty()
        {
            return None;
        }
        let secrets = Secrets::load(&self.paths.secrets_toml()).unwrap_or_default();
        let key = secrets.get_or_env(&p.apns_key_secret)?;
        let fp = format!(
            "{}|{}|{}|{}|{}",
            p.apns_team_id,
            p.apns_key_id,
            p.apns_topic,
            p.apns_key_secret,
            hex::encode(<sha2::Sha256 as sha2::Digest>::digest(key.as_bytes()))
        );
        let mut g = self.apns.lock().unwrap();
        if let Some((f, n)) = g.as_ref() {
            if *f == fp {
                return Some(n.clone());
            }
        }
        let config = self.config.clone();
        match ApnsNotifier::new(Arc::new(move || config.snapshot()), Arc::new(secrets)) {
            Ok(n) => {
                let n = Arc::new(n);
                *g = Some((fp, n.clone()));
                Some(n)
            }
            Err(e) => {
                tracing::warn!("APNs notifier unavailable: {e:#}");
                None
            }
        }
    }
}

#[async_trait]
impl Notifier for AgentNotifier {
    async fn notify(&self, n: Notification) -> Result<NotifyReport> {
        let mut inner: Vec<Arc<dyn Notifier>> = vec![];
        if let Some(a) = self.apns() {
            inner.push(a);
        }
        inner.push(self.log.clone());
        MultiNotifier::new(inner).notify(n).await
    }
}

// ---------------------------------------------------------------- history

/// SQLite schema of the notification history (namespace `notifications`).
pub const MIGRATIONS: &[&str] = &["CREATE TABLE notifications (
        id TEXT PRIMARY KEY, ts_ms INTEGER NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL,
        url TEXT NOT NULL, task_id TEXT NOT NULL);
     CREATE INDEX notifications_ts ON notifications(ts_ms);"];

/// Notification history kept in SQLite.
pub const RETENTION_MS: i64 = 30 * 24 * 3600 * 1000;

/// A sent notification (`notifications.list`).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct NotificationRecord {
    pub id: String,
    pub ts_ms: i64,
    pub title: String,
    pub body: String,
    pub url: String,
    pub task_id: String,
}

/// Persist a notification (and drop entries older than [`RETENTION_MS`]).
pub async fn record(store: &Store, n: &Notification) -> anyhow::Result<NotificationRecord> {
    let r = NotificationRecord {
        id: format!("n_{}", &uuid::Uuid::new_v4().simple().to_string()[..16]),
        ts_ms: orbit_core::now_ms(),
        title: n.title.clone(),
        body: n.body.clone(),
        url: n.url.clone(),
        task_id: n.task_id.clone(),
    };
    let row = r.clone();
    store
        .with(move |c| {
            c.execute(
                "INSERT INTO notifications(id, ts_ms, title, body, url, task_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![row.id, row.ts_ms, row.title, row.body, row.url, row.task_id],
            )?;
            c.execute(
                "DELETE FROM notifications WHERE ts_ms < ?1",
                [row.ts_ms - RETENTION_MS],
            )?;
            Ok(())
        })
        .await?;
    Ok(r)
}

/// Newest first, at most `limit`, optionally only those at or after `since_ms`.
pub async fn list(
    store: &Store,
    limit: usize,
    since_ms: Option<i64>,
) -> anyhow::Result<Vec<NotificationRecord>> {
    let since = since_ms.unwrap_or(i64::MIN);
    store
        .with(move |c| {
            let mut st = c.prepare(
                "SELECT id, ts_ms, title, body, url, task_id FROM notifications
                 WHERE ts_ms >= ?1 ORDER BY ts_ms DESC, rowid DESC LIMIT ?2",
            )?;
            let rows = st.query_map(rusqlite::params![since, limit as i64], |r| {
                Ok(NotificationRecord {
                    id: r.get(0)?,
                    ts_ms: r.get(1)?,
                    title: r.get(2)?,
                    body: r.get(3)?,
                    url: r.get(4)?,
                    task_id: r.get(5)?,
                })
            })?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })
        .await
}

/// Wraps the agent's notifier: every notification is persisted to the history before
/// it is delivered (whether delivery succeeds or not).
pub struct HistoryNotifier {
    inner: Arc<dyn Notifier>,
    store: Store,
}

impl HistoryNotifier {
    pub fn new(inner: Arc<dyn Notifier>, store: Store) -> Self {
        HistoryNotifier { inner, store }
    }
}

#[async_trait]
impl Notifier for HistoryNotifier {
    async fn notify(&self, n: Notification) -> Result<NotifyReport> {
        if let Err(e) = record(&self.store, &n).await {
            tracing::warn!("notification history: {e:#}");
        }
        self.inner.notify(n).await
    }
}
