//! Small shared helpers: path expansion, timestamps, log line construction, rates.

use crate::{LogLine, LogStream, ServiceMetrics};
use futures::StreamExt;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

/// Expand a leading `~` or `~/` to the current user's home directory.
pub fn expand_tilde(path: &str) -> String {
    if path == "~" || path.starts_with("~/") {
        if let Some(home) = dirs::home_dir() {
            return format!("{}{}", home.display(), &path[1..]);
        }
    }
    path.to_string()
}

pub(crate) fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Parse an RFC3339 timestamp (`2024-01-02T03:04:05.123456789Z`) to unix ms.
pub(crate) fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s.trim())
        .ok()
        .map(|t| t.timestamp_millis())
}

/// Parse an RFC3339 timestamp to unix seconds; Docker's zero time maps to `None`.
pub(crate) fn parse_rfc3339_secs(s: &str) -> Option<i64> {
    let ms = parse_rfc3339_ms(s)?;
    (ms > 0).then_some(ms / 1000)
}

/// Split a leading RFC3339 timestamp off a log line: `"<ts> <text>"` -> `(Some(ms), text)`.
/// Lines without a parseable timestamp are returned unchanged.
pub(crate) fn split_leading_ts(line: &str) -> (Option<i64>, &str) {
    if let Some((head, rest)) = line.split_once(' ') {
        if let Some(ms) = parse_rfc3339_ms(head) {
            return (Some(ms), rest);
        }
    } else if let Some(ms) = parse_rfc3339_ms(line) {
        return (Some(ms), "");
    }
    (None, line)
}

pub(crate) fn log_line(
    service: &str,
    stream: &str,
    ts: Option<i64>,
    line: impl Into<String>,
) -> LogLine {
    LogLine {
        service: service.to_string(),
        ts_unix_ms: ts.unwrap_or_else(now_ms),
        stream: stream.to_string(),
        line: line.into(),
    }
}

/// A log stream consisting of a single `system` line.
pub(crate) fn system_stream(service: &str, msg: impl Into<String>) -> LogStream {
    futures::stream::iter([log_line(service, "system", None, msg)]).boxed()
}

/// Computes per-key byte rates from cumulative counters.
#[derive(Default)]
pub(crate) struct RateTracker {
    prev: HashMap<String, (Instant, u64, u64)>,
}

impl RateTracker {
    /// Record cumulative `(rx, tx)` for `key`; returns bytes/second since the previous
    /// call for that key (0 on the first call or after a counter reset).
    pub(crate) fn rate(&mut self, key: &str, rx: u64, tx: u64) -> (u64, u64) {
        let now = Instant::now();
        let out = match self.prev.get(key) {
            Some(&(t, prx, ptx)) => {
                let secs = now.duration_since(t).as_secs_f64();
                if secs > 0.0 && rx >= prx && tx >= ptx {
                    (
                        ((rx - prx) as f64 / secs) as u64,
                        ((tx - ptx) as f64 / secs) as u64,
                    )
                } else {
                    (0, 0)
                }
            }
            None => (0, 0),
        };
        self.prev.insert(key.to_string(), (now, rx, tx));
        out
    }
}

/// CPU/memory of a single process via sysinfo. `mem_override` replaces the process
/// RSS (e.g. systemd's cgroup `MemoryCurrent`). CPU usage needs two refreshes, so the
/// first sample for a pid reports 0%.
pub(crate) fn pid_metrics(
    sys: &std::sync::Mutex<sysinfo::System>,
    pid: u32,
    mem_override: Option<u64>,
) -> Option<ServiceMetrics> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate};
    let mut sys = sys.lock().ok()?;
    let pid = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_cpu().with_memory(),
    );
    let p = sys.process(pid)?;
    Some(ServiceMetrics {
        name: String::new(),
        cpu_pct: p.cpu_usage() as f64,
        mem_bytes: mem_override.unwrap_or_else(|| p.memory()),
        net_rx_bps: 0,
        net_tx_bps: 0,
    })
}

/// Start time (unix seconds) of a process, if it exists.
pub(crate) fn pid_start_time(sys: &std::sync::Mutex<sysinfo::System>, pid: u32) -> Option<i64> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate};
    let mut sys = sys.lock().ok()?;
    let pid = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    sys.process(pid)
        .map(|p| p.start_time() as i64)
        .filter(|t| *t > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde() {
        let home = home().display().to_string();
        assert_eq!(expand_tilde("~/x/y"), format!("{home}/x/y"));
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("/abs/~/x"), "/abs/~/x");
        assert_eq!(expand_tilde("~other/x"), "~other/x");
    }

    #[test]
    fn leading_ts() {
        let (ts, rest) = split_leading_ts("2024-01-02T03:04:05.123456789Z hello world");
        assert_eq!(ts, Some(1704164645123));
        assert_eq!(rest, "hello world");
        let (ts, rest) = split_leading_ts("no timestamp here");
        assert_eq!(ts, None);
        assert_eq!(rest, "no timestamp here");
        assert_eq!(parse_rfc3339_secs("0001-01-01T00:00:00Z"), None);
    }

    #[test]
    fn rates() {
        let mut t = RateTracker::default();
        assert_eq!(t.rate("a", 100, 100), (0, 0));
        std::thread::sleep(std::time::Duration::from_millis(50));
        let (rx, tx) = t.rate("a", 1100, 100);
        assert!(rx > 0);
        assert_eq!(tx, 0);
    }
}
