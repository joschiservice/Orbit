//! Gate, approvals, grants and the audit log.

mod common;

use common::*;
use orbit_core::*;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn counter(h: &Harness, intent: &str) -> Arc<AtomicUsize> {
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    h.inv.handle(intent, move |input| {
        n2.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"ok": true, "input": input}))
    });
    n
}

fn task_ctx(id: &str) -> IntentCtx {
    IntentCtx {
        caller: Caller::Task { task_id: id.into() },
        approval_id: None,
    }
}

fn approval_id(e: &OrbitError) -> String {
    assert_eq!(e.code, ErrorCode::ApprovalRequired, "{e:?}");
    e.data["approval_id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn write_in_conversation_waits_for_approval_and_runs_once() {
    let h = harness();
    let restarts = counter(&h, "orbit.service.restart");
    let mut rx = h.events.subscribe();
    h.inv
        .llm_json(route("one_off", &["orbit.service.restart"], &[], 1, true));
    h.inv.llm_json(json!({"action": "call", "intent": "orbit.service.restart", "input": {"service": "paperless"}, "why": "Restart paperless as asked"}));
    let conv =
        h.rt.assistant()
            .ask(&user(), "Restart paperless", None, None)
            .await
            .unwrap();
    let conv = h
        .wait_status(&conv.id, &["waiting_approval", "done", "error"])
        .await;
    assert_eq!(conv.status, "waiting_approval");
    assert_eq!(conv.pending_approvals.len(), 1);
    assert_eq!(restarts.load(Ordering::SeqCst), 0);
    let ap_id = conv.pending_approvals[0].clone();
    // Escalation: writes → work tier for the loop.
    assert_eq!(h.inv.llm_tiers(), vec![Tier::Quick, Tier::Work]);

    // approvals.created event + push.
    let mut created = None;
    while let Ok(ev) = rx.try_recv() {
        if ev.name == "approvals.created" {
            created = Some(ev);
        }
    }
    let created: Approval =
        serde_json::from_value(created.expect("approvals.created").payload).unwrap();
    assert_eq!(created.id, ap_id);
    assert_eq!(created.conversation_id, conv.id);
    assert_eq!(created.state, ApprovalState::Pending);
    let push = h.approval_push.recent();
    assert_eq!(push.len(), 1);
    assert_eq!(push[0].title, "Orbit wants to restart service");
    assert_eq!(push[0].url, format!("orbit://approvals/{ap_id}"));

    let pending: Vec<Approval> = serde_json::from_value(
        h.rpc("approvals.list", json!({"state": "pending"}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].input, json!({"service": "paperless"}));

    // Approve → the pending step executes exactly once, the model finishes.
    h.inv
        .llm_json(json!({"action": "final", "answer": "Paperless was restarted."}));
    let decided: Approval = serde_json::from_value(
        h.rpc(
            "approvals.decide",
            json!({"id": ap_id, "approve": true, "remember": false}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(decided.state, ApprovalState::Approved);
    let conv = h.wait_status(&conv.id, &["done", "error"]).await;
    assert_eq!(conv.status, "done");
    assert!(conv.pending_approvals.is_empty());
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    assert_eq!(
        conv.messages.last().unwrap().text,
        "Paperless was restarted."
    );
    assert_eq!(conv.messages.last().unwrap().tier, Some(Tier::Work));
    let feedback = h
        .inv
        .llm_requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .messages
        .last()
        .unwrap()
        .content
        .clone();
    assert!(feedback.contains("The user approved"), "{feedback}");
    assert!(
        h.cfg.snapshot().grants.is_empty(),
        "no grant without remember"
    );

    // Reusing the approval is rejected.
    let ctx = IntentCtx {
        caller: Caller::Assistant {
            device: user(),
            conversation_id: conv.id.clone(),
        },
        approval_id: Some(ap_id.clone()),
    };
    let e = h
        .inv
        .invoke(
            ctx,
            "orbit.service.restart",
            json!({"service": "paperless"}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert!(e.message.contains("already used"));
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    // Deciding twice is a conflict.
    let e = h
        .rpc("approvals.decide", json!({"id": ap_id, "approve": true}))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);

    // Audit: pending_approval → ok (with approval id) → denied (reuse).
    let audit = h.audit().await;
    let rows: Vec<(&str, &str, &str)> = audit
        .iter()
        .map(|a| {
            (
                a.intent.as_str(),
                a.outcome.as_str(),
                a.approval_id.as_str(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("orbit.service.restart", "pending_approval", ap_id.as_str()),
            ("orbit.service.restart", "ok", ap_id.as_str()),
            ("orbit.service.restart", "denied", ap_id.as_str()),
        ]
    );
    assert!(audit
        .iter()
        .all(|a| a.caller == format!("assistant:{}", conv.id)
            && a.node == "vps"
            && a.permission == Permission::Write));
    // Paging with before_id.
    let older: Vec<AuditEntry> = serde_json::from_value(
        h.rpc("audit.list", json!({"limit": 10, "before_id": audit[1].id}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(older.len(), 1);
    assert_eq!(older[0].id, audit[0].id);
}

#[tokio::test]
async fn denied_write_is_reported_to_the_model() {
    let h = harness();
    let restarts = counter(&h, "orbit.service.restart");
    h.inv
        .llm_json(route("one_off", &["orbit.service.restart"], &[], 1, true));
    h.inv.llm_json(json!({"action": "call", "intent": "orbit.service.restart", "input": {"service": "paperless"}, "why": "Restart"}));
    let conv =
        h.rt.assistant()
            .ask(&user(), "Restart paperless", None, None)
            .await
            .unwrap();
    let conv = h.wait_status(&conv.id, &["waiting_approval"]).await;
    h.inv
        .llm_json(json!({"action": "final", "answer": "Okay, I did not restart it."}));
    h.rt.approvals()
        .decide(&conv.pending_approvals[0], false, false)
        .await
        .unwrap();
    let conv = h.wait_status(&conv.id, &["done"]).await;
    assert_eq!(restarts.load(Ordering::SeqCst), 0);
    assert!(conv
        .messages
        .iter()
        .any(|m| m.role == "step" && m.text.starts_with("You denied")));
    let feedback = h
        .inv
        .llm_requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .messages
        .last()
        .unwrap()
        .content
        .clone();
    assert!(feedback.contains("DENIED"));
}

#[tokio::test]
async fn remember_adds_task_scoped_grant() {
    let h = harness();
    let tags = counter(&h, "paperless.tag_document");
    let e = h
        .inv
        .invoke(
            task_ctx("t1"),
            "paperless.tag_document",
            json!({"id": 1, "tags": ["tax"]}),
        )
        .await
        .unwrap_err();
    let id = approval_id(&e);
    h.put_task(json!({"id": "t1", "title": "Tagger", "request": "", "explanation": "",
        "trigger": {"type": "event", "name": "paperless.document_added"}, "check": {},
        "action": {"type": "intent", "intent": "paperless.tag_document", "input": {"id": "{{event.payload.id}}", "tags": ["tax"]}},
        "end": {"type": "never"}, "state": "armed"}));
    // Approve + remember: grant written, task action resumes once.
    h.rt.approvals().decide(&id, true, true).await.unwrap();
    assert_eq!(tags.load(Ordering::SeqCst), 1);
    let grants: Vec<Grant> = h.cfg.snapshot().grants.values().cloned().collect();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].intent, "paperless.tag_document");
    assert_eq!(grants[0].task_id, "t1");
    assert_eq!(grants[0].permission, Permission::Write);
    let edit = h
        .cfg
        .edits
        .lock()
        .unwrap()
        .iter()
        .find(|e| e.message.starts_with("grant"))
        .cloned()
        .unwrap();
    assert!(
        matches!(&edit.ops[0], EditOp::Set { path, .. } if path[0] == "grants" && path[1] == grants[0].id)
    );
    let runs = h.runs("t1").await;
    assert_eq!(runs.last().unwrap().outcome, "matched");

    // Next time the grant covers it (different input), no approval needed.
    h.inv
        .invoke(
            task_ctx("t1"),
            "paperless.tag_document",
            json!({"id": 2, "tags": ["tax"]}),
        )
        .await
        .unwrap();
    assert_eq!(tags.load(Ordering::SeqCst), 2);
    // A Task action through the scheduler also uses it.
    let run =
        h.rt.scheduler()
            .handle_event(&Event::new(
                "paperless.document_added",
                "vps",
                json!({"id": 3}),
            ))
            .await;
    assert_eq!(run[0].outcome, "matched");
    assert_eq!(run[0].detail, "ran paperless.tag_document");
    assert_eq!(
        h.inv
            .calls_to("paperless.tag_document")
            .last()
            .unwrap()
            .input,
        json!({"id": 3, "tags": ["tax"]})
    );
    // Other tasks and the assistant are not covered by a task-scoped grant.
    let e = h
        .inv
        .invoke(
            task_ctx("t2"),
            "paperless.tag_document",
            json!({"id": 4, "tags": []}),
        )
        .await
        .unwrap_err();
    approval_id(&e);
    let actx = IntentCtx {
        caller: Caller::Assistant {
            device: user(),
            conversation_id: "c".into(),
        },
        approval_id: None,
    };
    approval_id(
        &h.inv
            .invoke(actx, "paperless.tag_document", json!({"id": 4, "tags": []}))
            .await
            .unwrap_err(),
    );
}

#[tokio::test]
async fn destructive_always_asks_even_with_grant() {
    let mut cfg = OrbitConfig::default();
    cfg.grants.insert(
        "g1".into(),
        Grant {
            id: "g1".into(),
            intent: "paperless.*".into(),
            task_id: String::new(),
            permission: Permission::Destructive,
            created_ms: 0,
            expires_ms: 0,
        },
    );
    cfg.grants.insert(
        "g2".into(),
        Grant {
            id: "g2".into(),
            intent: "orbit.service.*".into(),
            task_id: String::new(),
            permission: Permission::Write,
            created_ms: 0,
            expires_ms: T0 - 1,
        },
    );
    let h = harness_with(cfg);
    let deletes = counter(&h, "paperless.delete_document");
    let actx = || IntentCtx {
        caller: Caller::Assistant {
            device: user(),
            conversation_id: "c1".into(),
        },
        approval_id: None,
    };

    // Write covered by the glob grant.
    h.inv
        .invoke(
            actx(),
            "paperless.tag_document",
            json!({"id": 1, "tags": []}),
        )
        .await
        .unwrap();
    // Destructive: approval even though the grant says destructive.
    let id = approval_id(
        &h.inv
            .invoke(actx(), "paperless.delete_document", json!({"id": 1}))
            .await
            .unwrap_err(),
    );
    assert_eq!(deletes.load(Ordering::SeqCst), 0);
    // Pending approval id doesn't authorize yet.
    let mut c = actx();
    c.approval_id = Some(id.clone());
    assert_eq!(
        h.inv
            .invoke(c.clone(), "paperless.delete_document", json!({"id": 1}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::ApprovalRequired
    );
    // Remember does not create a grant for destructive.
    h.rt.approvals().decide(&id, true, true).await.unwrap();
    assert!(!h
        .cfg
        .snapshot()
        .grants
        .values()
        .any(|g| g.intent == "paperless.delete_document"));
    assert_eq!(h.cfg.snapshot().grants.len(), 2);
    // Approval bound to the exact input.
    assert_eq!(
        h.inv
            .invoke(c.clone(), "paperless.delete_document", json!({"id": 2}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    h.inv
        .invoke(c.clone(), "paperless.delete_document", json!({"id": 1}))
        .await
        .unwrap();
    assert_eq!(deletes.load(Ordering::SeqCst), 1);
    // Next delete asks again.
    approval_id(
        &h.inv
            .invoke(actx(), "paperless.delete_document", json!({"id": 1}))
            .await
            .unwrap_err(),
    );
    // Expired grant is ignored.
    approval_id(
        &h.inv
            .invoke(actx(), "orbit.service.restart", json!({"service": "x"}))
            .await
            .unwrap_err(),
    );
    // Users and system are always allowed; reads are free for automated callers.
    h.inv
        .invoke(
            IntentCtx::user(user()),
            "paperless.delete_document",
            json!({"id": 5}),
        )
        .await
        .unwrap();
    h.inv
        .invoke(
            IntentCtx::system(),
            "paperless.delete_document",
            json!({"id": 6}),
        )
        .await
        .unwrap();
    h.inv
        .invoke(actx(), "paperless.search", json!({"query": "x"}))
        .await
        .unwrap();
    h.inv
        .invoke(
            IntentCtx::user(user()),
            "paperless.search",
            json!({"query": "x"}),
        )
        .await
        .unwrap();

    // Audit: automated calls always; user calls only for write/destructive; system destructive too.
    let audit = h.audit().await;
    let user_rows: Vec<&AuditEntry> = audit
        .iter()
        .filter(|a| a.caller.starts_with("user:"))
        .collect();
    assert_eq!(user_rows.len(), 1);
    assert_eq!(user_rows[0].intent, "paperless.delete_document");
    assert!(audit.iter().any(|a| a.caller.starts_with("assistant:")
        && a.intent == "paperless.search"
        && a.outcome == "ok"));
    assert!(audit
        .iter()
        .any(|a| a.caller == "system" && a.intent == "paperless.delete_document"));
}

#[tokio::test]
async fn approval_is_bound_to_its_caller() {
    let h = harness();
    counter(&h, "orbit.service.restart");
    let id = approval_id(
        &h.inv
            .invoke(
                task_ctx("t1"),
                "orbit.service.restart",
                json!({"service": "a"}),
            )
            .await
            .unwrap_err(),
    );
    h.rt.approvals().decide(&id, true, false).await.unwrap(); // task t1 not in config → resume still runs once
    let other = IntentCtx {
        caller: Caller::Task {
            task_id: "t2".into(),
        },
        approval_id: Some(id),
    };
    let e = h
        .inv
        .invoke(other, "orbit.service.restart", json!({"service": "a"}))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
}

#[tokio::test]
async fn ask_first_action_runs_after_approval() {
    let h = harness();
    let restarts = counter(&h, "orbit.service.restart");
    h.inv
        .handle("orbit.services.list", |_| Ok(json!({"failed": 1})));
    let task = h.put_task(json!({"id": "t_heal", "title": "Self-heal", "request": "", "explanation": "",
        "trigger": {"type": "interval", "every_secs": 300},
        "check": {"intent": "web.fetch", "input": {"url": "http://health"}, "condition": {"op": "compare", "path": "result.status", "cmp": "gte", "value": 500}},
        "action": {"type": "ask_first", "intent": "orbit.service.restart", "input": {"service": "paperless"}, "prompt": "Paperless is failing (HTTP {{result.status}}). Restart it?"},
        "end": {"type": "never"}, "state": "armed"}));
    h.inv.handle("web.fetch", |_| {
        Ok(json!({"status": 503, "hash": "x", "text": "down"}))
    });
    let r = h.rt.scheduler().tick().await;
    assert_eq!(r[0].outcome, "matched");
    assert!(r[0].detail.starts_with("asked for approval"));
    let pending: Vec<Approval> = serde_json::from_value(
        h.rpc("approvals.list", json!({"state": "pending"}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].summary,
        "Paperless is failing (HTTP 503). Restart it?"
    );
    assert_eq!(pending[0].task_id, task.id);
    assert_eq!(pending[0].caller, "task:t_heal");
    assert_eq!(restarts.load(Ordering::SeqCst), 0);
    h.rt.approvals()
        .decide(&pending[0].id, true, false)
        .await
        .unwrap();
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    let call = h.inv.calls_to("orbit.service.restart").pop().unwrap();
    assert_eq!(
        call.caller,
        Caller::Task {
            task_id: task.id.clone()
        }
    );
    assert_eq!(call.approval_id.as_deref(), Some(pending[0].id.as_str()));
    let runs = h.runs(&task.id).await;
    assert_eq!(
        runs.last().unwrap().detail,
        "approved action ran: orbit.service.restart"
    );
}

#[tokio::test]
async fn old_pending_approvals_expire() {
    let h = harness();
    let id = approval_id(
        &h.inv
            .invoke(
                task_ctx("t"),
                "orbit.service.restart",
                json!({"service": "a"}),
            )
            .await
            .unwrap_err(),
    );
    h.clock.advance_secs(8 * 24 * 3600);
    let all = h.rt.approvals().list(None, 10).await.unwrap();
    assert_eq!(all[0].state, ApprovalState::Expired);
    assert_eq!(
        h.rt.approvals()
            .decide(&id, true, false)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
}
