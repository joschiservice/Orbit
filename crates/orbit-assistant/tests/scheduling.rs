//! Time triggers with an injected clock, task lifecycle RPCs, rate limits.

mod common;

use chrono::TimeZone;
use common::*;
use orbit_core::*;
use serde_json::json;

fn utc(y: i32, m: u32, d: u32, h: u32, mi: u32) -> i64 {
    chrono::Utc
        .with_ymd_and_hms(y, m, d, h, mi, 0)
        .unwrap()
        .timestamp_millis()
}

fn count_task(id: &str, trigger: serde_json::Value, end: serde_json::Value) -> serde_json::Value {
    json!({"id": id, "title": "Inbox count", "request": "", "explanation": "",
        "trigger": trigger,
        "check": {"intent": "paperless.search", "input": {"query": "tag:inbox", "limit": 1}},
        "action": {"type": "notify", "title": "Inbox", "body": "{{result.count}} documents"},
        "end": end, "state": "armed"})
}

#[tokio::test]
async fn cron_trigger_with_injected_time() {
    let h = harness();
    h.inv.handle("paperless.search", |_| {
        Ok(json!({"count": 4, "documents": []}))
    });
    h.clock.set(utc(2026, 10, 29, 7, 59));
    h.put_task(count_task(
        "t_cron",
        json!({"type": "cron", "expr": "0 8 * * *", "tz": "UTC"}),
        json!({"type": "never"}),
    ));
    let s = h.rt.scheduler();
    assert!(s.tick().await.is_empty(), "07:59 not due");
    h.clock.set(utc(2026, 10, 29, 8, 0));
    let r = s.tick().await;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].outcome, "matched");
    assert_eq!(h.inv.notifier.recent()[0].body, "4 documents");
    assert!(s.tick().await.is_empty(), "same minute: no double run");
    h.clock.set(utc(2026, 10, 29, 9, 0));
    assert!(s.tick().await.is_empty());
    h.clock.set(utc(2026, 10, 30, 8, 0) + 1500);
    assert_eq!(s.tick().await.len(), 1);
    // Missed runs collapse into one.
    h.clock.set(utc(2026, 11, 3, 12, 0));
    assert_eq!(s.tick().await.len(), 1);
    assert!(s.tick().await.is_empty());
    assert_eq!(h.inv.notifier.recent().len(), 3);
}

#[tokio::test]
async fn cron_weekday_timezone() {
    let h = harness();
    h.inv
        .handle("paperless.search", |_| Ok(json!({"count": 1})));
    // Friday 2026-10-30 08:00 Berlin = 07:00 UTC (CET).
    h.clock.set(utc(2026, 10, 30, 6, 30));
    h.put_task(count_task(
        "t",
        json!({"type": "cron", "expr": "0 8 * * 1-5", "tz": "Europe/Berlin"}),
        json!({"type": "never"}),
    ));
    let s = h.rt.scheduler();
    s.tick().await;
    h.clock.set(utc(2026, 10, 30, 7, 0));
    assert_eq!(s.tick().await.len(), 1);
    // Saturday and Sunday: nothing.
    h.clock.set(utc(2026, 10, 31, 7, 0));
    assert!(s.tick().await.is_empty());
    h.clock.set(utc(2026, 11, 1, 7, 0));
    assert!(s.tick().await.is_empty());
    h.clock.set(utc(2026, 11, 2, 7, 0));
    assert_eq!(s.tick().await.len(), 1);
}

#[tokio::test]
async fn interval_trigger_and_on_date_end() {
    let h = harness();
    h.inv
        .handle("paperless.search", |_| Ok(json!({"count": 0})));
    h.put_task(count_task(
        "t_int",
        json!({"type": "interval", "every_secs": 600}),
        json!({"type": "on_date", "at_ms": T0 + 1_500_000}),
    ));
    let s = h.rt.scheduler();
    assert_eq!(s.tick().await.len(), 1, "runs immediately when armed");
    h.clock.advance_secs(599);
    assert!(s.tick().await.is_empty());
    h.clock.advance_secs(1);
    assert_eq!(s.tick().await.len(), 1);
    h.clock.advance_secs(600);
    assert_eq!(s.tick().await.len(), 1);
    // Past the end date → Done, no run.
    h.clock.advance_secs(600);
    assert!(s.tick().await.is_empty());
    assert_eq!(h.task("t_int").state, TaskState::Done);
    assert_eq!(h.runs("t_int").await.len(), 3);
}

#[tokio::test]
async fn condition_and_templates_on_check_result() {
    let h = harness();
    let counts = std::sync::Arc::new(std::sync::Mutex::new(vec![0, 2, 2, 5]));
    let c2 = counts.clone();
    h.inv.handle("paperless.search", move |_| {
        Ok(json!({"count": c2.lock().unwrap().remove(0), "documents": [{"title": "Newest"}]}))
    });
    h.put_task(json!({"id": "t", "title": "Inbox", "request": "", "explanation": "",
        "trigger": {"type": "interval", "every_secs": 60},
        "check": {"intent": "paperless.search", "input": {"query": "inbox"},
                  "condition": {"op": "and", "all": [{"op": "compare", "path": "result.count", "cmp": "gt", "value": 0}, {"op": "changed", "path": "result.count"}]}},
        "action": {"type": "notify", "title": "{{result.count}} in inbox", "body": "Latest: {{result.documents.0.title}} (was {{last.count}})"},
        "end": {"type": "never"}, "state": "armed"}));
    let s = h.rt.scheduler();
    let mut outcomes = vec![];
    for _ in 0..4 {
        outcomes.push(s.tick().await[0].outcome.clone());
        h.clock.advance_secs(60);
    }
    assert_eq!(outcomes, vec!["no_match", "matched", "no_match", "matched"]);
    let n = h.inv.notifier.recent();
    assert_eq!(n[0].title, "2 in inbox");
    assert_eq!(n[0].body, "Latest: Newest (was 0)");
    assert_eq!(n[1].title, "5 in inbox");
}

#[tokio::test]
async fn rate_limited_and_errors_do_not_fail_the_task() {
    let h = harness();
    h.inv.handle("web.fetch", |_| {
        Err(OrbitError::rate_limited(600, "one fetch per 15 minutes"))
    });
    h.put_task(json!({"id": "t", "title": "Watch", "request": "", "explanation": "",
        "trigger": {"type": "interval", "every_secs": 300},
        "check": {"intent": "web.fetch", "input": {"url": "http://x"}, "condition": {"op": "changed", "path": "result.hash"}},
        "action": {"type": "notify", "title": "changed", "body": ""}, "end": {"type": "after_first_match"}, "state": "armed"}));
    let s = h.rt.scheduler();
    let r = s.tick().await;
    assert_eq!(r[0].outcome, "rate_limited");
    assert_eq!(h.task("t").state, TaskState::Armed);
    h.inv.handle("web.fetch", |_| {
        Err(OrbitError::unavailable("node offline"))
    });
    h.clock.advance_secs(300);
    let r = s.tick().await;
    assert_eq!(r[0].outcome, "error");
    assert!(r[0].detail.contains("unavailable"));
    assert_eq!(h.task("t").state, TaskState::Armed);
    assert!(h.inv.notifier.recent().is_empty());
}

#[tokio::test]
async fn paused_draft_done_tasks_do_not_run_and_rpc_lifecycle() {
    let h = harness();
    h.inv
        .handle("paperless.search", |_| Ok(json!({"count": 1})));
    let mut t = count_task(
        "t",
        json!({"type": "interval", "every_secs": 60}),
        json!({"type": "never"}),
    );
    t["state"] = json!("draft");
    h.put_task(t);
    let s = h.rt.scheduler();
    assert!(s.tick().await.is_empty(), "draft");
    let armed: TaskSpec =
        serde_json::from_value(h.rpc("tasks.arm", json!({"id": "t"})).await.unwrap()).unwrap();
    assert_eq!(armed.state, TaskState::Armed);
    assert_eq!(s.tick().await.len(), 1);
    h.rpc("tasks.pause", json!({"id": "t"})).await.unwrap();
    h.clock.advance_secs(120);
    assert!(s.tick().await.is_empty(), "paused");
    h.rpc("tasks.resume", json!({"id": "t"})).await.unwrap();
    assert_eq!(s.tick().await.len(), 1);

    // update: validation + write
    let mut spec = h.task("t");
    spec.trigger = Trigger::Interval { every_secs: 5 };
    assert_eq!(
        h.rpc("tasks.update", serde_json::to_value(&spec).unwrap())
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
    spec.trigger = Trigger::Cron {
        expr: "nonsense".into(),
        tz: String::new(),
    };
    assert_eq!(
        h.rpc("tasks.update", serde_json::to_value(&spec).unwrap())
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
    spec.trigger = Trigger::Interval { every_secs: 7200 };
    spec.title = "Renamed".into();
    h.rpc("tasks.update", serde_json::to_value(&spec).unwrap())
        .await
        .unwrap();
    assert_eq!(h.task("t").title, "Renamed");

    // Done tasks don't run.
    h.rpc(
        "tasks.update",
        serde_json::to_value(TaskSpec {
            state: TaskState::Done,
            ..spec.clone()
        })
        .unwrap(),
    )
    .await
    .unwrap();
    h.clock.advance_secs(10_000);
    assert!(s.tick().await.is_empty(), "done");

    h.rpc("tasks.delete", json!({"id": "t"})).await.unwrap();
    assert!(h.cfg.snapshot().tasks.is_empty());
    assert_eq!(
        h.rpc("tasks.arm", json!({"id": "t"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        h.rpc("tasks.pause", json!({"id": "nope"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        h.rpc("nope.x", json!({})).await.unwrap_err().code,
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn event_filter_and_own_events_ignored() {
    let h = harness();
    h.put_task(json!({"id": "t", "title": "Finanzamt docs", "request": "", "explanation": "",
        "trigger": {"type": "event", "name": "*", "filter": {"op": "contains", "path": "event.payload.correspondent", "needle": "finanzamt"}},
        "check": {}, "action": {"type": "notify", "title": "{{event.payload.title}}", "body": "", "url": "{{event.payload.url}}"},
        "end": {"type": "never"}, "state": "armed"}));
    let s = h.rt.scheduler();
    assert!(s
        .handle_event(&Event::new(
            "paperless.document_added",
            "vps",
            json!({"correspondent": "Stadtwerke"})
        ))
        .await
        .is_empty());
    assert!(
        s.handle_event(&Event::new(
            "tasks.run",
            "vps",
            json!({"correspondent": "Finanzamt"})
        ))
        .await
        .is_empty(),
        "own events don't trigger globs"
    );
    let r = s
        .handle_event(&Event::new(
            "paperless.document_added",
            "vps",
            json!({"correspondent": "Finanzamt Mitte", "title": "Bescheid", "url": "u"}),
        ))
        .await;
    assert_eq!(r[0].outcome, "matched");
    assert_eq!(h.inv.notifier.recent()[0].title, "Bescheid");
}
