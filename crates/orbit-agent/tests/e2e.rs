//! Two agents on localhost: init, join with a token, mesh, remote service control,
//! logs, intents, config sync, event relay and enrollment enforcement.

use futures::StreamExt;
use orbit_agent::setup::{self, NodeOptions};
use orbit_agent::{Agent, RunningAgent};
use orbit_core::paths::{AgentSettings, Paths};
use orbit_core::{
    Caller, ConfigEdit, DeviceKey, EditOp, ErrorCode, OrbitConfig, Runtime, ServiceSpec,
};
use orbit_net::{NodeConn, OrbitClient};
use serde_json::json;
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

async fn local_client(paths: &Paths, port: u16) -> NodeConn {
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

async fn online(c: &NodeConn, node: &str) -> bool {
    let nodes = c.rpc("mesh.status", json!({})).await.unwrap();
    nodes
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["name"] == node && n["online"] == true)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_nodes_end_to_end() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("orbit_agent=debug,orbit_net=debug")
        .with_test_writer()
        .try_init();
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (pa, pb) = (free_port(), free_port());
    let paths_a = Paths::new(dir_a.path());
    let paths_b = Paths::new(dir_b.path());

    // Node A: genesis.
    setup::init(&paths_a, &opts("alpha", pa, true)).unwrap();
    let agent_a = start(&paths_a).await;
    let a = local_client(&paths_a, pa).await;
    assert_eq!(a.ping().await.unwrap().node_name, "alpha");

    // Token for B, B joins.
    let tok = a
        .rpc(
            "enroll.create_token",
            json!({"name": "beta", "kind": "node"}),
        )
        .await
        .unwrap();
    let token = tok["token"].as_str().unwrap().to_string();
    setup::join(&paths_b, &token, &opts("beta", pb, false))
        .await
        .unwrap();
    // The token is single-use.
    let dir_c = tempfile::tempdir().unwrap();
    assert!(setup::join(
        &Paths::new(dir_c.path()),
        &token,
        &opts("gamma", free_port(), false)
    )
    .await
    .is_err());

    let agent_b = start(&paths_b).await;
    let b = local_client(&paths_b, pb).await;
    wait_for("both nodes online", 20, || async {
        online(&a, "beta").await && online(&b, "alpha").await
    })
    .await;

    // Unenrolled device is rejected.
    let stranger = OrbitClient::new(&DeviceKey::generate())
        .unwrap()
        .connect(&format!("127.0.0.1:{pa}"), None)
        .await
        .unwrap();
    assert!(stranger.ping().await.is_ok());
    assert_eq!(
        stranger.list_services().await.unwrap_err().code,
        ErrorCode::Unauthenticated
    );

    // Add a command-runtime service pinned to B, through A.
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
        message: "add svc".into(),
    };
    a.rpc("config.edit", serde_json::to_value(&edit).unwrap())
        .await
        .unwrap();
    wait_for("service config on B", 20, || async {
        config_of(&b).await.services.contains_key("svc")
    })
    .await;

    // Anchor relays B's events.
    // Subscribe with B's key too: the CLI on a node shares the node's device key.
    let b_key = DeviceKey::load_or_create(&paths_b.device_key()).unwrap();
    let a_id = DeviceKey::load_or_create(&paths_a.device_key())
        .unwrap()
        .id();
    let b_at_a = OrbitClient::new(&b_key)
        .unwrap()
        .connect(&format!("127.0.0.1:{pa}"), Some(&a_id))
        .await
        .unwrap();
    let streams = vec![
        a.subscribe(vec!["orbit.service.*".into()]).await.unwrap(),
        b_at_a
            .subscribe(vec!["orbit.service.*".into()])
            .await
            .unwrap(),
    ];

    // B's service list from A's client: directly listed by B, and via the built-in intent on A.
    let listed = a
        .invoke_intent(
            "orbit.services.list",
            &json!({}),
            &Caller::User {
                device: a.peer().clone(),
            },
            None,
        )
        .await
        .unwrap();
    let svc = listed["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "svc")
        .cloned()
        .expect("svc listed via A");
    assert_eq!(svc["node"], "beta");
    assert_eq!(svc["state"], "stopped");

    // Start through A (forwarded to B).
    let r = a.service_action("svc", "start").await.unwrap();
    assert!(r.ok, "{}", r.message);
    assert!(work.path().join("running").exists());
    let states = b.list_service_states().await.unwrap();
    assert_eq!(
        states.iter().find(|s| s.name == "svc").unwrap().state,
        orbit_core::RunState::Running
    );
    wait_for("desired=running synced to A", 20, || async {
        config_of(&a).await.services["svc"].desired == orbit_core::Desired::Running
    })
    .await;

    for mut events in streams {
        let ev = tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(e) = events.next().await {
                let e = e.unwrap();
                if e.name == "orbit.service.state_changed" && e.node == "beta" {
                    return e;
                }
            }
            panic!("event stream ended");
        })
        .await
        .expect("relayed state_changed event");
        assert_eq!(ev.payload["service"], "svc");
        assert_eq!(ev.payload["state"], "running");
    }

    // Logs through A.
    let lines: Vec<_> = a.tail_logs("svc", 10, false).await.unwrap().collect().await;
    assert!(
        lines
            .iter()
            .any(|l| l.as_ref().unwrap().line.contains("started")),
        "{lines:?}"
    );

    // Built-in intents invoked remotely: metrics of B, stop via intent.
    let m = a
        .invoke_intent(
            "orbit.metrics.node",
            &json!({"node": "beta"}),
            &Caller::User {
                device: a.peer().clone(),
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(m["node"], "beta");
    assert!(m["mem_total"].as_u64().unwrap() > 0);
    let r = a
        .invoke_intent(
            "orbit.service.stop",
            &json!({"service": "svc"}),
            &Caller::User {
                device: a.peer().clone(),
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(r["ok"], true);
    assert!(!work.path().join("running").exists());
    let logs = a
        .invoke_intent(
            "orbit.logs.tail",
            &json!({"service": "svc", "lines": 5}),
            &Caller::User {
                device: a.peer().clone(),
            },
            None,
        )
        .await
        .unwrap();
    assert!(logs["lines"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l["line"] == "stopped"));

    // Automated callers can't write without approval; reads are fine.
    let task = Caller::Task {
        task_id: "t1".into(),
    };
    let err = a
        .invoke_intent(
            "orbit.service.start",
            &json!({"service": "svc"}),
            &task,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PermissionDenied);
    assert!(a
        .invoke_intent("orbit.services.list", &json!({}), &task, None)
        .await
        .is_ok());
    let n = a
        .invoke_intent("orbit.notify", &json!({"title": "hi"}), &task, None)
        .await
        .unwrap();
    assert_eq!(n["delivered"], 0);
    // Non-anchor forwards notify to the anchor.
    let n = b
        .invoke_intent("orbit.notify", &json!({"title": "from b"}), &task, None)
        .await
        .unwrap();
    assert_eq!(n["delivered"], 0);

    // Intents of all nodes are listed; unknown intents are not found.
    let all = b.rpc("intents.list", json!({})).await.unwrap();
    assert!(all["intents"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["name"] == "orbit.service.start"));
    let err = a
        .invoke_intent(
            "nope.nothing",
            &json!({}),
            &Caller::User {
                device: a.peer().clone(),
            },
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);

    // Config change on A appears on B.
    let edit = ConfigEdit {
        ops: vec![EditOp::Set {
            path: vec!["push".into(), "apns_topic".into()],
            value: json!("dev.orbit.app"),
        }],
        message: "push".into(),
    };
    a.rpc("config.edit", serde_json::to_value(&edit).unwrap())
        .await
        .unwrap();
    wait_for("push topic on B", 20, || async {
        config_of(&b).await.push.apns_topic == "dev.orbit.app"
    })
    .await;
    // ...and the reverse direction.
    let edit = ConfigEdit {
        ops: vec![EditOp::Set {
            path: vec!["push".into(), "apns_key_id".into()],
            value: json!("K1"),
        }],
        message: "push".into(),
    };
    b.rpc("config.edit", serde_json::to_value(&edit).unwrap())
        .await
        .unwrap();
    wait_for("key id on A", 20, || async {
        config_of(&a).await.push.apns_key_id == "K1"
    })
    .await;
    let hist = a
        .rpc("config.history", json!({"limit": 100}))
        .await
        .unwrap();
    assert!(hist.as_array().unwrap().len() >= 5);

    // Search and node info.
    let hits = a
        .rpc("search", json!({"query": "service", "limit": 50}))
        .await
        .unwrap();
    assert!(!hits.as_array().unwrap().is_empty());
    let info = b.rpc("node.info", json!({})).await.unwrap();
    assert_eq!(info["name"], "beta");
    let ms = a.rpc("models.status", json!({})).await.unwrap();
    assert_eq!(ms["quick"]["available"], false);

    // Declarative reconcile: desired=running in config → B starts it by itself.
    let edit = ConfigEdit {
        ops: vec![EditOp::Set {
            path: vec!["services".into(), "svc".into(), "desired".into()],
            value: json!("running"),
        }],
        message: "want running".into(),
    };
    a.rpc("config.edit", serde_json::to_value(&edit).unwrap())
        .await
        .unwrap();
    wait_for("reconcile starts svc on B", 30, || async {
        work.path().join("running").exists()
    })
    .await;

    // B going offline is noticed by A.
    drop(b);
    agent_b.shutdown().await;
    wait_for("beta offline", 40, || async { !online(&a, "beta").await }).await;
    agent_a.shutdown().await;
}
