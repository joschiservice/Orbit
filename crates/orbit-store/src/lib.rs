//! Node-local SQLite. One database per node (`ORBIT_HOME/orbit.db`).
//!
//! Crates register their own tables through [`Store::migrate`] with a unique
//! namespace; each namespace keeps an independent schema version. Access goes through
//! [`Store::with`] (blocking, run on tokio's blocking pool) to keep the API tiny.

use async_trait::async_trait;
use orbit_core::KvStore;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl Store {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> anyhow::Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS _schema (namespace TEXT PRIMARY KEY, version INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS kv (namespace TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
                 updated_ms INTEGER NOT NULL, PRIMARY KEY (namespace, key));",
        )?;
        Ok(Store {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Apply `migrations[i]` for every i >= current version of `namespace`.
    pub fn migrate(&self, namespace: &str, migrations: &[&str]) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        let current: i64 = conn
            .query_row(
                "SELECT version FROM _schema WHERE namespace=?1",
                [namespace],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        for (i, sql) in migrations.iter().enumerate().skip(current as usize) {
            conn.execute_batch(sql)?;
            conn.execute(
                "INSERT INTO _schema(namespace, version) VALUES(?1, ?2)
                 ON CONFLICT(namespace) DO UPDATE SET version=excluded.version",
                params![namespace, (i + 1) as i64],
            )?;
        }
        Ok(())
    }

    /// Run a closure with the connection on the blocking pool.
    pub async fn with<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> anyhow::Result<T> + Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let guard = conn.lock().unwrap();
            f(&guard)
        })
        .await?
    }

    /// Synchronous access (for use inside non-async code paths and tests).
    pub fn with_sync<T>(
        &self,
        f: impl FnOnce(&Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let guard = self.conn.lock().unwrap();
        f(&guard)
    }
}

#[async_trait]
impl KvStore for Store {
    async fn get(&self, namespace: &str, key: &str) -> Option<serde_json::Value> {
        let (ns, k) = (namespace.to_string(), key.to_string());
        self.with(move |c| {
            let v: Option<String> = c
                .query_row(
                    "SELECT value FROM kv WHERE namespace=?1 AND key=?2",
                    params![ns, k],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(v.and_then(|s| serde_json::from_str(&s).ok()))
        })
        .await
        .ok()
        .flatten()
    }

    async fn put(&self, namespace: &str, key: &str, value: serde_json::Value) {
        let (ns, k) = (namespace.to_string(), key.to_string());
        let r = self
            .with(move |c| {
                c.execute(
                    "INSERT INTO kv(namespace, key, value, updated_ms) VALUES(?1, ?2, ?3, ?4)
                     ON CONFLICT(namespace, key) DO UPDATE SET value=excluded.value, updated_ms=excluded.updated_ms",
                    params![ns, k, value.to_string(), orbit_core::now_ms()],
                )?;
                Ok(())
            })
            .await;
        if let Err(e) = r {
            tracing::warn!("kv put failed: {e:#}");
        }
    }

    async fn delete(&self, namespace: &str, key: &str) {
        let (ns, k) = (namespace.to_string(), key.to_string());
        let _ = self
            .with(move |c| {
                c.execute(
                    "DELETE FROM kv WHERE namespace=?1 AND key=?2",
                    params![ns, k],
                )?;
                Ok(())
            })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn kv_and_migrate() {
        let s = Store::open_in_memory().unwrap();
        s.migrate(
            "t",
            &[
                "CREATE TABLE a(x INTEGER);",
                "ALTER TABLE a ADD COLUMN y TEXT;",
            ],
        )
        .unwrap();
        s.migrate(
            "t",
            &[
                "CREATE TABLE a(x INTEGER);",
                "ALTER TABLE a ADD COLUMN y TEXT;",
            ],
        )
        .unwrap();
        s.put("ns", "k", serde_json::json!({"a": 1})).await;
        assert_eq!(s.get("ns", "k").await, Some(serde_json::json!({"a": 1})));
        s.delete("ns", "k").await;
        assert_eq!(s.get("ns", "k").await, None);
    }
}
