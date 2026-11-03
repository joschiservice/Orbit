//! `apps.*` Rpc: probe, job lifecycle and errors (no real installs).

use orbit_agent::apps::{Job, State};
use orbit_agent::setup::{self, NodeOptions};
use orbit_agent::{local_join, Agent};
use orbit_config::enroll::JoinToken;
use orbit_core::paths::{AgentSettings, Paths};
use orbit_core::{DeviceId, DeviceKey, ErrorCode};
use orbit_net::OrbitClient;
use serde_json::json;
use std::time::Duration;

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_jobs_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let paths = Paths::new(dir.path());
    let opts = NodeOptions {
        name: "alpha".into(),
        listen: format!("127.0.0.1:{port}"),
        advertise: vec![],
        transport: "static".into(),
        anchor: true,
    };
    setup::init(&paths, &opts).unwrap();
    let agent = Agent::builder(paths.clone())
        .settings(AgentSettings::load(&paths.agent_toml()).unwrap())
        .start()
        .await
        .unwrap();

    // Enroll a client with the same-machine token.
    let file = local_join::path(&paths.home);
    let mut token = None;
    for _ in 0..50 {
        if let Ok(b) = std::fs::read(&file) {
            let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
            token = Some(JoinToken::decode(v["token"].as_str().unwrap()).unwrap());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let t = token.expect("local join token");
    let key = DeviceKey::generate();
    let node_id = DeviceId(t.node_device_id.clone());
    let conn = OrbitClient::new(&key)
        .unwrap()
        .connect(&t.addr, Some(&node_id))
        .await
        .unwrap();
    conn.rpc(
        "enroll.join",
        json!({ "token": t.encode(), "name": "Test app", "kind": "client" }),
    )
    .await
    .unwrap();
    let conn = OrbitClient::new(&key)
        .unwrap()
        .connect(&t.addr, Some(&node_id))
        .await
        .unwrap();

    let probe = conn.rpc("apps.probe", json!({})).await.unwrap();
    assert_eq!(probe["node"], "alpha");
    assert_eq!(probe["anchor"], true);
    assert!(probe["runtimes"]["lmstudio"]["installed"].is_boolean());
    assert!(probe["runtimes"]["ollama"]["running"].is_boolean());
    assert!(probe["jobs"].as_array().unwrap().is_empty());

    let e = conn
        .rpc("apps.install", json!({ "app": "nope" }))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
    let e = conn
        .rpc("apps.set_models", json!({ "quick": "x" }))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound, "Local AI isn't installed");
    let e = conn
        .rpc(
            "apps.install",
            json!({ "app": "mail", "account": { "email": "not-an-address", "password": "x" } }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        e.code,
        ErrorCode::InvalidInput,
        "account is validated before the job starts"
    );

    // A mail install with a missing binary fails at its first step.
    let job: Job = serde_json::from_value(
        conn.rpc(
            "apps.install",
            json!({ "app": "mail", "bin": "/nonexistent/orbit-mail" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(job.app, "mail");
    assert_eq!(job.steps.len(), 4);
    let mut last = job.clone();
    for _ in 0..50 {
        let jobs: Vec<Job> =
            serde_json::from_value(conn.rpc("apps.jobs", json!({})).await.unwrap()).unwrap();
        last = jobs.into_iter().find(|j| j.id == job.id).unwrap();
        if last.state != State::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(last.state, State::Failed);
    assert_eq!(last.steps[0].state, State::Failed);
    assert_eq!(last.steps[1].state, State::Pending);
    assert!(
        last.message.contains("orbit-mail isn't installed on alpha"),
        "{}",
        last.message
    );
    assert!(last.finished_ms.is_some());

    // Nothing was registered; removing is a no-op.
    let r = conn
        .rpc("apps.remove", json!({ "app": "mail" }))
        .await
        .unwrap();
    assert_eq!(r["removed"], "mail");
    let cfg = conn.rpc("config.get", json!({})).await.unwrap();
    assert!(cfg["services"].get("mail").is_none());

    agent.shutdown().await;
}
