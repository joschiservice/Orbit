//! `systemd` runtime: `systemctl [--user]` and `journalctl [--user]`.

use crate::proc::{command_stream, raw_line, run_ok, StreamOpts, CLI_TIMEOUT};
use crate::{LogStream, Probe, ServiceMetrics};
use anyhow::Result;
use orbit_core::model::RunState;
use std::collections::HashMap;
use tokio::process::Command;

fn scope(user: bool) -> Vec<&'static str> {
    if user {
        vec!["--user"]
    } else {
        Vec::new()
    }
}

/// `systemctl [--user] <verb> <unit>`.
pub(crate) async fn systemctl(unit: &str, user: bool, verb: &str) -> Result<String> {
    let mut args = scope(user);
    args.extend([verb, unit]);
    run_ok("systemctl", &args, CLI_TIMEOUT).await?;
    Ok(format!("systemctl {verb} {unit}: ok"))
}

const PROPS: &str =
    "ActiveState,SubState,ActiveEnterTimestamp,MainPID,Result,MemoryCurrent,LoadState";

async fn show(unit: &str, user: bool) -> Result<HashMap<String, String>> {
    let mut args = scope(user);
    args.extend(["show", unit, "-p", PROPS]);
    Ok(parse_show(&run_ok("systemctl", &args, CLI_TIMEOUT).await?))
}

/// Parse `systemctl show` `Key=Value` output.
pub(crate) fn parse_show(out: &str) -> HashMap<String, String> {
    out.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

/// Parse systemd's timestamp format (`Tue 2024-01-02 03:04:05 UTC`, or `@<unix>`).
/// Non-UTC zone abbreviations are interpreted as local time.
pub(crate) fn parse_systemd_ts(s: &str) -> Option<i64> {
    use chrono::{Local, NaiveDateTime, TimeZone};
    let s = s.trim();
    if let Some(n) = s.strip_prefix('@') {
        return n.parse().ok();
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    // [weekday] date time [tz]
    let (date, time, tz) = match parts.as_slice() {
        [_, d, t, tz] => (*d, *t, *tz),
        [_, d, t] => (*d, *t, ""),
        _ => return None,
    };
    let naive =
        NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y-%m-%d %H:%M:%S").ok()?;
    let secs = if tz == "UTC" || tz == "GMT" {
        naive.and_utc().timestamp()
    } else {
        Local.from_local_datetime(&naive).earliest()?.timestamp()
    };
    Some(secs)
}

pub(crate) fn probe_from_show(props: &HashMap<String, String>) -> Probe {
    let get = |k: &str| props.get(k).map(String::as_str).unwrap_or("");
    if get("LoadState") == "not-found" {
        return Probe::new(RunState::Stopped, "unit not found");
    }
    let sub = get("SubState");
    let state = match get("ActiveState") {
        "active" | "reloading" => RunState::Running,
        "activating" => RunState::Starting,
        "failed" => RunState::Failed,
        "inactive" | "deactivating" => RunState::Stopped,
        _ => RunState::Unknown,
    };
    let mut detail = format!("{} ({sub})", get("ActiveState"));
    if state == RunState::Failed && !get("Result").is_empty() {
        detail = format!("failed ({})", get("Result"));
    }
    let mut probe = Probe::new(state, detail);
    if matches!(state, RunState::Running | RunState::Starting) {
        if let Some(t) = parse_systemd_ts(get("ActiveEnterTimestamp")) {
            probe.since_unix = t;
        }
    }
    probe
}

pub(crate) async fn status(unit: &str, user: bool) -> Probe {
    match show(unit, user).await {
        Ok(p) => probe_from_show(&p),
        Err(e) => Probe::new(RunState::Unknown, format!("{e:#}")),
    }
}

/// MainPID cpu via sysinfo, memory from the unit's cgroup (`MemoryCurrent`).
pub(crate) async fn metrics(
    sys: &std::sync::Mutex<sysinfo::System>,
    unit: &str,
    user: bool,
) -> Option<ServiceMetrics> {
    let props = show(unit, user).await.ok()?;
    if props.get("ActiveState").map(String::as_str) != Some("active") {
        return None;
    }
    let mem: Option<u64> = props.get("MemoryCurrent").and_then(|v| v.parse().ok());
    let pid: u32 = props
        .get("MainPID")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if pid > 0 {
        if let Some(m) = crate::util::pid_metrics(sys, pid, mem) {
            return Some(m);
        }
    }
    mem.map(|mem_bytes| ServiceMetrics {
        mem_bytes,
        ..Default::default()
    })
}

pub(crate) fn logs(service: String, unit: &str, user: bool, lines: u32, follow: bool) -> LogStream {
    let mut cmd = Command::new("journalctl");
    cmd.args(scope(user)).args([
        "-u",
        unit,
        "-n",
        &lines.to_string(),
        "-o",
        "short-iso",
        "--no-pager",
    ]);
    if follow {
        cmd.arg("-f");
    }
    let opts = StreamOpts {
        follow,
        tail: Some(lines as usize),
        deadline: CLI_TIMEOUT,
        parse: parse_journal_line,
    };
    command_stream(service, cmd, opts)
}

/// `short-iso` lines look like `2024-01-02T03:04:05+0000 host unit[pid]: text`.
/// The timestamp is parsed and the rest of the line kept as is.
fn parse_journal_line(line: &str) -> Option<(Option<i64>, String)> {
    if line.starts_with("-- ") {
        // "-- No entries --", "-- Boot ... --" markers.
        return raw_line(line);
    }
    let (head, rest) = line.split_once(' ').unwrap_or((line, ""));
    let ts = chrono::DateTime::parse_from_str(head, "%Y-%m-%dT%H:%M:%S%z")
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(head))
        .ok()
        .map(|t| t.timestamp_millis());
    match ts {
        Some(ts) => Some((Some(ts), rest.to_string())),
        None => raw_line(line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_active() {
        let out = "ActiveState=active\nSubState=running\nActiveEnterTimestamp=Tue 2024-01-02 03:04:05 UTC\nMainPID=123\nResult=success\nMemoryCurrent=1048576\nLoadState=loaded\n";
        let props = parse_show(out);
        assert_eq!(props["MainPID"], "123");
        let p = probe_from_show(&props);
        assert_eq!(p.state, RunState::Running);
        assert_eq!(p.detail, "active (running)");
        assert_eq!(p.since_unix, 1704164645);
    }

    #[test]
    fn show_other_states() {
        let p = probe_from_show(&parse_show(
            "ActiveState=failed\nSubState=failed\nResult=exit-code\n",
        ));
        assert_eq!(
            (p.state, p.detail.as_str()),
            (RunState::Failed, "failed (exit-code)")
        );
        let p = probe_from_show(&parse_show("ActiveState=activating\nSubState=start\n"));
        assert_eq!(p.state, RunState::Starting);
        let p = probe_from_show(&parse_show(
            "ActiveState=inactive\nSubState=dead\nActiveEnterTimestamp=\n",
        ));
        assert_eq!((p.state, p.since_unix), (RunState::Stopped, 0));
        let p = probe_from_show(&parse_show("LoadState=not-found\nActiveState=inactive\n"));
        assert_eq!(
            (p.state, p.detail.as_str()),
            (RunState::Stopped, "unit not found")
        );
    }

    #[test]
    fn timestamps() {
        assert_eq!(parse_systemd_ts("@1700000000"), Some(1700000000));
        assert_eq!(parse_systemd_ts("n/a"), None);
        assert_eq!(parse_systemd_ts(""), None);
        let (ts, text) = parse_journal_line("2024-01-02T03:04:05+0000 host app[1]: hi").unwrap();
        assert_eq!(ts, Some(1704164645000));
        assert_eq!(text, "host app[1]: hi");
    }
}
