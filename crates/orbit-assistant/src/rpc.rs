//! `AssistantRpc`: the anchor's `assistant.*`, `approvals.*`, `tasks.*` and `audit.list` methods.

use crate::runtime::AssistantRuntime;
use async_trait::async_trait;
use orbit_core::{ConfigEdit, EditOp, OrbitError, Result, RpcCtx, RpcHandler, TaskSpec, TaskState};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub struct AssistantRpc {
    rt: Arc<AssistantRuntime>,
}

impl AssistantRpc {
    pub fn new(rt: Arc<AssistantRuntime>) -> Self {
        AssistantRpc { rt }
    }
}

#[derive(Deserialize)]
struct AskParams {
    text: String,
    #[serde(default)]
    conversation_id: Option<String>,
    /// "" = Auto, a model id forces it; absent keeps the conversation's choice.
    #[serde(default)]
    model: Option<String>,
}

#[derive(Deserialize)]
struct IdParams {
    id: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LimitParams {
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct StateParams {
    state: Option<String>,
}

#[derive(Deserialize)]
struct DecideParams {
    id: String,
    approve: bool,
    #[serde(default)]
    remember: bool,
}

#[derive(Deserialize)]
struct RunsParams {
    id: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AuditParams {
    limit: Option<usize>,
    before_id: Option<i64>,
}

fn parse<T: serde::de::DeserializeOwned>(v: Value) -> Result<T> {
    let v = if v.is_null() { json!({}) } else { v };
    serde_json::from_value(v).map_err(|e| OrbitError::invalid(format!("bad params: {e}")))
}

fn task_path(id: &str) -> Vec<String> {
    vec!["tasks".into(), id.into()]
}

impl AssistantRuntime {
    fn task(&self, id: &str) -> Result<TaskSpec> {
        self.config()
            .snapshot()
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| OrbitError::not_found(format!("task {id}")))
    }

    fn write_task(&self, task: &TaskSpec, message: String) -> Result<()> {
        self.config().edit(ConfigEdit {
            ops: vec![EditOp::Set {
                path: task_path(&task.id),
                value: serde_json::to_value(task)?,
            }],
            message,
        })
    }

    fn set_task_state(&self, id: &str, state: TaskState) -> Result<TaskSpec> {
        let mut t = self.task(id)?;
        t.state = state;
        self.config().edit(ConfigEdit {
            ops: vec![EditOp::Set {
                path: vec!["tasks".into(), id.into(), "state".into()],
                value: serde_json::to_value(state)?,
            }],
            message: format!("task {}: {:?}", t.title, state).to_lowercase(),
        })?;
        Ok(t)
    }

    /// Arm a config task, or write a conversation's draft task to config as armed.
    pub async fn arm_task(&self, id: &str) -> Result<TaskSpec> {
        if self.config().snapshot().tasks.contains_key(id) {
            let t = self.set_task_state(id, TaskState::Armed)?;
            self.scheduler().rearmed(id);
            return Ok(t);
        }
        let (conv, _) = self
            .assistant()
            .draft_for_task(id)
            .await?
            .ok_or_else(|| OrbitError::not_found(format!("task {id}")))?;
        let mut task = conv
            .draft_task
            .ok_or_else(|| OrbitError::not_found(format!("task {id}")))?;
        task.state = TaskState::Armed;
        self.write_task(&task, format!("arm task {}", task.title))?;
        self.assistant().mark_draft_armed(&task).await?;
        Ok(task)
    }

    pub async fn update_task(&self, mut task: TaskSpec) -> Result<TaskSpec> {
        if task.id.trim().is_empty() {
            return Err(OrbitError::invalid("task id is required"));
        }
        if let orbit_core::Trigger::Cron { expr, tz } = &task.trigger {
            crate::scheduler::parse_cron(expr)
                .map_err(|e| OrbitError::invalid(format!("invalid cron: {e}")))?;
            if !tz.is_empty() && tz.parse::<chrono_tz::Tz>().is_err() {
                return Err(OrbitError::invalid(format!("unknown time zone {tz}")));
            }
        }
        if let orbit_core::Trigger::Interval { every_secs } = task.trigger {
            if every_secs < 60 {
                return Err(OrbitError::invalid("interval must be at least 60 seconds"));
            }
        }
        if task.created_ms == 0 {
            task.created_ms = orbit_core::now_ms();
        }
        self.write_task(&task, format!("update task {}", task.title))?;
        if task.state == TaskState::Armed {
            self.scheduler().rearmed(&task.id);
        }
        Ok(task)
    }
}

#[async_trait]
impl RpcHandler for AssistantRpc {
    fn methods(&self) -> Vec<String> {
        [
            "assistant.ask",
            "assistant.get",
            "assistant.list",
            "assistant.cancel",
            "assistant.delete",
            "assistant.models",
            "approvals.list",
            "approvals.decide",
            "tasks.list",
            "tasks.arm",
            "tasks.pause",
            "tasks.resume",
            "tasks.delete",
            "tasks.update",
            "tasks.runs",
            "audit.list",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    async fn call(&self, ctx: &RpcCtx, method: &str, params: Value) -> Result<Value> {
        let rt = &self.rt;
        match method {
            "assistant.ask" => {
                let p: AskParams = parse(params)?;
                let conv = rt
                    .assistant()
                    .ask(
                        &ctx.peer,
                        &p.text,
                        p.conversation_id.as_deref(),
                        p.model.as_deref(),
                    )
                    .await?;
                Ok(serde_json::to_value(conv)?)
            }
            "assistant.get" => {
                let p: IdParams = parse(params)?;
                Ok(serde_json::to_value(rt.assistant().get(&p.id).await?)?)
            }
            "assistant.list" => {
                let p: LimitParams = parse(params)?;
                Ok(serde_json::to_value(
                    rt.assistant().list(p.limit.unwrap_or(50).min(500)).await?,
                )?)
            }
            "assistant.cancel" => {
                let p: IdParams = parse(params)?;
                Ok(serde_json::to_value(rt.assistant().cancel(&p.id).await?)?)
            }
            "assistant.models" => Ok(rt.models().await),
            "assistant.delete" => {
                let p: IdParams = parse(params)?;
                Ok(serde_json::json!({ "deleted": rt.assistant().delete(&p.id).await? }))
            }
            "approvals.list" => {
                let p: StateParams = parse(params)?;
                Ok(serde_json::to_value(
                    rt.approvals().list(p.state.as_deref(), 200).await?,
                )?)
            }
            "approvals.decide" => {
                let p: DecideParams = parse(params)?;
                Ok(serde_json::to_value(
                    rt.approvals().decide(&p.id, p.approve, p.remember).await?,
                )?)
            }
            "tasks.list" => {
                let tasks: Vec<TaskSpec> = rt.config().snapshot().tasks.values().cloned().collect();
                Ok(serde_json::to_value(tasks)?)
            }
            "tasks.arm" => {
                let p: IdParams = parse(params)?;
                Ok(serde_json::to_value(rt.arm_task(&p.id).await?)?)
            }
            "tasks.pause" => {
                let p: IdParams = parse(params)?;
                Ok(serde_json::to_value(
                    rt.set_task_state(&p.id, TaskState::Paused)?,
                )?)
            }
            "tasks.resume" => {
                let p: IdParams = parse(params)?;
                let t = rt.set_task_state(&p.id, TaskState::Armed)?;
                rt.scheduler().rearmed(&p.id);
                Ok(serde_json::to_value(t)?)
            }
            "tasks.delete" => {
                let p: IdParams = parse(params)?;
                rt.task(&p.id)?;
                rt.config().edit(ConfigEdit {
                    ops: vec![EditOp::Delete {
                        path: task_path(&p.id),
                    }],
                    message: format!("delete task {}", p.id),
                })?;
                rt.db().delete_task_state(&p.id).await?;
                Ok(json!({}))
            }
            "tasks.update" => {
                let task: TaskSpec = parse(params)?;
                Ok(serde_json::to_value(rt.update_task(task).await?)?)
            }
            "tasks.runs" => {
                let p: RunsParams = parse(params)?;
                Ok(serde_json::to_value(
                    rt.db()
                        .list_runs(&p.id, p.limit.unwrap_or(50).min(1000))
                        .await?,
                )?)
            }
            "audit.list" => {
                let p: AuditParams = parse(params)?;
                Ok(serde_json::to_value(
                    rt.db()
                        .list_audit(p.limit.unwrap_or(100).min(1000), p.before_id)
                        .await?,
                )?)
            }
            other => Err(OrbitError::not_found(format!("unknown method {other}"))),
        }
    }
}
