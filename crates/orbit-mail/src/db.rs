//! `state.db` (SQLite, WAL): accounts, per-folder sync state, message metadata, message
//! locations (folder + UIDVALIDITY + UID), threads and the daily download counter.

use crate::mime::{Addr, AttachmentInfo};
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::path::Path;
use std::sync::Mutex;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS accounts (
    id TEXT PRIMARY KEY,
    email TEXT NOT NULL,
    provider TEXT NOT NULL,
    mode TEXT NOT NULL,
    active INTEGER NOT NULL DEFAULT 1,
    backfill_done INTEGER NOT NULL DEFAULT 0,
    last_sync_ms INTEGER,
    created_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS folders (
    account TEXT NOT NULL,
    name TEXT NOT NULL,
    uidvalidity INTEGER NOT NULL,
    uidnext INTEGER NOT NULL,
    baseline_uid INTEGER NOT NULL,
    highestmodseq INTEGER,
    backfill_cursor INTEGER NOT NULL,
    backfill_done INTEGER NOT NULL DEFAULT 0,
    total INTEGER NOT NULL DEFAULT 0,
    resync_from INTEGER,
    last_expunge_check_ms INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account, name)
);
CREATE TABLE IF NOT EXISTS messages (
    id TEXT PRIMARY KEY,
    account TEXT NOT NULL,
    message_id TEXT,
    gm_msgid INTEGER,
    thread_id TEXT NOT NULL,
    date_ms INTEGER NOT NULL,
    from_addr TEXT NOT NULL,
    from_name TEXT NOT NULL,
    to_json TEXT NOT NULL,
    cc_json TEXT NOT NULL,
    subject TEXT NOT NULL,
    snippet TEXT NOT NULL,
    labels_json TEXT NOT NULL,
    flags_json TEXT NOT NULL,
    has_attachments INTEGER NOT NULL,
    attachments_json TEXT NOT NULL,
    size INTEGER NOT NULL,
    blob TEXT,
    deleted_on_server INTEGER NOT NULL DEFAULT 0,
    lang TEXT,
    created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS messages_thread ON messages (thread_id, date_ms);
CREATE INDEX IF NOT EXISTS messages_account_date ON messages (account, date_ms);
CREATE INDEX IF NOT EXISTS messages_msgid ON messages (account, message_id);
CREATE TABLE IF NOT EXISTS locations (
    account TEXT NOT NULL,
    folder TEXT NOT NULL,
    uidvalidity INTEGER NOT NULL,
    uid INTEGER NOT NULL,
    message TEXT NOT NULL,
    PRIMARY KEY (account, folder, uidvalidity, uid)
);
CREATE INDEX IF NOT EXISTS locations_message ON locations (message);
CREATE TABLE IF NOT EXISTS bandwidth (
    account TEXT NOT NULL,
    day TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    PRIMARY KEY (account, day)
);
-- Semantic search: int8 chunk vectors (see semantic.rs) and which messages are done.
CREATE TABLE IF NOT EXISTS embeddings (
    message TEXT NOT NULL,
    chunk INTEGER NOT NULL,
    model TEXT NOT NULL,
    scale REAL NOT NULL,
    vec BLOB NOT NULL,
    PRIMARY KEY (message, chunk)
);
CREATE TABLE IF NOT EXISTS embedded (
    message TEXT PRIMARY KEY,
    model TEXT NOT NULL,
    chunks INTEGER NOT NULL
);
"#;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MessageRow {
    pub id: String,
    pub account: String,
    pub message_id: Option<String>,
    pub gm_msgid: Option<u64>,
    pub thread_id: String,
    pub date_ms: i64,
    pub from: Addr,
    pub to: Vec<Addr>,
    pub cc: Vec<Addr>,
    pub subject: String,
    /// Light mode: ~2 KB of text; full mode: a short preview.
    pub snippet: String,
    pub labels: Vec<String>,
    pub flags: Vec<String>,
    pub has_attachments: bool,
    pub attachments: Vec<AttachmentInfo>,
    pub size: u64,
    /// sha256 of the archived raw message (full mode).
    pub blob: Option<String>,
    pub deleted_on_server: bool,
    pub lang: Option<String>,
    pub created_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FolderRow {
    pub account: String,
    pub name: String,
    pub uidvalidity: u32,
    pub uidnext: u32,
    /// UIDs >= baseline arrived after the first sync of this folder (= new mail).
    pub baseline_uid: u32,
    pub highestmodseq: Option<u64>,
    /// Backfill walks down from here (newest first); 0 = nothing left.
    pub backfill_cursor: u32,
    pub backfill_done: bool,
    /// Messages to backfill in this folder (for progress).
    pub total: u64,
    /// Set after a UIDVALIDITY change: the old validity whose locations are dropped
    /// once the resync completes.
    pub resync_from: Option<u32>,
    pub last_expunge_check_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountRow {
    pub id: String,
    pub email: String,
    pub provider: String,
    pub mode: String,
    pub active: bool,
    pub backfill_done: bool,
    pub last_sync_ms: Option<i64>,
}

pub struct Db {
    conn: Mutex<Connection>,
}

fn json<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "[]".into())
}

fn from_json<T: serde::de::DeserializeOwned + Default>(s: String) -> T {
    serde_json::from_str(&s).unwrap_or_default()
}

const MSG_COLS: &str = "id, account, message_id, gm_msgid, thread_id, date_ms, from_addr, from_name, to_json, cc_json, subject, snippet, labels_json, flags_json, has_attachments, attachments_json, size, blob, deleted_on_server, lang, created_ms";

fn msg_from_row(r: &Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        id: r.get(0)?,
        account: r.get(1)?,
        message_id: r.get(2)?,
        gm_msgid: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
        thread_id: r.get(4)?,
        date_ms: r.get(5)?,
        from: Addr {
            address: r.get(6)?,
            name: r.get(7)?,
        },
        to: from_json(r.get(8)?),
        cc: from_json(r.get(9)?),
        subject: r.get(10)?,
        snippet: r.get(11)?,
        labels: from_json(r.get(12)?),
        flags: from_json(r.get(13)?),
        has_attachments: r.get::<_, i64>(14)? != 0,
        attachments: from_json(r.get(15)?),
        size: r.get::<_, i64>(16)? as u64,
        blob: r.get(17)?,
        deleted_on_server: r.get::<_, i64>(18)? != 0,
        lang: r.get(19)?,
        created_ms: r.get(20)?,
    })
}

fn folder_from_row(r: &Row<'_>) -> rusqlite::Result<FolderRow> {
    Ok(FolderRow {
        account: r.get(0)?,
        name: r.get(1)?,
        uidvalidity: r.get::<_, i64>(2)? as u32,
        uidnext: r.get::<_, i64>(3)? as u32,
        baseline_uid: r.get::<_, i64>(4)? as u32,
        highestmodseq: r.get::<_, Option<i64>>(5)?.map(|v| v as u64),
        backfill_cursor: r.get::<_, i64>(6)? as u32,
        backfill_done: r.get::<_, i64>(7)? != 0,
        total: r.get::<_, i64>(8)? as u64,
        resync_from: r.get::<_, Option<i64>>(9)?.map(|v| v as u32),
        last_expunge_check_ms: r.get(10)?,
    })
}

const FOLDER_COLS: &str =
    "account, name, uidvalidity, uidnext, baseline_uid, highestmodseq, backfill_cursor, backfill_done, total, resync_from, last_expunge_check_ms";

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    fn c(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ------------------------------------------------------------ accounts

    pub fn upsert_account(&self, id: &str, email: &str, provider: &str, mode: &str) -> Result<()> {
        self.c().execute(
            "INSERT INTO accounts (id, email, provider, mode, active, created_ms) VALUES (?1, ?2, ?3, ?4, 1, ?5)
             ON CONFLICT(id) DO UPDATE SET email = excluded.email, provider = excluded.provider, mode = excluded.mode, active = 1",
            params![id, email, provider, mode, orbit_core::now_ms()],
        )?;
        Ok(())
    }

    /// Mark every account not in `ids` inactive (excluded from search, not deleted).
    pub fn deactivate_others(&self, ids: &[String]) -> Result<()> {
        let c = self.c();
        let all: Vec<String> = c
            .prepare("SELECT id FROM accounts")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in all {
            if !ids.contains(&id) {
                c.execute("UPDATE accounts SET active = 0 WHERE id = ?1", params![id])?;
            }
        }
        Ok(())
    }

    pub fn accounts(&self) -> Result<Vec<AccountRow>> {
        let c = self.c();
        let mut st = c.prepare("SELECT id, email, provider, mode, active, backfill_done, last_sync_ms FROM accounts ORDER BY id")?;
        let rows = st
            .query_map([], |r| {
                Ok(AccountRow {
                    id: r.get(0)?,
                    email: r.get(1)?,
                    provider: r.get(2)?,
                    mode: r.get(3)?,
                    active: r.get::<_, i64>(4)? != 0,
                    backfill_done: r.get::<_, i64>(5)? != 0,
                    last_sync_ms: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn account(&self, id: &str) -> Result<Option<AccountRow>> {
        Ok(self.accounts()?.into_iter().find(|a| a.id == id))
    }

    pub fn set_backfill_done(&self, id: &str, done: bool) -> Result<()> {
        self.c().execute(
            "UPDATE accounts SET backfill_done = ?2 WHERE id = ?1",
            params![id, done as i64],
        )?;
        Ok(())
    }

    pub fn set_last_sync(&self, id: &str, ms: i64) -> Result<()> {
        self.c().execute(
            "UPDATE accounts SET last_sync_ms = ?2 WHERE id = ?1",
            params![id, ms],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------ folders

    pub fn folder(&self, account: &str, name: &str) -> Result<Option<FolderRow>> {
        let c = self.c();
        Ok(c.query_row(
            &format!("SELECT {FOLDER_COLS} FROM folders WHERE account = ?1 AND name = ?2"),
            params![account, name],
            folder_from_row,
        )
        .optional()?)
    }

    pub fn folders(&self, account: &str) -> Result<Vec<FolderRow>> {
        let c = self.c();
        let mut st = c.prepare(&format!(
            "SELECT {FOLDER_COLS} FROM folders WHERE account = ?1 ORDER BY name"
        ))?;
        let rows = st
            .query_map(params![account], folder_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn save_folder(&self, f: &FolderRow) -> Result<()> {
        self.c().execute(
            &format!(
                "INSERT OR REPLACE INTO folders ({FOLDER_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
            ),
            params![
                f.account,
                f.name,
                f.uidvalidity as i64,
                f.uidnext as i64,
                f.baseline_uid as i64,
                f.highestmodseq.map(|v| v as i64),
                f.backfill_cursor as i64,
                f.backfill_done as i64,
                f.total as i64,
                f.resync_from.map(|v| v as i64),
                f.last_expunge_check_ms,
            ],
        )?;
        Ok(())
    }

    pub fn delete_folders_except(&self, account: &str, keep: &[String]) -> Result<Vec<String>> {
        let removed: Vec<String> = self
            .folders(account)?
            .into_iter()
            .map(|f| f.name)
            .filter(|n| !keep.contains(n))
            .collect();
        let c = self.c();
        for n in &removed {
            c.execute(
                "DELETE FROM folders WHERE account = ?1 AND name = ?2",
                params![account, n],
            )?;
        }
        Ok(removed)
    }

    // ------------------------------------------------------------ messages

    pub fn message(&self, id: &str) -> Result<Option<MessageRow>> {
        let c = self.c();
        Ok(c.query_row(
            &format!("SELECT {MSG_COLS} FROM messages WHERE id = ?1"),
            params![id],
            msg_from_row,
        )
        .optional()?)
    }

    pub fn messages(&self, ids: &[String]) -> Result<Vec<MessageRow>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(m) = self.message(id)? {
                out.push(m);
            }
        }
        Ok(out)
    }

    pub fn exists(&self, id: &str) -> Result<bool> {
        let c = self.c();
        Ok(
            c.query_row("SELECT 1 FROM messages WHERE id = ?1", params![id], |_| {
                Ok(())
            })
            .optional()?
            .is_some(),
        )
    }

    /// Insert or replace a message row.
    pub fn put_message(&self, m: &MessageRow) -> Result<()> {
        self.c().execute(
            &format!("INSERT OR REPLACE INTO messages ({MSG_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)"),
            params![
                m.id,
                m.account,
                m.message_id,
                m.gm_msgid.map(|v| v as i64),
                m.thread_id,
                m.date_ms,
                m.from.address,
                m.from.name,
                json(&m.to),
                json(&m.cc),
                m.subject,
                m.snippet,
                json(&m.labels),
                json(&m.flags),
                m.has_attachments as i64,
                json(&m.attachments),
                m.size as i64,
                m.blob,
                m.deleted_on_server as i64,
                m.lang,
                m.created_ms,
            ],
        )?;
        Ok(())
    }

    /// Message id of an earlier copy with the same RFC 5322 Message-ID in this account.
    pub fn find_by_message_id(&self, account: &str, message_id: &str) -> Result<Option<String>> {
        let c = self.c();
        Ok(c.query_row(
            "SELECT id FROM messages WHERE account = ?1 AND message_id = ?2 LIMIT 1",
            params![account, message_id],
            |r| r.get(0),
        )
        .optional()?)
    }

    /// Thread of the first message (in this account) whose Message-ID is in `ids`.
    pub fn thread_of_message_ids(&self, account: &str, ids: &[String]) -> Result<Option<String>> {
        for id in ids {
            let c = self.c();
            let t: Option<String> = c
                .query_row(
                    "SELECT thread_id FROM messages WHERE account = ?1 AND message_id = ?2 LIMIT 1",
                    params![account, id],
                    |r| r.get(0),
                )
                .optional()?;
            if t.is_some() {
                return Ok(t);
            }
        }
        Ok(None)
    }

    pub fn set_labels_flags(&self, id: &str, labels: &[String], flags: &[String]) -> Result<bool> {
        let n = self.c().execute(
            "UPDATE messages SET labels_json = ?2, flags_json = ?3 WHERE id = ?1 AND (labels_json != ?2 OR flags_json != ?3)",
            params![id, json(&labels), json(&flags)],
        )?;
        Ok(n > 0)
    }

    pub fn set_deleted(&self, id: &str, deleted: bool) -> Result<()> {
        self.c().execute(
            "UPDATE messages SET deleted_on_server = ?2 WHERE id = ?1",
            params![id, deleted as i64],
        )?;
        Ok(())
    }

    pub fn delete_message(&self, id: &str) -> Result<()> {
        let c = self.c();
        c.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
        c.execute("DELETE FROM locations WHERE message = ?1", params![id])?;
        c.execute("DELETE FROM embeddings WHERE message = ?1", params![id])?;
        c.execute("DELETE FROM embedded WHERE message = ?1", params![id])?;
        Ok(())
    }

    // ------------------------------------------------------------ embeddings

    /// Newest messages without vectors from `model`.
    pub fn unembedded(&self, model: &str, limit: usize) -> Result<Vec<MessageRow>> {
        let c = self.c();
        let mut st = c.prepare(&format!(
            "SELECT {MSG_COLS} FROM messages WHERE NOT EXISTS (SELECT 1 FROM embedded e WHERE e.message = messages.id AND e.model = ?1)
             ORDER BY date_ms DESC LIMIT ?2"
        ))?;
        let rows = st
            .query_map(params![model, limit as i64], msg_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// (messages with vectors from `model`, all messages).
    pub fn embedding_counts(&self, model: &str) -> Result<(u64, u64)> {
        let c = self.c();
        let done: i64 = c.query_row(
            "SELECT COUNT(*) FROM embedded WHERE model = ?1",
            params![model],
            |r| r.get(0),
        )?;
        let all: i64 = c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        Ok((done as u64, all as u64))
    }

    /// Replace a message's vectors (`(scale, int8 vector)` per chunk).
    pub fn put_embeddings(
        &self,
        message: &str,
        model: &str,
        chunks: &[(f32, Vec<i8>)],
    ) -> Result<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        tx.execute(
            "DELETE FROM embeddings WHERE message = ?1",
            params![message],
        )?;
        for (i, (scale, v)) in chunks.iter().enumerate() {
            let bytes: Vec<u8> = v.iter().map(|x| *x as u8).collect();
            tx.execute(
                "INSERT INTO embeddings (message, chunk, model, scale, vec) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![message, i as i64, model, *scale as f64, bytes],
            )?;
        }
        tx.execute(
            "INSERT INTO embedded (message, model, chunks) VALUES (?1, ?2, ?3)
             ON CONFLICT(message) DO UPDATE SET model = excluded.model, chunks = excluded.chunks",
            params![message, model, chunks.len() as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Every stored vector of `model`: (message, scale, int8 vector).
    pub fn all_embeddings(&self, model: &str) -> Result<Vec<(String, f32, Vec<i8>)>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT message, scale, vec FROM embeddings WHERE model = ?1 ORDER BY message, chunk",
        )?;
        let rows = st
            .query_map(params![model], |r| {
                let bytes: Vec<u8> = r.get(2)?;
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, f64>(1)? as f32,
                    bytes.into_iter().map(|b| b as i8).collect(),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Drop vectors of any other model (after switching the embedding model).
    pub fn drop_embeddings_except(&self, model: &str) -> Result<u64> {
        let c = self.c();
        let n = c.execute("DELETE FROM embeddings WHERE model != ?1", params![model])?;
        c.execute("DELETE FROM embedded WHERE model != ?1", params![model])?;
        Ok(n as u64)
    }

    /// The model most stored vectors came from (to load the index at startup).
    pub fn embedding_model(&self) -> Result<Option<String>> {
        let c = self.c();
        Ok(c.query_row(
            "SELECT model FROM embedded GROUP BY model ORDER BY COUNT(*) DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?)
    }

    pub fn thread(&self, thread_id: &str) -> Result<Vec<MessageRow>> {
        let c = self.c();
        let mut st = c.prepare(&format!(
            "SELECT {MSG_COLS} FROM messages WHERE thread_id = ?1 ORDER BY date_ms ASC"
        ))?;
        let rows = st
            .query_map(params![thread_id], msg_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Message ids of `account` dated before `cutoff_ms` (light-mode pruning).
    pub fn ids_older_than(&self, account: &str, cutoff_ms: i64) -> Result<Vec<String>> {
        let c = self.c();
        let mut st = c.prepare("SELECT id FROM messages WHERE account = ?1 AND date_ms < ?2")?;
        let rows = st
            .query_map(params![account, cutoff_ms], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn count_messages(&self, account: &str) -> Result<u64> {
        let c = self.c();
        Ok(c.query_row(
            "SELECT COUNT(*) FROM messages WHERE account = ?1",
            params![account],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }

    pub fn count_deleted(&self, account: &str) -> Result<u64> {
        let c = self.c();
        Ok(c.query_row(
            "SELECT COUNT(*) FROM messages WHERE account = ?1 AND deleted_on_server = 1",
            params![account],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }

    /// Messages whose subject, sender, recipients or snippet still hold undecoded text:
    /// raw ISO-2022-JP escapes or U+FFFD from a charset the parser couldn't decode.
    pub fn undecoded_ids(&self) -> Result<Vec<String>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT id FROM messages WHERE instr(subject || from_name || to_json || cc_json || snippet, char(27)) > 0
                OR instr(subject || from_name || to_json || cc_json || snippet, char(65533)) > 0",
        )?;
        let ids = st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(ids)
    }

    /// All message rows, in pages (for reindexing).
    pub fn messages_page(&self, after_rowid: i64, limit: usize) -> Result<Vec<(i64, MessageRow)>> {
        let c = self.c();
        let mut st = c.prepare(&format!(
            "SELECT rowid, {MSG_COLS} FROM messages WHERE rowid > ?1 ORDER BY rowid LIMIT ?2"
        ))?;
        let rows = st
            .query_map(params![after_rowid, limit as i64], |r| {
                let rowid: i64 = r.get(0)?;
                // Shift columns by one: build a row view via indices.
                Ok((
                    rowid,
                    MessageRow {
                        id: r.get(1)?,
                        account: r.get(2)?,
                        message_id: r.get(3)?,
                        gm_msgid: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                        thread_id: r.get(5)?,
                        date_ms: r.get(6)?,
                        from: Addr {
                            address: r.get(7)?,
                            name: r.get(8)?,
                        },
                        to: from_json(r.get(9)?),
                        cc: from_json(r.get(10)?),
                        subject: r.get(11)?,
                        snippet: r.get(12)?,
                        labels: from_json(r.get(13)?),
                        flags: from_json(r.get(14)?),
                        has_attachments: r.get::<_, i64>(15)? != 0,
                        attachments: from_json(r.get(16)?),
                        size: r.get::<_, i64>(17)? as u64,
                        blob: r.get(18)?,
                        deleted_on_server: r.get::<_, i64>(19)? != 0,
                        lang: r.get(20)?,
                        created_ms: r.get(21)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    // ------------------------------------------------------------ locations

    pub fn location(
        &self,
        account: &str,
        folder: &str,
        uidvalidity: u32,
        uid: u32,
    ) -> Result<Option<String>> {
        let c = self.c();
        Ok(c.query_row(
            "SELECT message FROM locations WHERE account = ?1 AND folder = ?2 AND uidvalidity = ?3 AND uid = ?4",
            params![account, folder, uidvalidity as i64, uid as i64],
            |r| r.get(0),
        )
        .optional()?)
    }

    pub fn add_location(
        &self,
        account: &str,
        folder: &str,
        uidvalidity: u32,
        uid: u32,
        message: &str,
    ) -> Result<()> {
        self.c().execute(
            "INSERT OR REPLACE INTO locations (account, folder, uidvalidity, uid, message) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![account, folder, uidvalidity as i64, uid as i64, message],
        )?;
        Ok(())
    }

    /// (uid, message) of a folder at one UIDVALIDITY, ascending by uid.
    pub fn folder_locations(
        &self,
        account: &str,
        folder: &str,
        uidvalidity: u32,
    ) -> Result<Vec<(u32, String)>> {
        let c = self.c();
        let mut st = c.prepare("SELECT uid, message FROM locations WHERE account = ?1 AND folder = ?2 AND uidvalidity = ?3 ORDER BY uid")?;
        let rows = st
            .query_map(params![account, folder, uidvalidity as i64], |r| {
                Ok((r.get::<_, i64>(0)? as u32, r.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn count_folder_locations(
        &self,
        account: &str,
        folder: &str,
        uidvalidity: u32,
    ) -> Result<u64> {
        let c = self.c();
        Ok(c.query_row(
            "SELECT COUNT(*) FROM locations WHERE account = ?1 AND folder = ?2 AND uidvalidity = ?3",
            params![account, folder, uidvalidity as i64],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }

    /// Any location of a message: (folder, uidvalidity, uid).
    pub fn locations_of(&self, message: &str) -> Result<Vec<(String, u32, u32)>> {
        let c = self.c();
        let mut st =
            c.prepare("SELECT folder, uidvalidity, uid FROM locations WHERE message = ?1")?;
        let rows = st
            .query_map(params![message], |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, i64>(1)? as u32,
                    r.get::<_, i64>(2)? as u32,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn remove_location(
        &self,
        account: &str,
        folder: &str,
        uidvalidity: u32,
        uid: u32,
    ) -> Result<()> {
        self.c().execute(
            "DELETE FROM locations WHERE account = ?1 AND folder = ?2 AND uidvalidity = ?3 AND uid = ?4",
            params![account, folder, uidvalidity as i64, uid as i64],
        )?;
        Ok(())
    }

    /// Drop the locations of a folder at every UIDVALIDITY except `keep`; returns the
    /// affected message ids.
    pub fn drop_stale_locations(
        &self,
        account: &str,
        folder: &str,
        keep: u32,
    ) -> Result<Vec<String>> {
        let c = self.c();
        let ids: Vec<String> = c
            .prepare("SELECT DISTINCT message FROM locations WHERE account = ?1 AND folder = ?2 AND uidvalidity != ?3")?
            .query_map(params![account, folder, keep as i64], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        c.execute(
            "DELETE FROM locations WHERE account = ?1 AND folder = ?2 AND uidvalidity != ?3",
            params![account, folder, keep as i64],
        )?;
        Ok(ids)
    }

    pub fn location_count(&self, message: &str) -> Result<u64> {
        let c = self.c();
        Ok(c.query_row(
            "SELECT COUNT(*) FROM locations WHERE message = ?1",
            params![message],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }

    /// Labels of a message derived from its locations' folders (generic IMAP).
    pub fn location_folders(&self, message: &str) -> Result<Vec<String>> {
        let mut f: Vec<String> = self
            .locations_of(message)?
            .into_iter()
            .map(|(f, _, _)| f)
            .collect();
        f.sort();
        f.dedup();
        Ok(f)
    }

    // ------------------------------------------------------------ bandwidth

    pub fn add_bandwidth(&self, account: &str, day: &str, bytes: u64) -> Result<()> {
        self.c().execute(
            "INSERT INTO bandwidth (account, day, bytes) VALUES (?1, ?2, ?3) ON CONFLICT(account, day) DO UPDATE SET bytes = bytes + excluded.bytes",
            params![account, day, bytes as i64],
        )?;
        Ok(())
    }

    pub fn bandwidth(&self, account: &str, day: &str) -> Result<u64> {
        let c = self.c();
        Ok(c.query_row(
            "SELECT bytes FROM bandwidth WHERE account = ?1 AND day = ?2",
            params![account, day],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_account("a", "a@x.y", "imap", "full").unwrap();
        db.upsert_account("b", "b@x.y", "gmail", "light").unwrap();
        db.deactivate_others(&["a".into()]).unwrap();
        let acc = db.accounts().unwrap();
        assert!(acc.iter().find(|x| x.id == "a").unwrap().active);
        assert!(!acc.iter().find(|x| x.id == "b").unwrap().active);
        let m = MessageRow {
            id: "a.1".into(),
            account: "a".into(),
            message_id: Some("m1@x".into()),
            thread_id: "a.t1".into(),
            date_ms: 5,
            subject: "Hi".into(),
            labels: vec!["inbox".into()],
            attachments: vec![AttachmentInfo {
                index: 0,
                filename: "x.pdf".into(),
                mime: "application/pdf".into(),
                size: 3,
                inline: false,
            }],
            ..Default::default()
        };
        db.put_message(&m).unwrap();
        assert_eq!(db.message("a.1").unwrap().unwrap(), m);
        assert_eq!(
            db.find_by_message_id("a", "m1@x").unwrap().as_deref(),
            Some("a.1")
        );
        assert!(db
            .set_labels_flags("a.1", &["inbox".into(), "work".into()], &[])
            .unwrap());
        assert!(!db
            .set_labels_flags("a.1", &["inbox".into(), "work".into()], &[])
            .unwrap());
        db.add_location("a", "INBOX", 7, 3, "a.1").unwrap();
        db.add_location("a", "INBOX", 8, 1, "a.1").unwrap();
        assert_eq!(
            db.location("a", "INBOX", 7, 3).unwrap().as_deref(),
            Some("a.1")
        );
        assert_eq!(
            db.drop_stale_locations("a", "INBOX", 8).unwrap(),
            vec!["a.1".to_string()]
        );
        assert_eq!(db.location_count("a.1").unwrap(), 1);
        assert_eq!(db.thread("a.t1").unwrap().len(), 1);
        assert_eq!(db.ids_older_than("a", 6).unwrap(), vec!["a.1".to_string()]);
        db.add_bandwidth("a", "2026-10-29", 10).unwrap();
        db.add_bandwidth("a", "2026-10-29", 5).unwrap();
        assert_eq!(db.bandwidth("a", "2026-10-29").unwrap(), 15);
        let page = db.messages_page(0, 10).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].1, db.message("a.1").unwrap().unwrap());
        db.delete_message("a.1").unwrap();
        assert!(db.message("a.1").unwrap().is_none());
        assert_eq!(db.location_count("a.1").unwrap(), 0);
        let f = FolderRow {
            account: "a".into(),
            name: "INBOX".into(),
            uidvalidity: 8,
            uidnext: 10,
            baseline_uid: 10,
            backfill_cursor: 9,
            ..Default::default()
        };
        db.save_folder(&f).unwrap();
        assert_eq!(db.folder("a", "INBOX").unwrap().unwrap(), f);
    }
}
