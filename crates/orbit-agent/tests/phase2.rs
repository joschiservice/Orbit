//! Full composition (`Agent::standard`): signed config (join, revoke, offline
//! conflict + resolve), the assistant with a scripted `llm.chat` provider on another
//! node and approvals from a client on that node, and an event-triggered standing task
//! whose event comes from node B and whose notification lands on anchor A.

use async_trait::async_trait;
use orbit_agent::setup::{self, NodeOptions};
use orbit_agent::{Agent, ConfigLog, RunningAgent};
use orbit_core::paths::{AgentSettings, Paths};
use orbit_core::*;
use orbit_net::{NodeConn, OrbitClient};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---------------------------------------------------------------- fake LLM adapter

#[derive(Default)]
struct FakeState {
    replies: Mutex<VecDeque<String>>,
    writes: Mutex<Vec<Value>>,
    chats: Mutex<u32>,
}

struct FakeFactory(Arc<FakeState>);

impl AdapterFactory for FakeFactory {
    fn kind(&self) -> &str {
        "fakellm"
    }
    fn build(&self, ctx: AdapterContext) -> anyhow::Result<Arc<dyn Adapter>> {
        Ok(Arc::new(FakeAdapter {
            id: ctx.id,
            st: self.0.clone(),
        }))
    }
}

struct FakeAdapter {
    id: String,
    st: Arc<FakeState>,
}

fn def(name: &str, permission: Permission, internal: bool) -> IntentDef {
    IntentDef {
        name: name.into(),
        title: name.into(),
        description: format!("test intent {name}"),
        permission,
        input_schema: json!({"type": "object", "properties": {"value": {"type": "string"}}}),
        output_schema: json!({"type": "object"}),
        node: String::new(),
        adapter: String::new(),
        internal,
    }
}

#[async_trait]
impl Adapter for FakeAdapter {
    fn id(&self) -> &str {
        &self.id
    }
    fn kind(&self) -> &str {
        "fakellm"
    }
    fn intents(&self) -> Vec<IntentDef> {
        vec![
            def("llm.chat", Permission::Read, true),
            def("llm.status", Permission::Read, true),
            def("test.write", Permission::Write, false),
        ]
    }
    async fn invoke(&self, _ctx: &IntentCtx, intent: &str, input: Value) -> Result<Value> {
        match intent {
            "llm.chat" => {
                let req: ChatRequest = serde_json::from_value(input)?;
                *self.st.chats.lock().unwrap() += 1;
                let content = self
                    .st
                    .replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .ok_or_else(|| OrbitError::unavailable("no scripted reply"))?;
                Ok(serde_json::to_value(ChatResponse {
                    content,
                    model: "fake".into(),
                    tier: req.tier,
                    ..Default::default()
                })?)
            }
            "llm.status" => Ok(json!({
                "quick": {"available": true, "model": "fake-quick", "loaded": true},
                "work": {"available": true, "model": "fake-work", "loaded": false}
            })),
            "test.write" => {
                self.st.writes.lock().unwrap().push(input.clone());
                Ok(json!({"ok": true}))
            }
            _ => Err(OrbitError::not_found(intent.to_string())),
        }
    }
}

// ---------------------------------------------------------------- helpers

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn opts(name: &str, port: u16, anchor: bool) -> NodeOptions {
    NodeOptions {
        name: name.into(),
        listen: format!("127.0.0.1:{port}"),
        advertise: vec![],
        transport: "static".into(),
        anchor,
    }
}

async fn start(paths: &Paths, fake: &Arc<FakeState>) -> RunningAgent {
    let mut s = AgentSettings::load(&paths.agent_toml()).unwrap();
    s.reconcile_interval_secs = 1;
    s.metrics_interval_secs = 1;
    Agent::standard(paths.clone())
        .settings(s)
        .adapter_factory(Arc::new(FakeFactory(fake.clone())))
        .start()
        .await
        .unwrap()
}

async fn client(paths: &Paths, port: u16, server: &Paths) -> NodeConn {
    let key = DeviceKey::load_or_create(&paths.device_key()).unwrap();
    let id = DeviceKey::load_or_create(&server.device_key())
        .unwrap()
        .id();
    OrbitClient::new(&key)
        .unwrap()
        .connect(&format!("127.0.0.1:{port}"), Some(&id))
        .await
        .unwrap()
}

async fn wait_for<F, Fut>(what: &str, secs: u64, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        if f().await {
            return;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn online(c: &NodeConn, node: &str) -> bool {
    match c.rpc("mesh.status", json!({})).await {
        Ok(v) => v
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["name"] == node && n["online"] == true),
        Err(_) => false,
    }
}

async fn config_of(c: &NodeConn) -> OrbitConfig {
    serde_json::from_value(c.rpc("config.get", json!({})).await.unwrap()).unwrap()
}

async fn edit(c: &NodeConn, path: &[&str], value: Value) {
    let e = ConfigEdit {
        ops: vec![EditOp::Set {
            path: path.iter().map(|s| s.to_string()).collect(),
            value,
        }],
        message: "test".into(),
    };
    c.rpc("config.edit", serde_json::to_value(&e).unwrap())
        .await
        .unwrap();
}

async fn conflicts(c: &NodeConn) -> Vec<Conflict> {
    serde_json::from_value(c.rpc("config.conflicts", json!({})).await.unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phase2_full_stack() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("orbit_agent=debug,orbit_assistant=debug")
        .with_test_writer()
        .try_init();
    let (dir_a, dir_b, dir_c) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (pa, pb) = (free_port(), free_port());
    let (paths_a, paths_b, paths_c) = (
        Paths::new(dir_a.path()),
        Paths::new(dir_b.path()),
        Paths::new(dir_c.path()),
    );
    let fake = Arc::new(FakeState::default());

    // ---- signed config: init (anchor gets the web adapter), join.
    setup::init(&paths_a, &opts("alpha", pa, true)).unwrap();
    let agent_a = start(&paths_a, &fake).await;
    let a = client(&paths_a, pa, &paths_a).await;
    let cfg = config_of(&a).await;
    assert_eq!(cfg.adapters["web"].kind, "web");
    assert_eq!(cfg.adapters["web"].node, "alpha");
    assert!(cfg.adapters["web"].service.is_empty());

    let tok = a
        .rpc(
            "enroll.create_token",
            json!({"name": "beta", "kind": "node"}),
        )
        .await
        .unwrap();
    setup::join(
        &paths_b,
        tok["token"].as_str().unwrap(),
        &opts("beta", pb, false),
    )
    .await
    .unwrap();
    let mut agent_b = start(&paths_b, &fake).await;
    let mut b = client(&paths_b, pb, &paths_b).await;
    wait_for("mesh", 20, || async {
        online(&a, "beta").await && online(&b, "alpha").await
    })
    .await;
    // B's own leaf edits (addrs/os) were accepted on A and B stays validly enrolled.
    wait_for("beta record on A", 20, || async {
        let c = config_of(&a).await;
        c.node_by_name("beta")
            .map(|(_, d)| d.os == std::env::consts::OS && !d.addrs.is_empty())
            .unwrap_or(false)
    })
    .await;
    // The web adapter (no service) serves web.fetch on the anchor.
    let intents = a.rpc("intents.list", json!({})).await.unwrap();
    assert!(
        intents["intents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["name"] == "web.fetch" && d["node"] == "alpha"),
        "{intents}"
    );

    // ---- revoked device is rejected.
    let tok = a
        .rpc(
            "enroll.create_token",
            json!({"name": "gamma", "kind": "client"}),
        )
        .await
        .unwrap();
    setup::join(
        &paths_c,
        tok["token"].as_str().unwrap(),
        &opts("gamma", free_port(), false),
    )
    .await
    .unwrap();
    let c = client(&paths_c, pa, &paths_a).await;
    assert!(c.list_services().await.is_ok());
    let c_id = DeviceKey::load_or_create(&paths_c.device_key())
        .unwrap()
        .id();
    a.rpc("enroll.revoke", json!({"device_id": c_id.0}))
        .await
        .unwrap();
    assert_eq!(
        c.list_services().await.unwrap_err().code,
        ErrorCode::Unauthenticated
    );
    assert!(config_of(&a).await.devices[&c_id.0].revoked);
    wait_for("revocation on B", 20, || async {
        config_of(&b)
            .await
            .devices
            .get(&c_id.0)
            .map(|d| d.revoked)
            .unwrap_or(false)
    })
    .await;

    // ---- push.register touches only leaf fields; the device stays enrolled.
    b.rpc("push.register", json!({"token": "abcd", "env": "sandbox"}))
        .await
        .unwrap();
    let b_id = DeviceKey::load_or_create(&paths_b.device_key())
        .unwrap()
        .id();
    wait_for("push token on A", 20, || async {
        config_of(&a)
            .await
            .devices
            .get(&b_id.0)
            .map(|d| d.push_token == "abcd")
            .unwrap_or(false)
    })
    .await;

    // ---- offline edits on both nodes → conflict → resolve.
    drop(b);
    agent_b.shutdown().await;
    wait_for("beta offline", 30, || async { !online(&a, "beta").await }).await;
    edit(&a, &["push", "apns_topic"], json!("topic.from.alpha")).await;
    {
        let log = ConfigLog::open(
            &paths_b.config_dir(),
            DeviceKey::load_or_create(&paths_b.device_key()).unwrap(),
        )
        .unwrap();
        log.edit(ConfigEdit {
            ops: vec![EditOp::Set {
                path: vec!["push".into(), "apns_topic".into()],
                value: json!("topic.from.beta"),
            }],
            message: "offline edit".into(),
        })
        .unwrap();
    }
    agent_b = start(&paths_b, &fake).await;
    b = client(&paths_b, pb, &paths_b).await;
    wait_for("conflict visible on A", 30, || async {
        conflicts(&a)
            .await
            .iter()
            .any(|c| c.path == vec!["push".to_string(), "apns_topic".to_string()])
    })
    .await;
    let cf = conflicts(&a).await;
    assert_eq!(cf[0].candidates.len(), 2, "{cf:?}");
    a.rpc(
        "config.resolve",
        json!({"path": ["push", "apns_topic"], "value": "topic.final"}),
    )
    .await
    .unwrap();
    assert!(conflicts(&a).await.is_empty());
    wait_for("resolution on B", 30, || async {
        config_of(&b).await.push.apns_topic == "topic.final" && conflicts(&b).await.is_empty()
    })
    .await;

    // ---- assistant one-off: llm.chat served by B, write needs approval decided from B.
    edit(
        &a,
        &["adapters", "fake"],
        json!({"kind": "fakellm", "service": "", "node": "beta", "settings": {}}),
    )
    .await;
    wait_for("fake adapter on B", 20, || async {
        let v = a.rpc("intents.list", json!({})).await.unwrap();
        v["intents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["name"] == "test.write" && d["node"] == "beta")
    })
    .await;
    let ms = b.rpc("models.status", json!({})).await.unwrap();
    assert_eq!(ms["quick"]["available"], true, "{ms}");
    assert_eq!(ms["quick"]["node"], "beta");
    assert_eq!(ms["quick"]["model"], "fake-quick");
    {
        let mut r = fake.replies.lock().unwrap();
        r.push_back(json!({"kind": "one_off", "intents": ["test.write"], "search_queries": [], "expected_calls": 1, "writes": true, "reason": "test"}).to_string());
        r.push_back(json!({"action": "call", "intent": "test.write", "input": {"value": "x"}, "why": "Do the test write"}).to_string());
        r.push_back(json!({"action": "final", "answer": "The test write is done."}).to_string());
    }
    // Asked from B's client: B forwards assistant.* to the anchor.
    let conv = b
        .rpc("assistant.ask", json!({"text": "please do the test write"}))
        .await
        .unwrap();
    let id = conv["id"].as_str().unwrap().to_string();
    wait_for("waiting_approval", 30, || {
        let b = b.clone();
        let id = id.clone();
        async move {
            let c = b.rpc("assistant.get", json!({"id": id})).await.unwrap();
            c["status"] == "waiting_approval" || c["status"] == "done" || c["status"] == "error"
        }
    })
    .await;
    let conv = b.rpc("assistant.get", json!({"id": id})).await.unwrap();
    assert_eq!(conv["status"], "waiting_approval", "{conv}");
    assert!(fake.writes.lock().unwrap().is_empty());
    let pending = b
        .rpc("approvals.list", json!({"state": "pending"}))
        .await
        .unwrap();
    let ap = pending
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["intent"] == "test.write")
        .cloned()
        .expect("pending approval");
    let ap_id = ap["id"].as_str().unwrap();
    let decided = b
        .rpc(
            "approvals.decide",
            json!({"id": ap_id, "approve": true, "remember": false}),
        )
        .await
        .unwrap();
    assert_eq!(decided["state"], "approved");
    wait_for("conversation done", 30, || {
        let b = b.clone();
        let id = id.clone();
        async move { b.rpc("assistant.get", json!({"id": id})).await.unwrap()["status"] == "done" }
    })
    .await;
    assert_eq!(
        fake.writes.lock().unwrap().len(),
        1,
        "test.write ran exactly once on B"
    );
    // Decided approvals are listed without a state filter (used by `orbit mcp`).
    let all = b.rpc("approvals.list", json!({})).await.unwrap();
    assert!(all
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["id"] == ap_id && a["state"] == "approved"));
    // The approval request was pushed through the anchor's notifier.
    let log_a = agent_a.notification_log().expect("default notifier");
    assert!(
        log_a.recent().iter().any(|n| n.url.contains(ap_id)),
        "{:?}",
        log_a.recent()
    );
    // Ambient mode RPCs are anchor-only: B forwards them to A.
    let history = b
        .rpc("notifications.list", json!({"limit": 20}))
        .await
        .unwrap();
    assert!(
        history
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["url"].as_str().unwrap_or("").contains(ap_id)),
        "{history}"
    );
    let feed = b.rpc("ambient.feed", json!({})).await.unwrap();
    assert_eq!(feed["status"]["nodes_total"], 2, "{feed}");
    assert!(feed["image"].is_null());
    let audit = b.rpc("audit.list", json!({"limit": 50})).await.unwrap();
    assert!(
        audit
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["intent"] == "test.write"),
        "{audit}"
    );

    // An MCP caller entering non-anchor B is gated on the anchor (approval required there).
    let mcp = Caller::Mcp {
        device: b_id.clone(),
        client: "test".into(),
    };
    let err = b
        .invoke_intent("test.write", &json!({"value": "y"}), &mcp, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired, "{err:?}");
    let pending = a
        .rpc("approvals.list", json!({"state": "pending"}))
        .await
        .unwrap();
    assert!(pending
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["id"] == err.data["approval_id"]));

    // ---- standing task: event on B → scheduler on anchor A → orbit.notify → log.
    let task = json!({
        "id": "t-ping", "title": "Ping watch", "request": "tell me about pings",
        "explanation": "When a test.ping event arrives you get a notification.",
        "trigger": {"type": "event", "name": "test.ping", "filter": null},
        "check": {"intent": "", "input": {}, "condition": null},
        "fuzzy": null,
        "action": {"type": "notify", "title": "Ping arrived", "body": "{{event.payload.msg}} from {{event.node}}", "url": ""},
        "end": {"type": "never"},
        "state": "armed"
    });
    edit(&a, &["tasks", "t-ping"], task).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    agent_b
        .context()
        .events
        .emit(Event::new("test.ping", "beta", json!({"msg": "hello"})));
    wait_for("task notification on A", 20, || async {
        log_a
            .recent()
            .iter()
            .any(|n| n.title == "Ping arrived" && n.body.contains("hello"))
    })
    .await;
    let runs = a
        .rpc("tasks.runs", json!({"id": "t-ping", "limit": 5}))
        .await
        .unwrap();
    assert!(
        runs.as_array()
            .unwrap()
            .iter()
            .any(|r| r["outcome"] == "matched"),
        "{runs}"
    );

    drop(b);
    drop(a);
    agent_b.shutdown().await;
    agent_a.shutdown().await;
}
