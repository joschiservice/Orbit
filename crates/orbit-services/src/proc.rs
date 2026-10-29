//! Child process helpers: bounded command execution and line streaming.

use crate::util::{log_line, system_stream};
use crate::{LogLine, LogStream};
use anyhow::{bail, Context, Result};
use futures::StreamExt;
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

/// Default timeout for management CLI calls (docker compose, launchctl, systemctl).
pub(crate) const CLI_TIMEOUT: Duration = Duration::from_secs(120);

/// Run `program args...` with stdin closed and output captured, bounded by `timeout`.
pub(crate) async fn run(program: &str, args: &[&str], timeout: Duration) -> Result<Output> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).kill_on_drop(true);
    let fut = cmd.output();
    match tokio::time::timeout(timeout, fut).await {
        Ok(out) => out.with_context(|| format!("running {program}")),
        Err(_) => bail!(
            "{program} {} timed out after {}s",
            args.join(" "),
            timeout.as_secs()
        ),
    }
}

/// Like [`run`] but turns a non-zero exit into an error carrying stderr/stdout.
pub(crate) async fn run_ok(program: &str, args: &[&str], timeout: Duration) -> Result<String> {
    let out = run(program, args, timeout).await?;
    if !out.status.success() {
        bail!(
            "{program} {} failed ({}): {}",
            args.join(" "),
            out.status,
            output_text(&out)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Trimmed stderr, falling back to stdout, for error messages.
pub(crate) fn output_text(out: &Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !err.is_empty() {
        return err;
    }
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A running child whose stdout/stderr lines are forwarded through a channel.
/// Dropping it kills the child's whole process group.
pub(crate) struct LineSource {
    rx: mpsc::Receiver<(&'static str, String)>,
    _guard: GroupGuard,
}

struct GroupGuard {
    _child: Child,
    pgid: Option<u32>,
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid {
            // SAFETY: plain syscall; signals the process group created for this child.
            // If the group is already gone this fails harmlessly with ESRCH.
            unsafe {
                libc::kill(-(pgid as i32), libc::SIGKILL);
            }
        }
        // `kill_on_drop` additionally kills and reaps the direct child.
    }
}

impl LineSource {
    /// Spawn `cmd` in its own process group with piped stdout/stderr.
    pub(crate) fn spawn(mut cmd: Command) -> Result<Self> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        let mut child = cmd.spawn().context("spawning log command")?;
        let (tx, rx) = mpsc::channel(1024);
        if let Some(out) = child.stdout.take() {
            tokio::spawn(forward(out, "stdout", tx.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(forward(err, "stderr", tx));
        }
        let pgid = child.id();
        Ok(LineSource {
            rx,
            _guard: GroupGuard {
                _child: child,
                pgid,
            },
        })
    }

    pub(crate) async fn next(&mut self) -> Option<(&'static str, String)> {
        self.rx.recv().await
    }
}

async fn forward<R: AsyncRead + Unpin>(
    r: R,
    stream: &'static str,
    tx: mpsc::Sender<(&'static str, String)>,
) {
    let mut lines = BufReader::new(r).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if tx.send((stream, line)).await.is_err() {
            break;
        }
    }
}

/// Parses a raw output line into `(timestamp_ms, text)`; `None` skips the line.
pub(crate) type LineParser = fn(&str) -> Option<(Option<i64>, String)>;

pub(crate) fn raw_line(line: &str) -> Option<(Option<i64>, String)> {
    Some((None, line.to_string()))
}

/// How to turn a [`LineSource`] into a [`LogStream`].
pub(crate) struct StreamOpts {
    pub follow: bool,
    /// When not following: keep only the last `tail` lines (`None` = all).
    pub tail: Option<usize>,
    /// When not following: stop collecting (and kill the child) after this long.
    pub deadline: Duration,
    pub parse: LineParser,
}

/// Spawn `cmd` and stream its output as log lines for `service`.
pub(crate) fn command_stream(service: String, cmd: Command, opts: StreamOpts) -> LogStream {
    let src = match LineSource::spawn(cmd) {
        Ok(src) => src,
        Err(e) => return system_stream(&service, format!("{e:#}")),
    };
    let parse = opts.parse;
    let to_line = move |service: &str, stream: &'static str, raw: String| -> Option<LogLine> {
        let (ts, text) = parse(&raw)?;
        Some(log_line(service, stream, ts, text))
    };

    if opts.follow {
        futures::stream::unfold((src, service), move |(mut src, service)| async move {
            loop {
                let (stream, raw) = src.next().await?;
                if let Some(line) = to_line(&service, stream, raw) {
                    return Some((line, (src, service)));
                }
            }
        })
        .boxed()
    } else {
        let collect = async move {
            let mut src = src;
            let mut out = std::collections::VecDeque::new();
            let deadline = tokio::time::sleep(opts.deadline);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    item = src.next() => match item {
                        Some((stream, raw)) => {
                            if let Some(line) = to_line(&service, stream, raw) {
                                out.push_back(line);
                                if let Some(n) = opts.tail {
                                    while out.len() > n {
                                        out.pop_front();
                                    }
                                }
                            }
                        }
                        None => break,
                    },
                    _ = &mut deadline => break,
                }
            }
            drop(src);
            futures::stream::iter(out)
        };
        futures::stream::once(collect).flatten().boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stream_collects_and_tails() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("for i in 1 2 3 4 5; do echo line$i; done; echo err >&2");
        let opts = StreamOpts {
            follow: false,
            tail: Some(10),
            deadline: Duration::from_secs(5),
            parse: raw_line,
        };
        let lines: Vec<LogLine> = command_stream("svc".into(), cmd, opts).collect().await;
        assert_eq!(lines.len(), 6);
        assert!(lines
            .iter()
            .any(|l| l.stream == "stderr" && l.line == "err"));
        assert!(lines.iter().all(|l| l.service == "svc"));
    }

    #[tokio::test]
    async fn stream_deadline_kills() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("echo a; echo b; sleep 30");
        let opts = StreamOpts {
            follow: false,
            tail: Some(1),
            deadline: Duration::from_millis(500),
            parse: raw_line,
        };
        let start = std::time::Instant::now();
        let lines: Vec<LogLine> = command_stream("svc".into(), cmd, opts).collect().await;
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].line, "b");
    }

    #[tokio::test]
    async fn run_ok_reports_stderr() {
        let err = run_ok("sh", &["-c", "echo boom >&2; exit 3"], CLI_TIMEOUT)
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("boom"));
    }
}
