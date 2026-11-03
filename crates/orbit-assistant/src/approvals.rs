//! Listing and deciding approvals; resuming the work that asked for them.

use crate::assistant::Assistant;
use crate::clock::Clock;
use crate::db::{approval_state_str, Db};
use crate::gate::APPROVAL_TTL_MS;
use crate::scheduler::Scheduler;
use orbit_core::{
    Approval, ApprovalState, ConfigEdit, ConfigStore, EditOp, ErrorCode, Grant, OrbitError,
    Permission, Result,
};
use std::sync::Arc;

pub struct Approvals {
    db: Db,
    config: Arc<dyn ConfigStore>,
    assistant: Arc<Assistant>,
    scheduler: Arc<Scheduler>,
    clock: Arc<dyn Clock>,
}

impl Approvals {
    pub(crate) fn new(
        db: Db,
        config: Arc<dyn ConfigStore>,
        assistant: Arc<Assistant>,
        scheduler: Arc<Scheduler>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Approvals {
            db,
            config,
            assistant,
            scheduler,
            clock,
        }
    }

    /// Most recent first; `state` filters ("pending", "approved", "denied", "expired").
    pub async fn list(&self, state: Option<&str>, limit: usize) -> Result<Vec<Approval>> {
        self.expire_old().await?;
        self.db
            .list_approvals(state.filter(|s| !s.is_empty()), limit)
            .await
    }

    async fn expire_old(&self) -> Result<()> {
        let now = self.clock.now_ms();
        for mut a in self
            .db
            .list_approvals(Some(approval_state_str(ApprovalState::Pending)), 1000)
            .await?
        {
            if now - a.created_ms > APPROVAL_TTL_MS {
                a.state = ApprovalState::Expired;
                a.decided_ms = now;
                self.db.update_approval(&a).await?;
            }
        }
        Ok(())
    }

    /// Approve or deny. `remember` on an approved write adds a standing `Grant` to config
    /// (scoped to the task when the approval came from one). Resumes the waiting work.
    pub async fn decide(&self, id: &str, approve: bool, remember: bool) -> Result<Approval> {
        self.expire_old().await?;
        let (mut a, _, _) = self
            .db
            .get_approval(id)
            .await?
            .ok_or_else(|| OrbitError::not_found(format!("approval {id}")))?;
        if a.state != ApprovalState::Pending {
            return Err(OrbitError::new(
                ErrorCode::Conflict,
                format!("approval {id} is already {}", approval_state_str(a.state)),
            ));
        }
        let now = self.clock.now_ms();
        a.state = if approve {
            ApprovalState::Approved
        } else {
            ApprovalState::Denied
        };
        a.decided_ms = now;
        self.db.update_approval(&a).await?;

        if approve && remember && a.permission == Permission::Write {
            let grant = Grant {
                id: format!("g_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
                intent: a.intent.clone(),
                task_id: a.task_id.clone(),
                permission: Permission::Write,
                created_ms: now,
                expires_ms: 0,
            };
            self.config.edit(ConfigEdit {
                ops: vec![EditOp::Set {
                    path: vec!["grants".into(), grant.id.clone()],
                    value: serde_json::to_value(&grant)?,
                }],
                message: format!(
                    "grant {} for {}",
                    grant.intent,
                    if grant.task_id.is_empty() {
                        "the assistant"
                    } else {
                        &grant.task_id
                    }
                ),
            })?;
        }

        if !a.conversation_id.is_empty() {
            if let Err(e) = self.assistant.resume_approval(&a).await {
                tracing::warn!(approval = %a.id, "resuming conversation failed: {e}");
            }
        } else if !a.task_id.is_empty() {
            if let Err(e) = self.scheduler.resume_approval(&a).await {
                tracing::warn!(approval = %a.id, "resuming task action failed: {e}");
            }
        }
        Ok(a)
    }
}
