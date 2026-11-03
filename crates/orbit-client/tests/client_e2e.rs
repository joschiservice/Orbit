//! Two real agents in-process + an orbit-client that joins as a `client` device.

use orbit_agent::setup::{self, NodeOptions};
use orbit_agent::{Agent, RunningAgent};
use orbit_client::Client;
use orbit_core::paths::{AgentSettings, Paths};
use orbit_core::{ConfigEdit, DeviceKey, EditOp, ErrorCode, OrbitConfig, Runtime, ServiceSpec};
use orbit_net::{NodeConn, OrbitClient};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

async fn start(paths: &Paths) -> RunningAgent {
    let mut s = AgentSettings::load(&paths.agent_toml()).unwrap();
    s.reconcile_interval_secs = 1;
    s.metrics_interval_secs = 1;
    Agent::builder(paths.clone())
        .settings(s)
        .start()
        .await
        .unwrap()
}

async fn node_conn(paths: &Paths, port: u16) -> NodeConn {
    let key = DeviceKey::load_or_create(&paths.device_key()).unwrap();
    OrbitClient::new(&key)
        .unwrap()
        .connect(&format!("127.0.0.1:{port}"), Some(&key.id()))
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

async fn config_of(c: &NodeConn) -> OrbitConfig {
    serde_json::from_value(c.rpc("config.get", json!({})).await.unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_against_two_agents() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("orbit_client=debug")
        .with_test_writer()
        .try_init();
    let (dir_a, dir_b, dir_c, work) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (pa, pb) = (free_port(), free_port());
    let (paths_a, paths_b) = (Paths::new(dir_a.path()), Paths::new(dir_b.path()));

    setup::init(&paths_a, &opts("alpha", pa, true)).unwrap();
    let _agent_a = start(&paths_a).await;
    let a = node_conn(&paths_a, pa).await;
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
    let _agent_b = start(&paths_b).await;
    let b = node_conn(&paths_b, pb).await;

    // Client: not enrolled → config/node calls refuse; join with a client token.
    let client = Client::open(dir_c.path()).unwrap();
    assert!(!client.is_enrolled());
    assert_eq!(
        client.call("nodes.list", json!({})).await.unwrap_err().code,
        ErrorCode::Unauthenticated
    );
    let tok = a
        .rpc(
            "enroll.create_token",
            json!({"name": "test-app", "kind": "client"}),
        )
        .await
        .unwrap();
    client
        .join(tok["token"].as_str().unwrap(), "Test App")
        .await
        .unwrap();
    assert!(client.is_enrolled());
    let cfg: OrbitConfig =
        serde_json::from_value(client.call("config.get", json!({})).await.unwrap()).unwrap();
    assert_eq!(
        cfg.devices.get(&client.device_id().0).unwrap().name,
        "Test App"
    );

    // Events: record everything.
    let events: Arc<Mutex<Vec<Value>>> = Arc::default();
    let ev2 = events.clone();
    let sub = client.subscribe(
        vec!["*".into()],
        Arc::new(move |json: String| {
            ev2.lock()
                .unwrap()
                .push(serde_json::from_str(&json).unwrap())
        }),
    );
    let has_event = |name: &str| {
        let name = name.to_string();
        let events = events.clone();
        move || {
            let found = events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e["name"] == name.as_str());
            async move { found }
        }
    };

    // nodes.list: both nodes online with metrics and latency.
    wait_for("both nodes online with metrics", 30, || async {
        let nodes = client.call("nodes.list", json!({})).await.unwrap();
        let arr = nodes.as_array().unwrap().clone();
        arr.len() == 2
            && arr.iter().all(|n| {
                n["online"] == true && n["metrics"].is_object() && n["latency_ms"].is_number()
            })
    })
    .await;
    let nodes = client.call("nodes.list", json!({})).await.unwrap();
    assert_eq!(nodes[0]["name"], "alpha"); // anchor first
    assert_eq!(nodes[0]["anchor"], true);
    wait_for(
        "node online + metrics events",
        15,
        has_event("metrics.sample"),
    )
    .await;
    wait_for("online event", 5, has_event("orbit.node.online")).await;

    // Config edit on the client replica → syncs to the nodes; service pinned to beta.
    let w = work.path().display().to_string();
    let spec = ServiceSpec {
        name: "svc".into(),
        node: "beta".into(),
        runtime: Runtime::Command {
            start: format!("touch {w}/running && echo started >> {w}/log"),
            stop: format!("rm -f {w}/running && echo stopped >> {w}/log"),
            status: format!("test -f {w}/running"),
            logs: format!("tail -n {{lines}} {w}/log"),
            update: String::new(),
        },
        desired: orbit_core::Desired::Stopped,
        ..Default::default()
    };
    let edit = ConfigEdit {
        ops: vec![EditOp::Set {
            path: vec!["services".into(), "svc".into()],
            value: serde_json::to_value(&spec).unwrap(),
        }],
        message: "add svc from client".into(),
    };
    client
        .call("config.edit", serde_json::to_value(&edit).unwrap())
        .await
        .unwrap();
    wait_for("client edit reaches alpha and beta", 30, || async {
        config_of(&a).await.services.contains_key("svc")
            && config_of(&b).await.services.contains_key("svc")
    })
    .await;
    let history = client
        .call("config.history", json!({"limit": 5}))
        .await
        .unwrap();
    assert!(history
        .as_array()
        .unwrap()
        .iter()
        .any(|h| h["message"] == "add svc from client"));

    // services.list fan-out sees svc on beta; service.action routes to beta.
    wait_for("svc listed", 20, || async {
        let s = client.call("services.list", json!({})).await.unwrap();
        s.as_array()
            .unwrap()
            .iter()
            .any(|x| x["name"] == "svc" && x["node"] == "beta" && x["state"] == "stopped")
    })
    .await;
    let r = client
        .call(
            "service.action",
            json!({"service": "svc", "action": "start"}),
        )
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    wait_for("svc running", 20, || async {
        let s = client.call("services.list", json!({})).await.unwrap();
        s.as_array()
            .unwrap()
            .iter()
            .any(|x| x["name"] == "svc" && x["state"] == "running")
    })
    .await;
    assert!(work.path().join("running").exists());
    wait_for(
        "state_changed event",
        15,
        has_event("orbit.service.state_changed"),
    )
    .await;
    // Desired state recorded in config reaches the client replica.
    wait_for("desired=running synced to client", 30, || async {
        let cfg: OrbitConfig =
            serde_json::from_value(client.call("config.get", json!({})).await.unwrap()).unwrap();
        cfg.services
            .get("svc")
            .map(|s| s.desired == orbit_core::Desired::Running)
            .unwrap_or(false)
    })
    .await;

    // logs.tail, intents.list, intent.invoke (built-in), forwarded rpc.
    let logs = client
        .call("logs.tail", json!({"service": "svc", "lines": 10}))
        .await
        .unwrap();
    assert!(
        logs.as_array()
            .unwrap()
            .iter()
            .any(|l| l["line"].as_str().unwrap_or("").contains("started")),
        "{logs}"
    );
    let intents = client.call("intents.list", json!({})).await.unwrap();
    assert!(intents
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["name"] == "orbit.services.list"));
    let listed = client
        .call(
            "intent.invoke",
            json!({"name": "orbit.services.list", "input": {}}),
        )
        .await
        .unwrap();
    assert!(listed.to_string().contains("svc"), "{listed}");
    let info = client.call("node.info", json!({})).await.unwrap();
    assert_eq!(info["name"], "alpha");
    let sync = client.call("config.sync", json!({})).await.unwrap();
    assert!(sync["pulled"].is_number());
    let glances = client.call("glances.list", json!({})).await.unwrap();
    assert!(glances.is_array());

    // Unsubscribe stops delivery.
    client.unsubscribe(sub);
    let n = events.lock().unwrap().len();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(events.lock().unwrap().len(), n);

    // Reopen from disk: still enrolled, same identity.
    let id = client.device_id();
    client.shutdown();
    drop(client);
    let again = Client::open(dir_c.path()).unwrap();
    assert!(again.is_enrolled());
    assert_eq!(again.device_id(), id);
    again.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_replica() {
    let (dir_a, dir_c) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let pa = free_port();
    let paths_a = Paths::new(dir_a.path());
    setup::init(&paths_a, &opts("alpha", pa, true)).unwrap();
    let agent = start(&paths_a).await;
    let a = node_conn(&paths_a, pa).await;
    let tok = a
        .rpc(
            "enroll.create_token",
            json!({"name": "app", "kind": "client"}),
        )
        .await
        .unwrap();
    let client = Client::open(dir_c.path()).unwrap();
    client
        .join(tok["token"].as_str().unwrap(), "App")
        .await
        .unwrap();
    a.close();
    agent.shutdown().await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Node gone: config works from the replica, node calls are Unavailable.
    wait_for("alpha offline", 30, || async {
        client.call("nodes.list", json!({})).await.unwrap()[0]["online"] == false
    })
    .await;
    let edit = ConfigEdit {
        ops: vec![EditOp::Set {
            path: vec!["models".into(), "work_idle_unload_secs".into()],
            value: json!(120),
        }],
        message: "offline edit".into(),
    };
    client
        .call("config.edit", serde_json::to_value(&edit).unwrap())
        .await
        .unwrap();
    let cfg: OrbitConfig =
        serde_json::from_value(client.call("config.get", json!({})).await.unwrap()).unwrap();
    assert_eq!(cfg.models.work_idle_unload_secs, 120);
    let e = client
        .call(
            "service.action",
            json!({"service": "nope", "action": "start"}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
    let e = client.call("assistant.list", json!({})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable);
    let e = client.call("config.sync", json!({})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable);
    assert!(client
        .call("services.list", json!({}))
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());
    client.shutdown();
}
