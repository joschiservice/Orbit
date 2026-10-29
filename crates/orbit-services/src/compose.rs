//! `compose` runtime: shells out to `docker compose -p <project> -f <file> ...`.

use crate::docker::{DockerConn, RawStats};
use crate::proc::{command_stream, run, run_ok, StreamOpts, CLI_TIMEOUT};
use crate::util::{expand_tilde, split_leading_ts};
use crate::{LogStream, Probe};
use anyhow::{bail, Result};
use orbit_core::model::RunState;
use serde::Deserialize;
use std::time::Duration;
use tokio::process::Command;

/// `up`/`pull` may download images, so allow them much longer.
const PULL_TIMEOUT: Duration = Duration::from_secs(900);

/// One container row of `docker compose ps --format json`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct PsEntry {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Service")]
    pub service: String,
    #[serde(rename = "State")]
    pub state: String,
    #[serde(rename = "Status")]
    pub status: String,
    #[serde(rename = "ExitCode")]
    pub exit_code: i64,
    #[serde(rename = "Health")]
    pub health: String,
}

/// `["compose", "-p", project, "-f", file]` (each part omitted when empty).
fn base_args(file: &str, project: &str) -> Vec<String> {
    let mut args = vec!["compose".to_string()];
    if !project.trim().is_empty() {
        args.extend(["-p".into(), project.trim().to_string()]);
    }
    if !file.trim().is_empty() {
        args.extend(["-f".into(), expand_tilde(file.trim())]);
    }
    args
}

async fn compose(file: &str, project: &str, extra: &[&str], timeout: Duration) -> Result<String> {
    let mut args = base_args(file, project);
    args.extend(extra.iter().map(|s| s.to_string()));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_ok("docker", &refs, timeout).await
}

pub(crate) async fn start(file: &str, project: &str) -> Result<String> {
    compose(file, project, &["up", "-d"], PULL_TIMEOUT).await?;
    Ok("compose up -d: ok".into())
}

pub(crate) async fn stop(file: &str, project: &str) -> Result<String> {
    compose(file, project, &["stop"], CLI_TIMEOUT).await?;
    Ok("compose stop: ok".into())
}

pub(crate) async fn restart(file: &str, project: &str) -> Result<String> {
    // `restart` does nothing for containers that do not exist yet; `up -d` first.
    compose(file, project, &["up", "-d"], PULL_TIMEOUT).await?;
    compose(file, project, &["restart"], CLI_TIMEOUT).await?;
    Ok("compose restart: ok".into())
}

pub(crate) async fn update(file: &str, project: &str) -> Result<String> {
    compose(file, project, &["pull"], PULL_TIMEOUT).await?;
    let out = run_with_stderr(file, project, &["up", "-d"], PULL_TIMEOUT).await?;
    let recreated = out
        .lines()
        .any(|l| l.contains("Recreate") || l.contains("Recreated"));
    Ok(if recreated {
        "compose pull + up -d: updated (containers recreated)".into()
    } else {
        "compose pull + up -d: already up to date".into()
    })
}

/// Like [`compose`] but returns stdout+stderr (compose reports progress on stderr).
async fn run_with_stderr(
    file: &str,
    project: &str,
    extra: &[&str],
    timeout: Duration,
) -> Result<String> {
    let mut args = base_args(file, project);
    args.extend(extra.iter().map(|s| s.to_string()));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run("docker", &refs, timeout).await?;
    if !out.status.success() {
        bail!(
            "docker {} failed ({}): {}",
            refs.join(" "),
            out.status,
            crate::proc::output_text(&out)
        );
    }
    Ok(format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    ))
}

async fn ps(file: &str, project: &str) -> Result<Vec<PsEntry>> {
    let out = compose(
        file,
        project,
        &["ps", "-a", "--format", "json"],
        CLI_TIMEOUT,
    )
    .await?;
    parse_ps(&out)
}

/// Parse `compose ps --format json`: a JSON array (older compose) or one object per
/// line (newer compose).
pub(crate) fn parse_ps(out: &str) -> Result<Vec<PsEntry>> {
    let t = out.trim();
    if t.is_empty() {
        return Ok(Vec::new());
    }
    if t.starts_with('[') {
        return Ok(serde_json::from_str(t)?);
    }
    t.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| Ok(serde_json::from_str::<PsEntry>(l)?))
        .collect()
}

/// Containers relevant for status/metrics: those of `main`, or all if `main` is empty.
fn focus<'a>(entries: &'a [PsEntry], main: &str) -> Vec<&'a PsEntry> {
    entries
        .iter()
        .filter(|e| main.is_empty() || e.service == main)
        .collect()
}

/// Derive the run state from ps rows.
pub(crate) fn probe_from_ps(entries: &[PsEntry], main: &str) -> Probe {
    let rows = focus(entries, main);
    if rows.is_empty() {
        let what = if main.is_empty() {
            "no containers".to_string()
        } else {
            format!("no container for {main}")
        };
        return Probe::new(RunState::Stopped, what);
    }
    let running = rows.iter().filter(|e| e.state == "running").count();
    if running > 0 {
        if rows
            .iter()
            .any(|e| e.state == "running" && e.health == "starting")
        {
            return Probe::new(RunState::Starting, "health: starting");
        }
        let detail = if rows.len() == 1 {
            rows[0].status.clone()
        } else {
            format!("{running}/{} running", rows.len())
        };
        return Probe::new(RunState::Running, detail);
    }
    if rows.iter().any(|e| e.state == "restarting") {
        return Probe::new(RunState::Starting, "restarting");
    }
    if let Some(e) = rows
        .iter()
        .find(|e| e.state == "exited" && e.exit_code != 0)
    {
        return Probe::new(
            RunState::Failed,
            format!("{} exited (code {})", e.service, e.exit_code),
        );
    }
    Probe::new(RunState::Stopped, rows[0].status.clone())
}

pub(crate) async fn status(docker: &DockerConn, file: &str, project: &str, main: &str) -> Probe {
    let entries = match ps(file, project).await {
        Ok(e) => e,
        Err(e) => return Probe::new(RunState::Unknown, format!("{e:#}")),
    };
    let probe = probe_from_ps(&entries, main);
    if probe.state == RunState::Running {
        if let Some(e) = focus(&entries, main)
            .into_iter()
            .find(|e| e.state == "running")
        {
            if let Some(since) = docker.started_at(&e.name).await {
                return probe.since(since);
            }
        }
    }
    probe
}

/// Summed stats over the running containers of the project (or `main` only).
pub(crate) async fn stats(
    docker: &DockerConn,
    file: &str,
    project: &str,
    main: &str,
) -> Option<RawStats> {
    let entries = ps(file, project).await.ok()?;
    let names: Vec<String> = focus(&entries, main)
        .into_iter()
        .filter(|e| e.state == "running")
        .map(|e| e.name.clone())
        .collect();
    if names.is_empty() {
        return None;
    }
    let all = futures::future::join_all(names.iter().map(|n| docker.stats(n))).await;
    let mut sum = RawStats::default();
    let mut any = false;
    for s in all.into_iter().flatten() {
        any = true;
        sum.cpu_pct += s.cpu_pct;
        sum.mem_bytes += s.mem_bytes;
        sum.net_rx += s.net_rx;
        sum.net_tx += s.net_tx;
    }
    any.then_some(sum)
}

/// Parse a `compose logs --no-color --timestamps` line: `svc-1  | 2024-...Z text`.
/// The prefix is stripped; when `keep_service` the container name is kept as `[svc-1] `.
pub(crate) fn parse_log_line(line: &str, keep_service: bool) -> (Option<i64>, String) {
    let (prefix, rest) = match line.split_once(" | ").or_else(|| line.split_once("| ")) {
        Some((p, r)) if !p.trim().is_empty() && !p.trim().contains(' ') => (Some(p.trim()), r),
        _ => (None, line),
    };
    let (ts, text) = split_leading_ts(rest);
    match prefix {
        Some(p) if keep_service => (ts, format!("[{p}] {text}")),
        _ => (ts, text.to_string()),
    }
}

fn parse_focused(line: &str) -> Option<(Option<i64>, String)> {
    Some(parse_log_line(line, false))
}

fn parse_all(line: &str) -> Option<(Option<i64>, String)> {
    Some(parse_log_line(line, true))
}

pub(crate) fn logs(
    service: String,
    file: &str,
    project: &str,
    main: &str,
    lines: u32,
    follow: bool,
) -> LogStream {
    let mut args = base_args(file, project);
    args.extend(["logs", "--no-color", "--timestamps", "--tail"].map(String::from));
    args.push(lines.to_string());
    if follow {
        args.push("-f".into());
    }
    if !main.is_empty() {
        args.push(main.to_string());
    }
    let mut cmd = Command::new("docker");
    cmd.args(&args);
    let opts = StreamOpts {
        follow,
        // `--tail` is per container; cap the merged output too.
        tail: Some(lines as usize),
        deadline: CLI_TIMEOUT,
        parse: if main.is_empty() {
            parse_all
        } else {
            parse_focused
        },
    };
    command_stream(service, cmd, opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NDJSON: &str = r#"{"Command":"\"/docker-entrypoint.…\"","CreatedAt":"2024-05-01 10:00:00 +0200 CEST","ExitCode":0,"Health":"","ID":"abc","Image":"nginx:alpine","Name":"proj-web-1","Project":"proj","Service":"web","State":"running","Status":"Up 5 minutes"}
{"Command":"\"redis\"","ExitCode":1,"Health":"","ID":"def","Image":"redis","Name":"proj-cache-1","Project":"proj","Service":"cache","State":"exited","Status":"Exited (1) 2 minutes ago"}
"#;

    const ARRAY: &str = r#"[{"ID":"abc","Name":"proj-web-1","Service":"web","State":"running","Status":"Up 5 minutes","ExitCode":0,"Health":"healthy","Publishers":[]}]"#;

    #[test]
    fn ps_ndjson() {
        let e = parse_ps(NDJSON).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].service, "web");
        assert_eq!(e[1].exit_code, 1);
        assert_eq!(probe_from_ps(&e, "web").state, RunState::Running);
        assert_eq!(probe_from_ps(&e, "web").detail, "Up 5 minutes");
        let p = probe_from_ps(&e, "cache");
        assert_eq!(p.state, RunState::Failed);
        assert_eq!(p.detail, "cache exited (code 1)");
        let all = probe_from_ps(&e, "");
        assert_eq!(all.state, RunState::Running);
        assert_eq!(all.detail, "1/2 running");
        assert_eq!(probe_from_ps(&e, "missing").state, RunState::Stopped);
    }

    #[test]
    fn ps_array_and_empty() {
        let e = parse_ps(ARRAY).unwrap();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].name, "proj-web-1");
        assert_eq!(probe_from_ps(&e, "").state, RunState::Running);
        assert!(parse_ps("").unwrap().is_empty());
        assert!(parse_ps("[]").unwrap().is_empty());
        let p = probe_from_ps(&[], "");
        assert_eq!(
            (p.state, p.detail.as_str()),
            (RunState::Stopped, "no containers")
        );
    }

    #[test]
    fn log_lines() {
        let (ts, text) = parse_log_line(
            "web-1  | 2024-01-02T03:04:05.000000000Z hello | world",
            false,
        );
        assert_eq!(ts, Some(1704164645000));
        assert_eq!(text, "hello | world");
        let (_, text) = parse_log_line("web-1  | 2024-01-02T03:04:05Z hello", true);
        assert_eq!(text, "[web-1] hello");
        let (ts, text) = parse_log_line("plain line", false);
        assert_eq!((ts, text.as_str()), (None, "plain line"));
    }

    #[test]
    fn args() {
        assert_eq!(base_args("/x/c.yml", ""), vec!["compose", "-f", "/x/c.yml"]);
        assert_eq!(
            base_args("/x/c.yml", "p"),
            vec!["compose", "-p", "p", "-f", "/x/c.yml"]
        );
    }
}
