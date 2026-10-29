//! `launchd` runtime: a macOS job in the per-user `gui/<uid>` domain.
//!
//! - start: `bootstrap` the plist if the job is not loaded (and a plist is known),
//!   then `kickstart`.
//! - stop: with a plist, `bootout` (so `start` can bootstrap it again and KeepAlive
//!   does not respawn it); without one, `kill SIGTERM` (the job stays loaded; a
//!   KeepAlive job may be relaunched by launchd).
//! - restart: `kickstart -k`.
//! - logs: tail the plist's `StandardOutPath` / `StandardErrorPath`.

use crate::proc::{command_stream, raw_line, run, run_ok, StreamOpts, CLI_TIMEOUT};
use crate::util::{expand_tilde, home, system_stream};
use crate::{Inner, LogStream, Probe};
use anyhow::{bail, Context, Result};
use futures::StreamExt;
use orbit_core::model::RunState;
use tokio::process::Command;

fn domain() -> String {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    format!("gui/{uid}")
}

fn target(label: &str) -> String {
    format!("{}/{label}", domain())
}

/// Plist path: the configured one, else `~/Library/LaunchAgents/<label>.plist`.
fn plist_path(label: &str, plist: &str) -> String {
    if plist.trim().is_empty() {
        home()
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"))
            .display()
            .to_string()
    } else {
        expand_tilde(plist.trim())
    }
}

/// Relevant fields of `launchctl print <target>`.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PrintInfo {
    pub state: String,
    pub pid: Option<u32>,
    pub last_exit_code: Option<i64>,
    pub path: String,
}

/// Parse top-level `key = value` lines (one tab deep) of `launchctl print` output;
/// nested blocks (endpoints, environment, ...) are ignored.
pub(crate) fn parse_print(out: &str) -> PrintInfo {
    let mut info = PrintInfo::default();
    let mut depth = 0usize;
    for line in out.lines() {
        let t = line.trim();
        if t.ends_with('{') {
            depth += 1;
            continue;
        }
        if t == "}" {
            depth = depth.saturating_sub(1);
            continue;
        }
        if depth != 1 {
            continue;
        }
        let Some((k, v)) = t.split_once(" = ") else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "state" => info.state = v.to_string(),
            "pid" => info.pid = v.parse().ok(),
            "path" => info.path = v.to_string(),
            "last exit code" => {
                let num: String = v
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '-')
                    .collect();
                info.last_exit_code = num.parse().ok();
            }
            _ => {}
        }
    }
    info
}

/// `Ok(None)` if the job is not loaded.
async fn print(label: &str) -> Result<Option<PrintInfo>> {
    let out = run("launchctl", &["print", &target(label)], CLI_TIMEOUT).await?;
    if !out.status.success() {
        return Ok(None);
    }
    Ok(Some(parse_print(&String::from_utf8_lossy(&out.stdout))))
}

pub(crate) fn probe_from_print(info: Option<&PrintInfo>) -> Probe {
    let Some(info) = info else {
        return Probe::new(RunState::Stopped, "not loaded");
    };
    if info.state == "running" {
        let detail = info
            .pid
            .map(|p| format!("running (pid {p})"))
            .unwrap_or_else(|| "running".into());
        return Probe::new(RunState::Running, detail);
    }
    match info.last_exit_code {
        Some(code) if code != 0 => Probe::new(RunState::Failed, format!("last exit code {code}")),
        _ => Probe::new(
            RunState::Stopped,
            if info.state.is_empty() {
                "not running".into()
            } else {
                info.state.clone()
            },
        ),
    }
}

pub(crate) async fn status(inner: &Inner, label: &str) -> Probe {
    match print(label).await {
        Ok(info) => {
            let mut probe = probe_from_print(info.as_ref());
            if let Some(pid) = info
                .and_then(|i| i.pid)
                .filter(|_| probe.state == RunState::Running)
            {
                if let Some(t) = crate::util::pid_start_time(&inner.sys, pid) {
                    probe.since_unix = t;
                }
            }
            probe
        }
        Err(e) => Probe::new(RunState::Unknown, format!("{e:#}")),
    }
}

/// Pid of the running job, if any.
pub(crate) async fn pid(label: &str) -> Option<u32> {
    print(label).await.ok()??.pid
}

async fn ensure_loaded(label: &str, plist: &str) -> Result<bool> {
    if print(label).await?.is_some() {
        return Ok(false);
    }
    if plist.trim().is_empty() {
        bail!(
            "{label} is not loaded in {} and no plist is configured",
            domain()
        );
    }
    let path = plist_path(label, plist);
    run_ok("launchctl", &["bootstrap", &domain(), &path], CLI_TIMEOUT)
        .await
        .with_context(|| format!("bootstrapping {path}"))?;
    Ok(true)
}

pub(crate) async fn start(label: &str, plist: &str) -> Result<String> {
    let loaded = ensure_loaded(label, plist).await?;
    run_ok("launchctl", &["kickstart", &target(label)], CLI_TIMEOUT).await?;
    Ok(if loaded {
        format!("bootstrapped and started {label}")
    } else {
        format!("started {label}")
    })
}

pub(crate) async fn stop(label: &str, plist: &str) -> Result<String> {
    if print(label).await?.is_none() {
        return Ok(format!("{label} not loaded (nothing to stop)"));
    }
    if plist.trim().is_empty() {
        run_ok(
            "launchctl",
            &["kill", "SIGTERM", &target(label)],
            CLI_TIMEOUT,
        )
        .await?;
        Ok(format!("sent SIGTERM to {label}"))
    } else {
        run_ok("launchctl", &["bootout", &target(label)], CLI_TIMEOUT).await?;
        Ok(format!("unloaded {label}"))
    }
}

pub(crate) async fn restart(label: &str, plist: &str) -> Result<String> {
    ensure_loaded(label, plist).await?;
    run_ok(
        "launchctl",
        &["kickstart", "-k", &target(label)],
        CLI_TIMEOUT,
    )
    .await?;
    Ok(format!("restarted {label}"))
}

/// `StandardOutPath` / `StandardErrorPath` from a plist (via `plutil`).
async fn log_paths(plist: &str) -> Result<Vec<String>> {
    let json = run_ok(
        "plutil",
        &["-convert", "json", "-o", "-", plist],
        CLI_TIMEOUT,
    )
    .await?;
    Ok(parse_log_paths(&json))
}

pub(crate) fn parse_log_paths(plist_json: &str) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(plist_json).unwrap_or_default();
    let mut paths: Vec<String> = Vec::new();
    for key in ["StandardOutPath", "StandardErrorPath"] {
        if let Some(p) = v
            .get(key)
            .and_then(|p| p.as_str())
            .filter(|p| !p.is_empty())
        {
            let p = expand_tilde(p);
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    paths
}

pub(crate) fn logs(
    service: String,
    label: &str,
    plist: &str,
    lines: u32,
    follow: bool,
) -> LogStream {
    let label = label.to_string();
    let plist = plist.to_string();
    futures::stream::once(async move {
        let mut path = plist_path(&label, &plist);
        if !std::path::Path::new(&path).exists() {
            // Fall back to the path launchd loaded the job from.
            if let Ok(Some(info)) = print(&label).await {
                if !info.path.is_empty() {
                    path = info.path;
                }
            }
        }
        let paths = match log_paths(&path).await {
            Ok(p) if !p.is_empty() => p,
            Ok(_) => {
                return system_stream(
                    &service,
                    format!("{path} has no StandardOutPath/StandardErrorPath; no logs"),
                )
            }
            Err(e) => return system_stream(&service, format!("cannot read plist: {e:#}")),
        };
        let mut cmd = Command::new("tail");
        cmd.arg("-q").arg("-n").arg(lines.to_string());
        if follow {
            cmd.arg("-F");
        }
        cmd.args(&paths);
        let opts = StreamOpts {
            follow,
            tail: Some(lines as usize),
            deadline: CLI_TIMEOUT,
            parse: raw_line,
        };
        command_stream(service, cmd, opts)
    })
    .flatten()
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRINT: &str = "gui/501/com.example.job = {
\tactive count = 1
\tpath = /Users/me/Library/LaunchAgents/com.example.job.plist
\ttype = LaunchAgent
\tstate = running

\tprogram = /usr/local/bin/job
\targuments = {
\t\t/usr/local/bin/job
\t\tstate = bogus
\t}

\tstdout path = /tmp/job.out
\tpid = 4242
\tlast exit code = (never exited)
\tendpoints = {
\t\t\"com.example\" = {
\t\t\tport = 1
\t\t\tstate = active
\t\t}
\t}
}
";

    #[test]
    fn print_running() {
        let info = parse_print(PRINT);
        assert_eq!(info.state, "running");
        assert_eq!(info.pid, Some(4242));
        assert_eq!(info.last_exit_code, None);
        assert_eq!(
            info.path,
            "/Users/me/Library/LaunchAgents/com.example.job.plist"
        );
        let p = probe_from_print(Some(&info));
        assert_eq!(
            (p.state, p.detail.as_str()),
            (RunState::Running, "running (pid 4242)")
        );
    }

    #[test]
    fn print_stopped_and_failed() {
        let stopped = "gui/501/x = {\n\tstate = not running\n\tlast exit code = 0\n}\n";
        let p = probe_from_print(Some(&parse_print(stopped)));
        assert_eq!(
            (p.state, p.detail.as_str()),
            (RunState::Stopped, "not running")
        );
        let failed = "gui/501/x = {\n\tstate = not running\n\tlast exit code = 78: Function not implemented\n}\n";
        let p = probe_from_print(Some(&parse_print(failed)));
        assert_eq!(
            (p.state, p.detail.as_str()),
            (RunState::Failed, "last exit code 78")
        );
        let p = probe_from_print(None);
        assert_eq!(
            (p.state, p.detail.as_str()),
            (RunState::Stopped, "not loaded")
        );
    }

    #[test]
    fn plist_paths() {
        let json =
            r#"{"Label":"x","StandardOutPath":"/tmp/x.log","StandardErrorPath":"/tmp/x.log"}"#;
        assert_eq!(parse_log_paths(json), vec!["/tmp/x.log"]);
        let json = r#"{"Label":"x","StandardOutPath":"/tmp/o","StandardErrorPath":"/tmp/e"}"#;
        assert_eq!(parse_log_paths(json), vec!["/tmp/o", "/tmp/e"]);
        assert!(parse_log_paths(r#"{"Label":"x"}"#).is_empty());
    }
}
