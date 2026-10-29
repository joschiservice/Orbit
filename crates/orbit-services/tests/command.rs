//! `command` runtime tests using plain `sh`.

use futures::StreamExt;
use orbit_core::model::{RunState, Runtime, ServiceSpec};
use orbit_services::{LogLine, NodeSampler, ServiceManager};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "orbit-svc-test-{tag}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn spec(start: &str, stop: &str, status: &str, logs: &str) -> ServiceSpec {
    ServiceSpec {
        name: "cmd-svc".into(),
        node: "test-node".into(),
        web_ui: "http://{host}:1234".into(),
        runtime: Runtime::Command {
            start: start.into(),
            stop: stop.into(),
            status: status.into(),
            logs: logs.into(),
            update: String::new(),
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn command_lifecycle() {
    let dir = temp_dir("lifecycle");
    let marker = dir.join("marker");
    let log = dir.join("log");
    std::fs::write(
        &log,
        (1..=10).map(|i| format!("line {i}\n")).collect::<String>(),
    )
    .unwrap();
    let m = marker.display();
    let s = spec(
        &format!("touch '{m}'"),
        &format!("rm -f '{m}'"),
        &format!("test -f '{m}'"),
        &format!("tail -n {{lines}} '{}'", log.display()),
    );
    let mgr = ServiceManager::new("");

    let st = mgr.status(&s).await;
    assert_eq!(st.state, RunState::Stopped);
    assert_eq!(st.name, "cmd-svc");
    assert_eq!(st.node, "test-node");
    assert_eq!(st.runtime, "command");
    assert_eq!(st.web_ui, "http://{host}:1234");

    mgr.action(&s, "start").await.unwrap();
    assert!(marker.exists());
    assert_eq!(mgr.status(&s).await.state, RunState::Running);

    let lines: Vec<LogLine> = mgr.logs(&s, 3, false).collect().await;
    let text: Vec<&str> = lines.iter().map(|l| l.line.as_str()).collect();
    assert_eq!(text, ["line 8", "line 9", "line 10"]);
    assert!(lines
        .iter()
        .all(|l| l.service == "cmd-svc" && l.ts_unix_ms > 0));

    mgr.restart(&s).await.unwrap();
    assert!(marker.exists());

    mgr.stop(&s).await.unwrap();
    assert!(!marker.exists());
    assert_eq!(mgr.status(&s).await.state, RunState::Stopped);

    assert_eq!(mgr.update(&s).await.unwrap(), "no update command");
    assert!(mgr.action(&s, "explode").await.is_err());
    assert!(mgr.metrics(&s).await.is_none());

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn command_failures_and_defaults() {
    let mgr = ServiceManager::new("");
    let s = spec("echo nope >&2; exit 2", "true", "", "");
    let err = mgr.start(&s).await.unwrap_err().to_string();
    assert!(err.contains("nope"), "{err}");
    let st = mgr.status(&s).await;
    assert_eq!(
        (st.state, st.detail.as_str()),
        (RunState::Unknown, "no status command")
    );
    let lines: Vec<LogLine> = mgr.logs(&s, 10, false).collect().await;
    assert_eq!(lines.len(), 1);
    assert_eq!(
        (lines[0].stream.as_str(), lines[0].line.as_str()),
        ("system", "no logs command")
    );
}

#[tokio::test]
async fn background_start_returns_promptly() {
    let mgr = ServiceManager::new("");
    for start in [
        "sleep 30 >/dev/null 2>&1 &",
        "sleep 5 &",
        "nohup sleep 5 & echo started",
    ] {
        let s = spec(start, "true", "", "");
        let t = Instant::now();
        let msg = mgr.start(&s).await.unwrap();
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "{start:?} took {:?}",
            t.elapsed()
        );
        if start.contains("echo") {
            assert!(msg.contains("started"), "{msg}");
        }
    }
}

#[tokio::test]
async fn logs_follow_streams_and_stops_on_drop() {
    let dir = temp_dir("follow");
    let log = dir.join("log");
    std::fs::write(&log, "a\nb\n").unwrap();
    let s = spec(
        "true",
        "true",
        "",
        &format!("tail -n {{lines}} -f '{}'", log.display()),
    );
    let mgr = ServiceManager::new("");
    let mut stream = mgr.logs(&s, 10, true);
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.line, "a");
    let second = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.line, "b");
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(f, "c").unwrap();
    }
    let third = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(third.line, "c");
    drop(stream);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn logs_non_follow_kills_long_running_command() {
    let s = spec("true", "true", "", "echo one; echo two; sleep 30");
    let mgr = ServiceManager::new("");
    let t = Instant::now();
    let lines: Vec<LogLine> = mgr.logs(&s, 1, false).collect().await;
    assert!(t.elapsed() < Duration::from_secs(6));
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].line, "two");
}

#[test]
fn node_sampler_sanity() {
    let mut s = NodeSampler::new();
    let a = s.sample("n1");
    std::thread::sleep(Duration::from_millis(300));
    let b = s.sample("n1");
    for m in [&a, &b] {
        assert_eq!(m.node, "n1");
        assert!(m.mem_total > 0);
        assert!(m.mem_used > 0 && m.mem_used <= m.mem_total);
        assert!(m.disk_total > 0 && m.disk_used <= m.disk_total);
        assert!(m.uptime_secs > 0);
        assert!(m.ts_unix_ms > 0);
        assert!(m.cpu_pct >= 0.0 && m.cpu_pct <= 100.0);
        assert!(m.services.is_empty());
    }
    assert!(b.ts_unix_ms >= a.ts_unix_ms);
}
