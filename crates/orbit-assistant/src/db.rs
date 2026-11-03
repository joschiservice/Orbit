//! Anchor-local SQLite tables for the assistant (namespace `assistant`).

use orbit_core::{
    Approval, ApprovalState, AuditEntry, Conversation, OrbitError, Permission, Result, TaskRun,
};
use orbit_store::Store;
use rusqlite::{params, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

const MIGRATIONS: &[&str] = &["CREATE TABLE assistant_approvals (
        id TEXT PRIMARY KEY,
        json TEXT NOT NULL,
        state TEXT NOT NULL,
        input_hash TEXT NOT NULL,
        used INTEGER NOT NULL DEFAULT 0,
        created_ms INTEGER NOT NULL
     );
     CREATE INDEX assistant_approvals_state ON assistant_approvals(state, created_ms);
     CREATE TABLE assistant_audit (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        ts_ms INTEGER NOT NULL,
        caller TEXT NOT NULL,
        intent TEXT NOT NULL,
        permission TEXT NOT NULL,
        input TEXT NOT NULL,
        outcome TEXT NOT NULL,
        detail TEXT NOT NULL,
        approval_id TEXT NOT NULL,
        node TEXT NOT NULL
     );
     CREATE TABLE assistant_conversations (
        id TEXT PRIMARY KEY,
        device TEXT NOT NULL,
        json TEXT NOT NULL,
        state_json TEXT NOT NULL DEFAULT 'null',
        draft_task_id TEXT NOT NULL DEFAULT '',
        updated_ms INTEGER NOT NULL
     );
     CREATE INDEX assistant_conversations_draft ON assistant_conversations(draft_task_id);
     CREATE TABLE assistant_task_runs (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        task_id TEXT NOT NULL,
        ts_ms INTEGER NOT NULL,
        outcome TEXT NOT NULL,
        detail TEXT NOT NULL
     );
     CREATE INDEX assistant_task_runs_task ON assistant_task_runs(task_id, id);
     CREATE TABLE assistant_task_state (
        task_id TEXT PRIMARY KEY,
        json TEXT NOT NULL
     );"];

fn db_err(e: anyhow::Error) -> OrbitError {
    OrbitError::internal(format!("db: {e:#}"))
}

fn perm_str(p: Permission) -> &'static str {
    match p {
        Permission::Read => "read",
        Permission::Write => "write",
        Permission::Destructive => "destructive",
    }
}

pub(crate) fn approval_state_str(s: ApprovalState) -> &'static str {
    match s {
        ApprovalState::Pending => "pending",
        ApprovalState::Approved => "approved",
        ApprovalState::Denied => "denied",
        ApprovalState::Expired => "expired",
    }
}

/// Per-task scheduler state (persisted so restarts don't re-run or forget baselines).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskState {
    /// Previous check result (`last` in the condition context).
    pub last_result: serde_json::Value,
    pub last_run_ms: i64,
    /// First time the scheduler saw the task armed (cron base).
    pub seen_ms: i64,
    /// Fuzzy checks waiting for the model.
    pub pending: Vec<PendingFuzzy>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PendingFuzzy {
    /// The full condition context at match time.
    pub ctx: serde_json::Value,
    pub attempts: u32,
    pub next_retry_ms: i64,
    pub created_ms: i64,
}

#[derive(Clone)]
pub struct Db {
    store: Store,
}

impl Db {
    pub fn new(store: Store) -> anyhow::Result<Self> {
        store.migrate("assistant", MIGRATIONS)?;
        Ok(Db { store })
    }

    // ------------------------------------------------------------ approvals

    pub async fn insert_approval(&self, a: &Approval, input_hash: &str) -> Result<()> {
        let (id, json, state, hash, created) = (
            a.id.clone(),
            serde_json::to_string(a)?,
            approval_state_str(a.state).to_string(),
            input_hash.to_string(),
            a.created_ms,
        );
        self.store
            .with(move |c| {
                c.execute(
                    "INSERT INTO assistant_approvals(id, json, state, input_hash, used, created_ms) VALUES(?1,?2,?3,?4,0,?5)",
                    params![id, json, state, hash, created],
                )?;
                Ok(())
            })
            .await
            .map_err(db_err)
    }

    /// Returns (approval, input_hash, used).
    pub async fn get_approval(&self, id: &str) -> Result<Option<(Approval, String, bool)>> {
        let id = id.to_string();
        let row: Option<(String, String, i64)> = self
            .store
            .with(move |c| {
                Ok(c.query_row(
                    "SELECT json, input_hash, used FROM assistant_approvals WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?)
            })
            .await
            .map_err(db_err)?;
        match row {
            Some((json, hash, used)) => Ok(Some((serde_json::from_str(&json)?, hash, used != 0))),
            None => Ok(None),
        }
    }

    pub async fn update_approval(&self, a: &Approval) -> Result<()> {
        let (id, json, state) = (
            a.id.clone(),
            serde_json::to_string(a)?,
            approval_state_str(a.state).to_string(),
        );
        self.store
            .with(move |c| {
                c.execute(
                    "UPDATE assistant_approvals SET json=?2, state=?3 WHERE id=?1",
                    params![id, json, state],
                )?;
                Ok(())
            })
            .await
            .map_err(db_err)
    }

    /// Atomically mark an approval as used. Returns false if it was already used.
    pub async fn consume_approval(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.store
            .with(move |c| {
                Ok(c.execute(
                    "UPDATE assistant_approvals SET used=1 WHERE id=?1 AND used=0",
                    [id],
                )? == 1)
            })
            .await
            .map_err(db_err)
    }

    pub async fn list_approvals(&self, state: Option<&str>, limit: usize) -> Result<Vec<Approval>> {
        let state = state.map(String::from);
        let rows: Vec<String> = self
            .store
            .with(move |c| {
                let mut out = Vec::new();
                match state {
                    Some(s) => {
                        let mut st = c.prepare("SELECT json FROM assistant_approvals WHERE state=?1 ORDER BY created_ms DESC LIMIT ?2")?;
                        for r in st.query_map(params![s, limit as i64], |r| r.get::<_, String>(0))? {
                            out.push(r?);
                        }
                    }
                    None => {
                        let mut st = c.prepare("SELECT json FROM assistant_approvals ORDER BY created_ms DESC LIMIT ?1")?;
                        for r in st.query_map(params![limit as i64], |r| r.get::<_, String>(0))? {
                            out.push(r?);
                        }
                    }
                }
                Ok(out)
            })
            .await
            .map_err(db_err)?;
        rows.iter().map(|j| Ok(serde_json::from_str(j)?)).collect()
    }

    // ------------------------------------------------------------ audit

    pub async fn insert_audit(&self, e: &AuditEntry) -> Result<i64> {
        let e = e.clone();
        self.store
            .with(move |c| {
                c.execute(
                    "INSERT INTO assistant_audit(ts_ms, caller, intent, permission, input, outcome, detail, approval_id, node)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![e.ts_ms, e.caller, e.intent, perm_str(e.permission), e.input.to_string(), e.outcome, e.detail, e.approval_id, e.node],
                )?;
                Ok(c.last_insert_rowid())
            })
            .await
            .map_err(db_err)
    }

    pub async fn list_audit(
        &self,
        limit: usize,
        before_id: Option<i64>,
    ) -> Result<Vec<AuditEntry>> {
        let before = before_id.unwrap_or(i64::MAX);
        self.store
            .with(move |c| {
                let mut st = c.prepare(
                    "SELECT id, ts_ms, caller, intent, permission, input, outcome, detail, approval_id, node
                     FROM assistant_audit WHERE id < ?1 ORDER BY id DESC LIMIT ?2",
                )?;
                let rows = st.query_map(params![before, limit as i64], |r| {
                    let perm: String = r.get(4)?;
                    let input: String = r.get(5)?;
                    Ok(AuditEntry {
                        id: r.get(0)?,
                        ts_ms: r.get(1)?,
                        caller: r.get(2)?,
                        intent: r.get(3)?,
                        permission: serde_json::from_value(serde_json::Value::String(perm)).unwrap_or(Permission::Read),
                        input: serde_json::from_str(&input).unwrap_or(serde_json::Value::Null),
                        outcome: r.get(6)?,
                        detail: r.get(7)?,
                        approval_id: r.get(8)?,
                        node: r.get(9)?,
                    })
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
            .map_err(db_err)
    }

    // ------------------------------------------------------------ conversations

    pub async fn save_conversation(&self, device: &str, conv: &Conversation) -> Result<()> {
        let (id, device, json, draft, updated) = (
            conv.id.clone(),
            device.to_string(),
            serde_json::to_string(conv)?,
            conv.draft_task
                .as_ref()
                .map(|t| t.id.clone())
                .unwrap_or_default(),
            conv.updated_ms,
        );
        self.store
            .with(move |c| {
                c.execute(
                    "INSERT INTO assistant_conversations(id, device, json, draft_task_id, updated_ms) VALUES(?1,?2,?3,?4,?5)
                     ON CONFLICT(id) DO UPDATE SET json=excluded.json, draft_task_id=excluded.draft_task_id, updated_ms=excluded.updated_ms",
                    params![id, device, json, draft, updated],
                )?;
                Ok(())
            })
            .await
            .map_err(db_err)
    }

    /// Returns (conversation, device).
    pub async fn get_conversation(&self, id: &str) -> Result<Option<(Conversation, String)>> {
        let id = id.to_string();
        let row: Option<(String, String)> = self
            .store
            .with(move |c| {
                Ok(c.query_row(
                    "SELECT json, device FROM assistant_conversations WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?)
            })
            .await
            .map_err(db_err)?;
        match row {
            Some((json, device)) => Ok(Some((serde_json::from_str(&json)?, device))),
            None => Ok(None),
        }
    }

    pub async fn conversation_by_draft(
        &self,
        task_id: &str,
    ) -> Result<Option<(Conversation, String)>> {
        let tid = task_id.to_string();
        let id: Option<String> = self
            .store
            .with(move |c| {
                Ok(c.query_row(
                    "SELECT id FROM assistant_conversations WHERE draft_task_id=?1 ORDER BY updated_ms DESC LIMIT 1",
                    [tid],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .await
            .map_err(db_err)?;
        match id {
            Some(id) => self.get_conversation(&id).await,
            None => Ok(None),
        }
    }

    pub async fn delete_conversation(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.store
            .with(move |c| {
                Ok(c.execute("DELETE FROM assistant_conversations WHERE id=?1", [id])? > 0)
            })
            .await
            .map_err(db_err)
    }

    pub async fn list_conversations(&self, limit: usize) -> Result<Vec<Conversation>> {
        let rows: Vec<String> = self
            .store
            .with(move |c| {
                let mut st = c.prepare(
                    "SELECT json FROM assistant_conversations ORDER BY updated_ms DESC LIMIT ?1",
                )?;
                let rows = st.query_map([limit as i64], |r| r.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
            .map_err(db_err)?;
        rows.iter().map(|j| Ok(serde_json::from_str(j)?)).collect()
    }

    pub async fn save_conversation_state<T: Serialize>(&self, id: &str, state: &T) -> Result<()> {
        let (id, json) = (id.to_string(), serde_json::to_string(state)?);
        self.store
            .with(move |c| {
                c.execute(
                    "UPDATE assistant_conversations SET state_json=?2 WHERE id=?1",
                    params![id, json],
                )?;
                Ok(())
            })
            .await
            .map_err(db_err)
    }

    pub async fn conversation_state<T: DeserializeOwned>(&self, id: &str) -> Result<Option<T>> {
        let id = id.to_string();
        let json: Option<String> = self
            .store
            .with(move |c| {
                Ok(c.query_row(
                    "SELECT state_json FROM assistant_conversations WHERE id=?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .await
            .map_err(db_err)?;
        match json {
            Some(j) if j != "null" => Ok(serde_json::from_str(&j).ok()),
            _ => Ok(None),
        }
    }

    // ------------------------------------------------------------ tasks

    pub async fn insert_run(&self, run: &TaskRun) -> Result<()> {
        let run = run.clone();
        self.store
            .with(move |c| {
                c.execute(
                    "INSERT INTO assistant_task_runs(task_id, ts_ms, outcome, detail) VALUES(?1,?2,?3,?4)",
                    params![run.task_id, run.ts_ms, run.outcome, run.detail],
                )?;
                Ok(())
            })
            .await
            .map_err(db_err)
    }

    /// Most recent first.
    pub async fn list_runs(&self, task_id: &str, limit: usize) -> Result<Vec<TaskRun>> {
        let tid = task_id.to_string();
        self.store
            .with(move |c| {
                let mut st =
                    c.prepare("SELECT task_id, ts_ms, outcome, detail FROM assistant_task_runs WHERE task_id=?1 ORDER BY id DESC LIMIT ?2")?;
                let rows = st.query_map(params![tid, limit as i64], |r| {
                    Ok(TaskRun { task_id: r.get(0)?, ts_ms: r.get(1)?, outcome: r.get(2)?, detail: r.get(3)? })
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
            .map_err(db_err)
    }

    pub async fn task_state(&self, task_id: &str) -> Result<TaskState> {
        let tid = task_id.to_string();
        let json: Option<String> = self
            .store
            .with(move |c| {
                Ok(c.query_row(
                    "SELECT json FROM assistant_task_state WHERE task_id=?1",
                    [tid],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .await
            .map_err(db_err)?;
        Ok(json
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default())
    }

    pub async fn save_task_state(&self, task_id: &str, st: &TaskState) -> Result<()> {
        let (tid, json) = (task_id.to_string(), serde_json::to_string(st)?);
        self.store
            .with(move |c| {
                c.execute(
                    "INSERT INTO assistant_task_state(task_id, json) VALUES(?1,?2) ON CONFLICT(task_id) DO UPDATE SET json=excluded.json",
                    params![tid, json],
                )?;
                Ok(())
            })
            .await
            .map_err(db_err)
    }

    pub async fn delete_task_state(&self, task_id: &str) -> Result<()> {
        let tid = task_id.to_string();
        self.store
            .with(move |c| {
                c.execute("DELETE FROM assistant_task_state WHERE task_id=?1", [tid])?;
                Ok(())
            })
            .await
            .map_err(db_err)
    }
}
