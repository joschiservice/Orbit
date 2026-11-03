//! Same-machine enrollment: an owner agent keeps a fresh one-time client token in
//! `ORBIT_HOME/local-join.json`; a client joins with it and the file rotates.

use orbit_agent::setup::{self, NodeOptions};
use orbit_agent::{local_join, Agent};
use orbit_config::enroll::JoinToken;
use orbit_core::paths::{AgentSettings, Paths};
use orbit_core::{DeviceId, DeviceKey};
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

async fn read_token(paths: &Paths) -> JoinToken {
    let file = local_join::path(&paths.home);
    for _ in 0..50 {
        if let Ok(bytes) = std::fs::read(&file) {
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            return JoinToken::decode(v["token"].as_str().unwrap()).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{} never appeared", file.display());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_joins_with_local_token_and_file_rotates() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let paths = Paths::new(dir.path());
    let opts = NodeOptions {
        name: "alpha".into(),
        listen: format!("0.0.0.0:{port}"),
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

    let t = read_token(&paths).await;
    assert_eq!(t.addr, format!("127.0.0.1:{port}"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(local_join::path(&paths.home))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // A client on this machine joins with it.
    let key = DeviceKey::generate();
    let conn = OrbitClient::new(&key)
        .unwrap()
        .connect(&t.addr, Some(&DeviceId(t.node_device_id.clone())))
        .await
        .unwrap();
    let r = conn
        .rpc(
            "enroll.join",
            json!({ "token": t.encode(), "name": "Test Mac app", "kind": "client" }),
        )
        .await
        .unwrap();
    assert_eq!(r["owner_key"], t.owner_key);

    // The used token is replaced by a new one.
    let mut rotated = false;
    for _ in 0..300 {
        if read_token(&paths).await.secret != t.secret {
            rotated = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(rotated, "local join token was not rotated after use");

    agent.shutdown().await;
    assert!(
        !local_join::path(&paths.home).exists(),
        "token file removed on shutdown"
    );
}
