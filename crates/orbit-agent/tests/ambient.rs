//! Ambient mode on a single anchor (`Agent::standard`): notification history,
//! `ambient.feed` with a pending approval, an armed cron task and a notification, and
//! the feed without the nasa adapter.

use chrono::TimeZone;
use orbit_agent::setup::{self, NodeOptions};
use orbit_agent::{Agent, AmbientFeed};
use orbit_core::paths::{AgentSettings, Paths};
use orbit_core::*;
use orbit_net::{NodeConn, OrbitClient};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn edit(c: &NodeConn, path: &[&str], value: Option<Value>) {
    let path: Vec<String> = path.iter().map(|s| s.to_string()).collect();
    let op = match value {
        Some(value) => EditOp::Set { path, value },
        None => EditOp::Delete { path },
    };
    let e = ConfigEdit {
        ops: vec![op],
        message: "test".into(),
    };
    c.rpc("config.edit", serde_json::to_value(&e).unwrap())
        .await
        .unwrap();
}

async fn intent_names(c: &NodeConn) -> Vec<String> {
    let v = c.rpc("intents.list", json!({})).await.unwrap();
    v["intents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap().to_string())
        .collect()
}

async fn wait_for<F, Fut>(what: &str, secs: u64, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while !f().await {
        if tokio::time::Instant::now() > deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn feed(c: &NodeConn) -> (AmbientFeed, Value, Duration) {
    let t = Instant::now();
    let v = c.rpc("ambient.feed", json!({})).await.unwrap();
    let took = t.elapsed();
    (serde_json::from_value(v.clone()).unwrap(), v, took)
}

fn hhmm(ms: i64) -> String {
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .unwrap()
        .format("%H:%M")
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ambient_feed_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("a"));
    let port = free_port();
    let opts = NodeOptions {
        name: "alpha".into(),
        listen: format!("127.0.0.1:{port}"),
        advertise: vec![],
        transport: "static".into(),
        anchor: true,
    };
    setup::init(&paths, &opts).unwrap();
    // The anchor gets the nasa adapter next to web.
    let cfg = orbit_agent::ConfigLog::open(
        &paths.config_dir(),
        DeviceKey::load_or_create(&paths.device_key()).unwrap(),
    )
    .unwrap()
    .snapshot();
    assert_eq!(cfg.adapters["nasa"].kind, "nasa");
    assert_eq!(cfg.adapters["nasa"].node, "alpha");
    assert!(cfg.adapters["nasa"].service.is_empty());

    let mut s = AgentSettings::load(&paths.agent_toml()).unwrap();
    s.metrics_interval_secs = 1;
    let agent = Agent::standard(paths.clone())
        .settings(s)
        .start()
        .await
        .unwrap();
    let key = DeviceKey::load_or_create(&paths.device_key()).unwrap();
    let c = OrbitClient::new(&key)
        .unwrap()
        .connect(&format!("127.0.0.1:{port}"), Some(&key.id()))
        .await
        .unwrap();
    // Keep the adapter from going online during the test.
    edit(
        &c,
        &["adapters", "nasa", "settings"],
        Some(json!({"startup_delay_secs": 86400})),
    )
    .await;
    wait_for("nasa intents", 10, || async {
        intent_names(&c).await.contains(&"nasa.today".to_string())
    })
    .await;

    // Empty feed: works, nasa cache is empty → image null.
    let (f, raw, _) = feed(&c).await;
    assert!(raw["image"].is_null());
    assert!(f.items.is_empty(), "{:?}", f.items);
    assert_eq!(f.status.nodes_total, 1);
    assert_eq!(f.status.nodes_online, 1);
    assert_eq!(f.status.nodes[0].name, "alpha");
    assert!(f.status.nodes[0].online);
    assert_eq!(f.status.approvals_pending, 0);
    assert!(!f.status.quick_model_available);

    // ---- a notification through orbit.notify lands in the history and the feed.
    let n = json!({"title": "Paperless", "body": "A new letter from your landlord arrived.",
                   "url": "https://paperless.example/documents/12"});
    c.invoke_intent("orbit.notify", &n, &Caller::User { device: key.id() }, None)
        .await
        .unwrap();
    let list = c
        .rpc("notifications.list", json!({"limit": 10}))
        .await
        .unwrap();
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
    let rec = &list[0];
    assert_eq!(rec["title"], "Paperless");
    assert_eq!(rec["body"], "A new letter from your landlord arrived.");
    assert_eq!(rec["url"], "https://paperless.example/documents/12");
    assert_eq!(rec["task_id"], "");
    assert!(rec["id"].as_str().unwrap().starts_with("n_"));
    let ts = rec["ts_ms"].as_i64().unwrap();
    assert!((now_ms() - ts).abs() < 60_000);
    let later = c
        .rpc(
            "notifications.list",
            json!({"limit": 10, "since_ms": ts + 1}),
        )
        .await
        .unwrap();
    assert_eq!(later.as_array().unwrap().len(), 0);
    // The in-memory log still sees it too (the history wraps the default notifier).
    assert_eq!(agent.notification_log().unwrap().recent().len(), 1);

    // ---- a pending approval (from a task) and an armed cron task.
    edit(
        &c,
        &["tasks", "t_landlord"],
        Some(json!({
            "id": "t_landlord", "title": "Landlord letters", "request": "tell me when my landlord writes",
            "explanation": "Every morning at 08:00 Orbit checks paperless for anything new from your landlord. You get a notification when there is.",
            "trigger": {"type": "cron", "expr": "0 8 * * *", "tz": ""},
            "check": {"intent": "orbit.services.list", "input": {}, "condition": null},
            "action": {"type": "notify", "title": "Landlord", "body": "New letter"},
            "end": {"type": "never"}, "state": "armed", "created_ms": now_ms()
        })),
    )
    .await;
    edit(
        &c,
        &["tasks", "t_draft"],
        Some(json!({
            "id": "t_draft", "title": "Draft", "request": "", "explanation": "Every minute Orbit checks.",
            "trigger": {"type": "interval", "every_secs": 60},
            "check": {"intent": "orbit.services.list", "input": {}, "condition": null},
            "action": {"type": "notify", "title": "x", "body": "y"},
            "end": {"type": "never"}, "state": "draft"
        })),
    )
    .await;
    edit(
        &c,
        &["tasks", "t_event"],
        Some(json!({
            "id": "t_event", "title": "On upload", "request": "", "explanation": "Whenever a document is added Orbit tags it.",
            "trigger": {"type": "event", "name": "paperless.document_added", "filter": null},
            "check": {"intent": "", "input": {}, "condition": null},
            "action": {"type": "notify", "title": "x", "body": "y"},
            "end": {"type": "never"}, "state": "armed"
        })),
    )
    .await;
    let rt = agent.assistant().unwrap();
    let ap = rt
        .assistant_gate()
        .create_approval(
            &Caller::Task {
                task_id: "t_landlord".into(),
            },
            "orbit.service.restart",
            "Restart service",
            Permission::Write,
            &json!({"service": "paperless"}),
            Some("Restart paperless".into()),
        )
        .await
        .unwrap();

    let (f, raw, took) = feed(&c).await;
    println!(
        "ambient.feed took {took:?}:\n{}",
        serde_json::to_string_pretty(&raw).unwrap()
    );
    assert!(took < Duration::from_secs(2), "feed took {took:?}");
    let kinds: Vec<&str> = f.items.iter().map(|i| i.kind.as_str()).collect();
    assert_eq!(kinds[0], "approval", "{kinds:?}");
    assert!(
        kinds.contains(&"notification") && kinds.contains(&"upcoming"),
        "{kinds:?}"
    );
    assert!(!kinds.contains(&"status"), "nothing is wrong: {kinds:?}");
    assert!(!kinds.contains(&"fact"));

    let a = &f.items[0];
    assert_eq!(a.id, format!("approval:{}", ap.id));
    assert_eq!(a.kicker, "Waiting for you");
    assert_eq!(a.text, "Okay to restart paperless?");
    assert_eq!(a.ts_ms, ap.created_ms);
    assert_eq!(a.source.approval_id.as_deref(), Some(ap.id.as_str()));
    assert_eq!(a.source.task_id.as_deref(), Some("t_landlord"));
    let acts: Vec<(&str, Option<&str>)> = a
        .actions
        .iter()
        .map(|x| (x.kind.as_str(), x.approval_id.as_deref()))
        .collect();
    assert_eq!(
        acts,
        vec![
            ("approve", Some(ap.id.as_str())),
            ("deny", Some(ap.id.as_str()))
        ]
    );
    assert_eq!(
        raw["items"][0]["actions"][0],
        json!({"label": "Approve", "kind": "approve", "approval_id": ap.id})
    );
    assert_eq!(f.status.approvals_pending, 1);

    // The approval push is in the history but not in the feed (the approval item covers it).
    let notes: Vec<_> = f
        .items
        .iter()
        .filter(|i| i.kind == "notification")
        .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    let history = c.rpc("notifications.list", json!({})).await.unwrap();
    assert_eq!(history.as_array().unwrap().len(), 2);
    assert_eq!(history[0]["url"], format!("orbit://approvals/{}", ap.id));
    assert_eq!(history[0]["task_id"], "t_landlord");
    let mine = notes[0];
    assert_eq!(mine.text, "A new letter from your landlord arrived.");
    assert_eq!(mine.kicker, format!("Paperless · {}", hhmm(ts)));
    assert_eq!(mine.ts_ms, ts);
    assert_eq!(mine.actions.len(), 1);
    assert_eq!(mine.actions[0].kind, "open_url");
    assert_eq!(
        mine.actions[0].url.as_deref(),
        Some("https://paperless.example/documents/12")
    );

    let ups: Vec<_> = f.items.iter().filter(|i| i.kind == "upcoming").collect();
    assert_eq!(
        ups.len(),
        1,
        "draft and event-triggered tasks are skipped: {ups:?}"
    );
    let up = ups[0];
    assert_eq!(up.id, "upcoming:t_landlord");
    assert_eq!(
        up.text,
        "I'll check paperless for anything new from your landlord."
    );
    assert!(up.ts_ms > now_ms() && up.ts_ms - now_ms() <= 24 * 3600 * 1000);
    let day = if chrono::Local
        .timestamp_millis_opt(up.ts_ms)
        .single()
        .unwrap()
        .date_naive()
        == chrono::Local::now().date_naive()
    {
        "Today"
    } else {
        "Tomorrow"
    };
    assert_eq!(up.kicker, format!("{day} · 08:00"));
    assert_eq!(hhmm(up.ts_ms), "08:00");
    assert_eq!(up.source.task_id.as_deref(), Some("t_landlord"));
    assert_eq!(up.actions[0].kind, "open_task");
    assert_eq!(up.actions[0].task_id.as_deref(), Some("t_landlord"));

    // ---- approvals.decide removes it from the feed.
    c.rpc(
        "approvals.decide",
        json!({"id": ap.id, "approve": false, "remember": false}),
    )
    .await
    .unwrap();
    let (f, _, _) = feed(&c).await;
    assert!(f.items.iter().all(|i| i.kind != "approval"));
    assert_eq!(f.status.approvals_pending, 0);

    // ---- without the nasa adapter the feed still works.
    edit(&c, &["adapters", "nasa"], None).await;
    wait_for("nasa intents gone", 10, || async {
        !intent_names(&c).await.contains(&"nasa.today".to_string())
    })
    .await;
    let (f, raw, took) = feed(&c).await;
    assert!(raw["image"].is_null());
    assert!(raw.get("image").is_some(), "image key present (null)");
    assert!(f.items.iter().any(|i| i.kind == "upcoming"));
    assert!(took < Duration::from_secs(2), "feed took {took:?}");

    agent.shutdown().await;
}
