//! `command` runtime: arbitrary `sh -c` commands.
//!
//! Start/stop commands frequently launch background processes (`nohup x &`). Such a
//! grandchild inherits the shell's stdout/stderr, so waiting for EOF on a pipe could
//! hang forever. Instead the shell's output goes to a temporary file, we only wait for
//! the `sh` process itself to exit, then read the file. The shell runs in its own
//! process group so services it launches are not tied to the agent's terminal.
//!
//! The `logs` command may contain `{lines}`, which is replaced with the requested line
//! count (e.g. `tail -n {lines} -F /var/log/x.log`). When not following, the command
//! is given up to 3 seconds to finish (then killed) and the last N lines are returned.

use crate::proc::{command_stream, raw_line, StreamOpts};
use crate::util::system_stream;
use crate::{LogStream, Probe};
use anyhow::{bail, Context, Result};
use orbit_core::model::RunState;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::process::Command;

/// Timeout for start/stop/update commands.
const ACTION_TIMEOUT: Duration = Duration::from_secs(60);
/// Timeout for the status command.
const STATUS_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a non-following logs command may run before being killed.
const LOGS_DEADLINE: Duration = Duration::from_secs(3);

/// Outcome of a shell command run.
pub(crate) struct ShellResult {
    pub success: bool,
    pub code: Option<i32>,
    pub output: String,
}

/// Run `sh -c <script>` with stdin closed and combined stdout/stderr captured via a
/// temp file. Waits only for the shell process, so backgrounded children never block.
pub(crate) async fn sh(script: &str, timeout: Duration) -> Result<ShellResult> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "orbit-cmd-{}-{}-{}.log",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let file =
        std::fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
    let file2 = file.try_clone()?;
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(file2))
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .context("spawning sh")?;
    let status = tokio::time::timeout(timeout, child.wait()).await;
    let output = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    match status {
        Ok(status) => {
            let status = status.context("waiting for sh")?;
            Ok(ShellResult {
                success: status.success(),
                code: status.code(),
                output: output.trim().to_string(),
            })
        }
        Err(_) => {
            let _ = child.kill().await;
            bail!(
                "command timed out after {}s: {}",
                timeout.as_secs(),
                output.trim()
            )
        }
    }
}

/// Run an action command (`start`/`stop`/`update`); non-zero exit is an error.
pub(crate) async fn run_action(what: &str, script: &str) -> Result<String> {
    if script.trim().is_empty() {
        bail!("no {what} command configured");
    }
    let r = sh(script, ACTION_TIMEOUT).await?;
    if !r.success {
        let code = r
            .code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        bail!("{what} command failed (exit {code}): {}", r.output);
    }
    Ok(if r.output.is_empty() {
        format!("{what}: ok")
    } else {
        format!("{what}: {}", last_line(&r.output))
    })
}

/// Stop (errors ignored), then start.
pub(crate) async fn restart(start: &str, stop: &str) -> Result<String> {
    if !stop.trim().is_empty() {
        if let Err(e) = run_action("stop", stop).await {
            tracing::debug!("restart: stop failed (ignored): {e:#}");
        }
    }
    let msg = run_action("start", start).await?;
    Ok(format!("restarted ({msg})"))
}

/// Exit 0 -> Running, otherwise Stopped. No command -> Unknown.
pub(crate) async fn status(script: &str) -> Probe {
    if script.trim().is_empty() {
        return Probe::new(RunState::Unknown, "no status command");
    }
    match sh(script, STATUS_TIMEOUT).await {
        Ok(r) if r.success => Probe::new(RunState::Running, last_line(&r.output)),
        Ok(r) => Probe::new(RunState::Stopped, last_line(&r.output)),
        Err(e) => Probe::new(RunState::Unknown, format!("{e:#}")),
    }
}

pub(crate) fn logs(service: String, script: &str, lines: u32, follow: bool) -> LogStream {
    if script.trim().is_empty() {
        return system_stream(&service, "no logs command");
    }
    let script = script.replace("{lines}", &lines.to_string());
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script);
    let opts = StreamOpts {
        follow,
        tail: Some(lines as usize),
        deadline: LOGS_DEADLINE,
        parse: raw_line,
    };
    command_stream(service, cmd, opts)
}

fn last_line(s: &str) -> String {
    s.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}
