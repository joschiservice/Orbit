//! `AssistantGate`: permission checks for automated callers, approvals and the audit log.

use crate::clock::Clock;
use crate::db::Db;
use async_trait::async_trait;
use orbit_core::{
    glob_match, Approval, ApprovalState, AuditEntry, Caller, ConfigStore, ErrorCode, Event,
    EventBus, IntentCtx, IntentDef, Notification, Notifier, OrbitError, Permission, PermissionGate,
    Result,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Pending approvals older than this expire.
pub const APPROVAL_TTL_MS: i64 = 7 * 24 * 3600 * 1000;
const MAX_AUDIT_INPUT: usize = 16 * 1024;

/// Hash of the canonical JSON form (object keys sorted) of an intent input.
pub fn input_hash(v: &serde_json::Value) -> String {
    fn canon(v: &serde_json::Value, out: &mut String) {
        match v {
            serde_json::Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::Value::String((*k).clone()).to_string());
                    out.push(':');
                    canon(&m[*k], out);
                }
                out.push('}');
            }
            serde_json::Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    canon(x, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut s = String::new();
    canon(v, &mut s);
    hex::encode(Sha256::digest(s.as_bytes()))
}

pub(crate) fn compact_json(v: &serde_json::Value, max: usize) -> String {
    let s = v.to_string();
    crate::truncate_chars(&s, max)
}

fn caller_task_id(c: &Caller) -> Option<&str> {
    match c {
        Caller::Task { task_id } => Some(task_id),
        _ => None,
    }
}

pub struct AssistantGate {
    node_name: String,
    db: Db,
    config: Arc<dyn ConfigStore>,
    events: EventBus,
    notifier: Option<Arc<dyn Notifier>>,
    clock: Arc<dyn Clock>,
}

impl AssistantGate {
    pub fn new(
        node_name: String,
        db: Db,
        config: Arc<dyn ConfigStore>,
        events: EventBus,
        notifier: Option<Arc<dyn Notifier>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        AssistantGate {
            node_name,
            db,
            config,
            events,
            notifier,
            clock,
        }
    }

    /// A grant in config that covers this call, if any.
    pub fn matching_grant(&self, caller: &Caller, def: &IntentDef) -> Option<orbit_core::Grant> {
        if def.permission == Permission::Destructive {
            return None;
        }
        let now = self.clock.now_ms();
        let cfg = self.config.snapshot();
        let task = caller_task_id(caller);
        cfg.grants
            .values()
            .find(|g| {
                glob_match(&g.intent, &def.name)
                    && g.permission >= def.permission
                    && (g.expires_ms == 0 || g.expires_ms > now)
                    && (g.task_id.is_empty() || Some(g.task_id.as_str()) == task)
            })
            .cloned()
    }

    /// Create a pending approval, emit `approvals.created` and push "Orbit wants to …".
    pub async fn create_approval(
        &self,
        caller: &Caller,
        intent: &str,
        title: &str,
        permission: Permission,
        input: &serde_json::Value,
        summary: Option<String>,
    ) -> Result<Approval> {
        let what = if title.is_empty() {
            intent.to_string()
        } else {
            title.to_string()
        };
        let summary = summary.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
            let kind = match permission {
                Permission::Destructive => " (destructive)",
                _ => "",
            };
            format!("{what}{kind}: {} {}", intent, compact_json(input, 300))
        });
        let (conversation_id, task_id) = match caller {
            Caller::Assistant {
                conversation_id, ..
            } => (conversation_id.clone(), String::new()),
            Caller::Task { task_id } => (String::new(), task_id.clone()),
            _ => (String::new(), String::new()),
        };
        let a = Approval {
            id: format!("ap_{}", uuid::Uuid::new_v4().simple()),
            intent: intent.to_string(),
            input: input.clone(),
            permission,
            summary,
            caller: caller.label(),
            conversation_id,
            task_id,
            state: ApprovalState::Pending,
            created_ms: self.clock.now_ms(),
            decided_ms: 0,
        };
        self.db.insert_approval(&a, &input_hash(input)).await?;
        self.events.emit(Event::new(
            "approvals.created",
            &self.node_name,
            serde_json::to_value(&a)?,
        ));
        if let Some(n) = &self.notifier {
            let mut lower = what.clone();
            if let Some(f) = lower.get(0..1) {
                lower = f.to_lowercase() + &lower[1..];
            }
            let note = Notification {
                title: format!("Orbit wants to {lower}"),
                body: a.summary.clone(),
                url: format!("orbit://approvals/{}", a.id),
                task_id: a.task_id.clone(),
                thread: format!("approval-{}", a.id),
            };
            match n.notify(note).await {
                Ok(r) if !r.errors.is_empty() => {
                    tracing::debug!(errors = ?r.errors, "approval push partially failed")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("approval push failed: {e}"),
            }
        }
        Ok(a)
    }

    /// Validate a user-granted approval for exactly this call and consume it.
    async fn check_approval(
        &self,
        id: &str,
        ctx: &IntentCtx,
        def: &IntentDef,
        input: &serde_json::Value,
    ) -> Result<()> {
        let Some((a, hash, used)) = self.db.get_approval(id).await? else {
            return Err(OrbitError::denied(format!("unknown approval {id}")));
        };
        if a.intent != def.name || hash != input_hash(input) {
            return Err(OrbitError::denied(format!(
                "approval {id} does not match this call"
            )));
        }
        if a.caller != ctx.caller.label() {
            return Err(OrbitError::denied(format!(
                "approval {id} belongs to {}",
                a.caller
            )));
        }
        match a.state {
            ApprovalState::Approved => {}
            ApprovalState::Pending => {
                return Err(OrbitError::approval_required(
                    id,
                    format!("approval {id} is still pending"),
                ))
            }
            ApprovalState::Denied => {
                return Err(OrbitError::denied(format!("the user denied {}", a.summary)))
            }
            ApprovalState::Expired => {
                return Err(OrbitError::denied(format!("approval {id} expired")))
            }
        }
        if used || !self.db.consume_approval(id).await? {
            return Err(OrbitError::denied(format!(
                "approval {id} was already used"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl PermissionGate for AssistantGate {
    async fn authorize(
        &self,
        ctx: &IntentCtx,
        def: &IntentDef,
        input: &serde_json::Value,
    ) -> Result<()> {
        if !ctx.caller.is_automated() {
            return Ok(());
        }
        if def.permission == Permission::Read {
            return Ok(());
        }
        if let Some(id) = ctx.approval_id.as_deref().filter(|s| !s.is_empty()) {
            return self.check_approval(id, ctx, def, input).await;
        }
        if def.permission == Permission::Write && self.matching_grant(&ctx.caller, def).is_some() {
            return Ok(());
        }
        let a = self
            .create_approval(
                &ctx.caller,
                &def.name,
                &def.title,
                def.permission,
                input,
                None,
            )
            .await?;
        Err(OrbitError::approval_required(
            &a.id,
            format!("needs approval: {}", a.summary),
        ))
    }

    async fn record(
        &self,
        ctx: &IntentCtx,
        def: &IntentDef,
        input: &serde_json::Value,
        outcome: &Result<serde_json::Value>,
    ) {
        if !ctx.caller.is_automated() && def.permission == Permission::Read {
            return;
        }
        let (outcome_s, detail, approval_from_err) = match outcome {
            Ok(_) => ("ok", String::new(), None),
            Err(e) => match e.code {
                ErrorCode::ApprovalRequired => (
                    "pending_approval",
                    e.message.clone(),
                    e.data
                        .get("approval_id")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                ),
                ErrorCode::PermissionDenied => ("denied", e.message.clone(), None),
                _ => ("error", format!("{}: {}", e.code.as_str(), e.message), None),
            },
        };
        let mut input = input.clone();
        if input.to_string().len() > MAX_AUDIT_INPUT {
            input = serde_json::json!({ "truncated": compact_json(&input, MAX_AUDIT_INPUT) });
        }
        let entry = AuditEntry {
            id: 0,
            ts_ms: self.clock.now_ms(),
            caller: ctx.caller.label(),
            intent: def.name.clone(),
            permission: def.permission,
            input,
            outcome: outcome_s.into(),
            detail,
            approval_id: ctx
                .approval_id
                .clone()
                .or(approval_from_err)
                .unwrap_or_default(),
            node: self.node_name.clone(),
        };
        if let Err(e) = self.db.insert_audit(&entry).await {
            tracing::warn!("audit insert failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hash_is_key_order_independent() {
        let a = serde_json::json!({"a": 1, "b": {"x": [1, 2], "y": "z"}});
        let b: serde_json::Value =
            serde_json::from_str(r#"{"b": {"y": "z", "x": [1, 2]}, "a": 1}"#).unwrap();
        assert_eq!(input_hash(&a), input_hash(&b));
        assert_ne!(input_hash(&a), input_hash(&serde_json::json!({"a": 2})));
    }
}
