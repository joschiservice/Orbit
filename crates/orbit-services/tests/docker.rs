//! Docker and Compose integration tests against the local Docker daemon.
//! Skipped (with a message) when Docker is not reachable.

use futures::StreamExt;
use orbit_core::model::{RunState, Runtime, ServiceSpec};
use orbit_services::{LogLine, ServiceManager};
use std::process::Command;
use std::time::Duration;

const IMAGE: &str = "nginx:alpine";

fn docker_available() -> bool {
    let ok = Command::new("docker")
        .arg("info")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("docker not reachable; skipping");
    }
    ok
}

fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_micros() % 1_000_000_000
    )
}

/// Removes the container even if the test panics.
struct ContainerGuard(String);
impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", &self.0]).output();
    }
}

/// Tears the compose project down even if the test panics.
struct ComposeGuard {
    project: String,
    file: String,
    dir: std::path::PathBuf,
}
impl Drop for ComposeGuard {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args([
                "compose",
                "-p",
                &self.project,
                "-f",
                &self.file,
                "down",
                "-t",
                "1",
            ])
            .output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn docker_lifecycle() {
    if !docker_available() {
        return;
    }
    let name = unique("orbit-test");
    let _guard = ContainerGuard(name.clone());
    let spec = ServiceSpec {
        name: "web".into(),
        node: "local".into(),
        runtime: Runtime::Docker {
            container: name.clone(),
            image: IMAGE.into(),
            ports: vec!["127.0.0.1::80".into()],
            env: vec!["FOO=bar".into()],
            volumes: vec![],
        },
        ..Default::default()
    };
    let mgr = ServiceManager::new("");

    let st = mgr.status(&spec).await;
    assert_eq!(
        (st.state, st.detail.as_str()),
        (RunState::Stopped, "container not found")
    );
    assert_eq!(st.runtime, "docker");
    assert!(mgr.metrics(&spec).await.is_none());

    let msg = mgr.start(&spec).await.unwrap();
    assert!(msg.contains("created"), "{msg}");
    let st = mgr.status(&spec).await;
    assert_eq!(st.state, RunState::Running, "{st:?}");
    assert!(st.since_unix > 0);

    // Env was applied.
    let out = Command::new("docker")
        .args(["exec", &name, "sh", "-c", "echo $FOO"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "bar");

    // nginx prints its entrypoint banner on startup; give it a moment.
    let mut lines: Vec<LogLine> = Vec::new();
    for _ in 0..20 {
        lines = mgr.logs(&spec, 50, false).collect().await;
        if !lines.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(!lines.is_empty(), "no logs");
    assert!(
        lines
            .iter()
            .all(|l| l.service == "web" && l.stream != "system"),
        "{lines:?}"
    );
    // Timestamps came from docker, not "now": they must not lie in the future.
    let now = chrono::Utc::now().timestamp_millis();
    // ...and the RFC3339 prefix ("2024-01-02T...") was stripped from the text.
    assert!(
        lines
            .iter()
            .all(|l| l.ts_unix_ms <= now && l.line.get(10..11) != Some("T")),
        "{lines:?}"
    );

    // Following yields the history then keeps the stream open; dropping it is fine.
    let mut follow = mgr.logs(&spec, 1, true);
    let first = tokio::time::timeout(Duration::from_secs(10), follow.next())
        .await
        .unwrap();
    assert!(first.is_some());
    drop(follow);

    let m = mgr
        .metrics(&spec)
        .await
        .expect("metrics for running container");
    assert_eq!(m.name, "web");
    assert!(m.mem_bytes > 0, "{m:?}");

    let msg = mgr.update(&spec).await.unwrap();
    assert!(msg.contains("up to date"), "{msg}");

    let msg = mgr.restart(&spec).await.unwrap();
    assert!(msg.contains("restarted"), "{msg}");
    assert_eq!(mgr.status(&spec).await.state, RunState::Running);

    mgr.stop(&spec).await.unwrap();
    let st = mgr.status(&spec).await;
    assert!(
        matches!(st.state, RunState::Stopped | RunState::Failed),
        "{st:?}"
    );
    // Stopping again is fine.
    mgr.stop(&spec).await.unwrap();
    assert!(mgr.metrics(&spec).await.is_none());
}

#[tokio::test]
async fn docker_missing_without_image_errors() {
    if !docker_available() {
        return;
    }
    let spec = ServiceSpec {
        name: "ghost".into(),
        runtime: Runtime::Docker {
            container: unique("orbit-test-ghost"),
            image: String::new(),
            ports: vec![],
            env: vec![],
            volumes: vec![],
        },
        ..Default::default()
    };
    let mgr = ServiceManager::new("");
    assert!(mgr.start(&spec).await.is_err());
    assert!(mgr.stop(&spec).await.is_ok());
}

#[tokio::test]
async fn docker_unreachable_is_unknown() {
    let spec = ServiceSpec {
        name: "x".into(),
        runtime: Runtime::Docker {
            container: "whatever".into(),
            image: String::new(),
            ports: vec![],
            env: vec![],
            volumes: vec![],
        },
        ..Default::default()
    };
    let mgr = ServiceManager::new("unix:///nonexistent/docker.sock");
    let st = mgr.status(&spec).await;
    assert_eq!(st.state, RunState::Unknown);
    assert!(!st.detail.is_empty());
    let lines: Vec<LogLine> = mgr.logs(&spec, 10, false).collect().await;
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].stream, "system");
}

#[tokio::test]
async fn compose_lifecycle() {
    if !docker_available() {
        return;
    }
    let project = unique("orbit-test-compose");
    let dir = std::env::temp_dir().join(&project);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("compose.yml");
    std::fs::write(&file, format!("services:\n  web:\n    image: {IMAGE}\n")).unwrap();
    let file = file.display().to_string();
    let _guard = ComposeGuard {
        project: project.clone(),
        file: file.clone(),
        dir,
    };
    let spec = ServiceSpec {
        name: "composed".into(),
        runtime: Runtime::Compose {
            file: file.clone(),
            project: project.clone(),
            main: "web".into(),
        },
        ..Default::default()
    };
    let mgr = ServiceManager::new("");

    assert_eq!(mgr.status(&spec).await.state, RunState::Stopped);
    mgr.start(&spec).await.unwrap();
    let st = mgr.status(&spec).await;
    assert_eq!(st.state, RunState::Running, "{st:?}");
    assert!(st.since_unix > 0);

    let mut lines: Vec<LogLine> = Vec::new();
    for _ in 0..20 {
        lines = mgr.logs(&spec, 20, false).collect().await;
        if !lines.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(!lines.is_empty(), "no compose logs");
    assert!(
        lines
            .iter()
            .all(|l| !l.line.contains(" | ") || !l.line.starts_with("web-")),
        "{lines:?}"
    );

    let m = mgr.metrics(&spec).await.expect("compose metrics");
    assert!(m.mem_bytes > 0);

    mgr.stop(&spec).await.unwrap();
    let st = mgr.status(&spec).await;
    assert!(
        matches!(st.state, RunState::Stopped | RunState::Failed),
        "{st:?}"
    );
}
