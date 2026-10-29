//! Default permission gate used until `orbit-assistant` provides the real one
//! (approvals, grants, audit log).

use async_trait::async_trait;
use orbit_core::{IntentCtx, IntentDef, OrbitError, Permission, PermissionGate, Result};
use serde_json::Value;

/// `User`/`System`: allowed. Automated callers: read allowed; write/destructive
/// need an `approval_id` (not verified here). Audit goes to the tracing log.
pub struct BasicGate;

#[async_trait]
impl PermissionGate for BasicGate {
    async fn authorize(&self, ctx: &IntentCtx, def: &IntentDef, _input: &Value) -> Result<()> {
        if !ctx.caller.is_automated()
            || def.permission == Permission::Read
            || ctx.approval_id.is_some()
        {
            return Ok(());
        }
        Err(OrbitError::denied(format!(
            "{} ({:?}) needs approval for {}",
            def.name,
            def.permission,
            ctx.caller.label()
        )))
    }

    async fn record(
        &self,
        ctx: &IntentCtx,
        def: &IntentDef,
        _input: &Value,
        outcome: &Result<Value>,
    ) {
        let outcome = match outcome {
            Ok(_) => "ok".to_string(),
            Err(e) => format!("{}: {}", e.code.as_str(), e.message),
        };
        tracing::info!(target: "orbit::audit", caller = %ctx.caller.label(), intent = %def.name, permission = ?def.permission, %outcome, "audit");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_core::{Caller, DeviceKey};

    fn def(p: Permission) -> IntentDef {
        IntentDef {
            name: "x".into(),
            title: String::new(),
            description: String::new(),
            permission: p,
            input_schema: Value::Null,
            output_schema: Value::Null,
            node: String::new(),
            adapter: String::new(),
            internal: false,
        }
    }

    #[tokio::test]
    async fn rules() {
        let g = BasicGate;
        let user = IntentCtx::user(DeviceKey::generate().id());
        let task = IntentCtx {
            caller: Caller::Task {
                task_id: "t".into(),
            },
            approval_id: None,
        };
        let approved = IntentCtx {
            caller: Caller::Task {
                task_id: "t".into(),
            },
            approval_id: Some("a".into()),
        };
        assert!(g
            .authorize(&user, &def(Permission::Destructive), &Value::Null)
            .await
            .is_ok());
        assert!(g
            .authorize(&task, &def(Permission::Read), &Value::Null)
            .await
            .is_ok());
        assert!(g
            .authorize(&task, &def(Permission::Write), &Value::Null)
            .await
            .is_err());
        assert!(g
            .authorize(&approved, &def(Permission::Write), &Value::Null)
            .await
            .is_ok());
    }
}
