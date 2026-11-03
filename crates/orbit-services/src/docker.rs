//! `docker` runtime: a single container managed through the Docker Engine API.

use crate::util::{
    expand_tilde, home, log_line, parse_rfc3339_secs, split_leading_ts, system_stream,
};
use crate::{LogLine, LogStream, Probe};
use anyhow::{anyhow, bail, Context, Result};
use bollard::container::{
    Config, CreateContainerOptions, InspectContainerOptions, LogOutput, LogsOptions,
    RemoveContainerOptions, RestartContainerOptions, StartContainerOptions, StatsOptions,
    StopContainerOptions,
};
use bollard::errors::Error as BollardError;
use bollard::image::CreateImageOptions;
use bollard::models::{
    ContainerInspectResponse, ContainerStateStatusEnum, HostConfig, PortBinding, RestartPolicy,
    RestartPolicyNameEnum,
};
use bollard::{Docker, API_DEFAULT_VERSION};
use futures::StreamExt;
use orbit_core::model::{RunState, Runtime};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

/// Read/write timeout for API calls (image pulls can be slow).
const API_TIMEOUT_SECS: u64 = 300;
/// Grace period for `stop`/`restart`.
const STOP_TIMEOUT_SECS: i64 = 10;

/// Raw resource usage of one or more containers (network counters are cumulative).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RawStats {
    pub cpu_pct: f64,
    pub mem_bytes: u64,
    pub net_rx: u64,
    pub net_tx: u64,
}

/// Lazily connected Docker client. Connection failures are retried on next use.
pub(crate) struct DockerConn {
    host: String,
    client: Mutex<Option<Docker>>,
}

impl DockerConn {
    pub(crate) fn new(host: &str) -> Self {
        DockerConn {
            host: host.trim().to_string(),
            client: Mutex::new(None),
        }
    }

    /// The connected client, connecting on first use.
    pub(crate) fn client(&self) -> Result<Docker> {
        let mut guard = self
            .client
            .lock()
            .map_err(|_| anyhow!("docker client lock poisoned"))?;
        if let Some(d) = guard.as_ref() {
            return Ok(d.clone());
        }
        let d = connect(&self.host)?;
        *guard = Some(d.clone());
        Ok(d)
    }

    /// Forget the cached client after a transport error so the next call re-resolves
    /// the socket (e.g. Docker Desktop/OrbStack restarted).
    fn note_error(&self, e: &BollardError) {
        if !matches!(e, BollardError::DockerResponseServerError { .. }) {
            if let Ok(mut g) = self.client.lock() {
                *g = None;
            }
        }
    }

    async fn inspect(&self, container: &str) -> Result<Option<ContainerInspectResponse>> {
        let d = self.client()?;
        match d
            .inspect_container(container, None::<InspectContainerOptions>)
            .await
        {
            Ok(r) => Ok(Some(r)),
            Err(e) if is_status(&e, 404) => Ok(None),
            Err(e) => {
                self.note_error(&e);
                Err(anyhow!("docker unreachable: {e}"))
            }
        }
    }

    pub(crate) async fn status(&self, container: &str) -> Probe {
        match self.inspect(container).await {
            Ok(Some(info)) => probe_from_inspect(&info),
            Ok(None) => Probe::new(RunState::Stopped, "container not found"),
            Err(e) => Probe::new(RunState::Unknown, format!("{e:#}")),
        }
    }

    pub(crate) async fn start(&self, rt: &Runtime) -> Result<String> {
        let Runtime::Docker {
            container, image, ..
        } = rt
        else {
            bail!("not a docker runtime")
        };
        let d = self.client()?;
        let created = match self.inspect(container).await? {
            Some(info) if is_running(&info) => return Ok(format!("{container} already running")),
            Some(_) => false,
            None => {
                if image.trim().is_empty() {
                    bail!("container {container} does not exist and no image is configured");
                }
                self.pull(image).await?;
                self.create(rt, image).await?;
                true
            }
        };
        d.start_container(container, None::<StartContainerOptions<String>>)
            .await
            .map_err(|e| self.err(e, "start"))?;
        Ok(if created {
            format!("created and started {container}")
        } else {
            format!("started {container}")
        })
    }

    pub(crate) async fn stop(&self, container: &str) -> Result<String> {
        let d = self.client()?;
        match d
            .stop_container(
                container,
                Some(StopContainerOptions {
                    t: STOP_TIMEOUT_SECS,
                }),
            )
            .await
        {
            Ok(()) => Ok(format!("stopped {container}")),
            Err(e) if is_status(&e, 304) => Ok(format!("{container} already stopped")),
            Err(e) if is_status(&e, 404) => Ok(format!("{container} not found (nothing to stop)")),
            Err(e) => Err(self.err(e, "stop")),
        }
    }

    pub(crate) async fn restart(&self, rt: &Runtime) -> Result<String> {
        let Runtime::Docker { container, .. } = rt else {
            bail!("not a docker runtime")
        };
        if self.inspect(container).await?.is_none() {
            return self.start(rt).await;
        }
        let d = self.client()?;
        d.restart_container(
            container,
            Some(RestartContainerOptions {
                t: STOP_TIMEOUT_SECS as isize,
            }),
        )
        .await
        .map_err(|e| self.err(e, "restart"))?;
        Ok(format!("restarted {container}"))
    }

    /// Pull the image and recreate the container if the image changed.
    pub(crate) async fn update(&self, rt: &Runtime) -> Result<String> {
        let Runtime::Docker {
            container, image, ..
        } = rt
        else {
            bail!("not a docker runtime")
        };
        let existing = self.inspect(container).await?;
        let image_ref = if !image.trim().is_empty() {
            image.clone()
        } else {
            existing
                .as_ref()
                .and_then(|i| i.config.as_ref())
                .and_then(|c| c.image.clone())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "no image configured for {container} and no existing container to update"
                    )
                })?
        };
        self.pull(&image_ref).await?;
        let d = self.client()?;
        let new_id = d
            .inspect_image(&image_ref)
            .await
            .map_err(|e| self.err(e, "inspect image"))?
            .id;

        let Some(info) = existing else {
            self.create(rt, &image_ref).await?;
            d.start_container(container, None::<StartContainerOptions<String>>)
                .await
                .map_err(|e| self.err(e, "start"))?;
            return Ok(format!(
                "pulled {image_ref}; created and started {container}"
            ));
        };
        if new_id.is_some() && info.image == new_id {
            return Ok(format!("{container} already up to date ({image_ref})"));
        }
        let was_running = is_running(&info);
        if was_running {
            self.stop(container).await?;
        }
        d.remove_container(
            container,
            Some(RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await
        .map_err(|e| self.err(e, "remove"))?;
        self.create(rt, &image_ref).await?;
        if was_running {
            d.start_container(container, None::<StartContainerOptions<String>>)
                .await
                .map_err(|e| self.err(e, "start"))?;
        }
        Ok(format!(
            "updated {container} to latest {image_ref}{}",
            if was_running {
                " and restarted it"
            } else {
                " (left stopped)"
            }
        ))
    }

    /// Engine version (also checks the daemon is reachable).
    pub(crate) async fn version(&self) -> Result<String> {
        let d = self.client()?;
        let v = d
            .version()
            .await
            .map_err(|e| self.err(e, "docker version"))?;
        Ok(v.version.unwrap_or_default())
    }

    /// Pull `image`, calling `progress(done, total)` with bytes summed over its layers
    /// (`total` grows as layers are announced).
    pub(crate) async fn pull_progress(
        &self,
        image: &str,
        progress: &mut (dyn FnMut(u64, u64) + Send),
    ) -> Result<()> {
        let d = self.client()?;
        let (from_image, tag) = split_image_ref(image);
        let opts = CreateImageOptions {
            from_image,
            tag,
            ..Default::default()
        };
        let mut layers: HashMap<String, (u64, u64)> = HashMap::new();
        let mut s = d.create_image(Some(opts), None, None);
        while let Some(item) = s.next().await {
            let info = item.map_err(|e| self.err(e, &format!("pull {image}")))?;
            if let Some(err) = info.error {
                bail!("pull {image}: {err}");
            }
            let (Some(id), Some(detail)) = (info.id, info.progress_detail) else {
                continue;
            };
            let status = info.status.unwrap_or_default();
            let entry = layers.entry(id).or_default();
            if let (Some(cur), Some(total)) = (detail.current, detail.total) {
                if status.starts_with("Downloading") && total > 0 {
                    *entry = (cur.max(0) as u64, total as u64);
                }
            }
            if status.starts_with("Download complete")
                || status.starts_with("Pull complete")
                || status.starts_with("Already exists")
            {
                entry.0 = entry.1;
            }
            let (done, total) = layers.values().fold((0, 0), |a, (d, t)| (a.0 + d, a.1 + t));
            progress(done, total);
        }
        Ok(())
    }

    async fn pull(&self, image: &str) -> Result<()> {
        let d = self.client()?;
        let (from_image, tag) = split_image_ref(image);
        let opts = CreateImageOptions {
            from_image,
            tag,
            ..Default::default()
        };
        let mut s = d.create_image(Some(opts), None, None);
        while let Some(item) = s.next().await {
            let info = item.map_err(|e| self.err(e, &format!("pull {image}")))?;
            if let Some(err) = info.error {
                bail!("pull {image}: {err}");
            }
        }
        Ok(())
    }

    async fn create(&self, rt: &Runtime, image: &str) -> Result<()> {
        let Runtime::Docker {
            container,
            ports,
            env,
            volumes,
            ..
        } = rt
        else {
            bail!("not a docker runtime")
        };
        let d = self.client()?;
        let config = container_config(image, ports, env, volumes)?;
        d.create_container(
            Some(CreateContainerOptions {
                name: container.clone(),
                platform: None,
            }),
            config,
        )
        .await
        .map_err(|e| self.err(e, "create"))?;
        Ok(())
    }

    pub(crate) fn logs(
        &self,
        service: String,
        container: &str,
        lines: u32,
        follow: bool,
    ) -> LogStream {
        let d = match self.client() {
            Ok(d) => d,
            Err(e) => return system_stream(&service, format!("{e:#}")),
        };
        let opts = LogsOptions::<String> {
            follow,
            stdout: true,
            stderr: true,
            timestamps: true,
            tail: lines.to_string(),
            ..Default::default()
        };
        d.logs(container, Some(opts))
            .flat_map(move |item| {
                let lines: Vec<LogLine> = match item {
                    Ok(out) => {
                        let (stream, bytes) = match out {
                            LogOutput::StdErr { message } => ("stderr", message),
                            LogOutput::StdOut { message } | LogOutput::Console { message } => {
                                ("stdout", message)
                            }
                            LogOutput::StdIn { message } => ("stdin", message),
                        };
                        String::from_utf8_lossy(&bytes)
                            .lines()
                            .map(|raw| {
                                let (ts, text) = split_leading_ts(raw);
                                log_line(&service, stream, ts, text)
                            })
                            .collect()
                    }
                    Err(e) => vec![log_line(
                        &service,
                        "system",
                        None,
                        format!("docker logs: {e}"),
                    )],
                };
                futures::stream::iter(lines)
            })
            .boxed()
    }

    /// One-shot stats for a running container; `None` if missing, stopped or unreachable.
    pub(crate) async fn stats(&self, container: &str) -> Option<RawStats> {
        let info = self.inspect(container).await.ok()??;
        if !is_running(&info) {
            return None;
        }
        let d = self.client().ok()?;
        let mut s = d.stats(
            container,
            Some(StatsOptions {
                stream: false,
                one_shot: false,
            }),
        );
        let stats = match s.next().await? {
            Ok(st) => st,
            Err(e) => {
                tracing::debug!("docker stats {container}: {e}");
                self.note_error(&e);
                return None;
            }
        };
        let (net_rx, net_tx) = stats
            .networks
            .as_ref()
            .map(|n| {
                n.values()
                    .fold((0, 0), |(r, t), v| (r + v.rx_bytes, t + v.tx_bytes))
            })
            .or_else(|| stats.network.map(|n| (n.rx_bytes, n.tx_bytes)))
            .unwrap_or((0, 0));
        Some(RawStats {
            cpu_pct: cpu_percent(&stats.cpu_stats, &stats.precpu_stats),
            mem_bytes: memory_usage(&stats.memory_stats),
            net_rx,
            net_tx,
        })
    }

    /// StartedAt (unix seconds) of a container, if known.
    pub(crate) async fn started_at(&self, container: &str) -> Option<i64> {
        let info = self.inspect(container).await.ok()??;
        info.state?
            .started_at
            .as_deref()
            .and_then(parse_rfc3339_secs)
    }

    fn err(&self, e: BollardError, what: &str) -> anyhow::Error {
        self.note_error(&e);
        match e {
            BollardError::DockerResponseServerError {
                status_code,
                message,
            } => {
                anyhow!("docker {what} failed ({status_code}): {message}")
            }
            other => anyhow!("docker {what} failed: {other}"),
        }
    }
}

fn is_status(e: &BollardError, code: u16) -> bool {
    matches!(e, BollardError::DockerResponseServerError { status_code, .. } if *status_code == code)
}

fn is_running(info: &ContainerInspectResponse) -> bool {
    info.state.as_ref().and_then(|s| s.running).unwrap_or(false)
}

fn probe_from_inspect(info: &ContainerInspectResponse) -> Probe {
    let Some(state) = info.state.as_ref() else {
        return Probe::new(RunState::Unknown, "no container state");
    };
    let since = state
        .started_at
        .as_deref()
        .and_then(parse_rfc3339_secs)
        .unwrap_or(0);
    let health = state
        .health
        .as_ref()
        .and_then(|h| h.status)
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty() && s != "none");
    let code = state.exit_code.unwrap_or(0);
    match state.status {
        Some(ContainerStateStatusEnum::RUNNING) => {
            let detail = match health.as_deref() {
                Some("starting") => {
                    return Probe::new(RunState::Starting, "health: starting").since(since)
                }
                Some(h) => format!("running ({h})"),
                None => "running".into(),
            };
            Probe::new(RunState::Running, detail).since(since)
        }
        Some(ContainerStateStatusEnum::RESTARTING) => {
            Probe::new(RunState::Starting, "restarting").since(since)
        }
        Some(ContainerStateStatusEnum::CREATED) => Probe::new(RunState::Stopped, "created"),
        Some(ContainerStateStatusEnum::PAUSED) => {
            Probe::new(RunState::Stopped, "paused").since(since)
        }
        Some(ContainerStateStatusEnum::EXITED) | Some(ContainerStateStatusEnum::DEAD)
            if code != 0 =>
        {
            let mut detail = format!("exited (code {code})");
            if let Some(err) = state.error.as_deref().filter(|e| !e.is_empty()) {
                detail.push_str(&format!(": {err}"));
            }
            Probe::new(RunState::Failed, detail)
        }
        Some(ContainerStateStatusEnum::EXITED) => Probe::new(RunState::Stopped, "exited (code 0)"),
        Some(ContainerStateStatusEnum::DEAD) => Probe::new(RunState::Failed, "dead"),
        Some(ContainerStateStatusEnum::REMOVING) => Probe::new(RunState::Stopped, "removing"),
        Some(ContainerStateStatusEnum::EMPTY) | None => {
            Probe::new(RunState::Unknown, "unknown container state")
        }
    }
}

/// Resolve the Docker endpoint and build a client (does not contact the daemon).
fn connect(host: &str) -> Result<Docker> {
    let host = if !host.is_empty() {
        host.to_string()
    } else if let Some(h) = std::env::var("DOCKER_HOST")
        .ok()
        .filter(|h| !h.trim().is_empty())
    {
        h
    } else {
        default_socket().ok_or_else(|| anyhow!("docker socket not found (is Docker running?)"))?
    };
    if let Some(addr) = host
        .strip_prefix("tcp://")
        .or_else(|| host.strip_prefix("http://"))
    {
        return Docker::connect_with_http(addr, API_TIMEOUT_SECS, API_DEFAULT_VERSION)
            .with_context(|| format!("connecting to docker at {host}"));
    }
    let path = expand_tilde(host.strip_prefix("unix://").unwrap_or(&host));
    if !Path::new(&path).exists() {
        bail!("docker socket {path} not found (is Docker running?)");
    }
    Docker::connect_with_unix(&path, API_TIMEOUT_SECS, API_DEFAULT_VERSION)
        .with_context(|| format!("connecting to docker at {path}"))
}

/// `/var/run/docker.sock`, or common user-level sockets (Docker Desktop, Colima, OrbStack).
fn default_socket() -> Option<String> {
    let mut candidates = vec![std::path::PathBuf::from("/var/run/docker.sock")];
    let h = home();
    for rel in [
        ".docker/run/docker.sock",
        ".colima/default/docker.sock",
        ".orbstack/run/docker.sock",
    ] {
        candidates.push(h.join(rel));
    }
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR") {
        candidates.push(std::path::PathBuf::from(rt).join("docker.sock"));
    }
    candidates
        .into_iter()
        .find(|p| p.exists())
        .map(|p| p.display().to_string())
}

/// Split `repo[:tag]` for the pull API (an empty tag would pull *all* tags).
/// Digest references (`repo@sha256:...`) are passed through whole.
fn split_image_ref(image: &str) -> (String, String) {
    if image.contains('@') {
        return (image.to_string(), String::new());
    }
    let last_slash = image.rfind('/').map(|i| i + 1).unwrap_or(0);
    match image[last_slash..].rfind(':') {
        Some(i) => {
            let i = last_slash + i;
            (image[..i].to_string(), image[i + 1..].to_string())
        }
        None => (image.to_string(), "latest".to_string()),
    }
}

/// A parsed port mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PortSpec {
    /// Container port with protocol, e.g. `80/tcp`.
    pub container: String,
    pub host_ip: Option<String>,
    /// Empty = let Docker pick a random host port.
    pub host_port: String,
}

/// Parse `80`, `80/udp`, `8080:80`, `127.0.0.1:8080:80`, `[::1]:8080:80/tcp`.
pub(crate) fn parse_port(spec: &str) -> Result<PortSpec> {
    let spec = spec.trim();
    let mut parts = spec.rsplitn(3, ':');
    let ctr = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("invalid port {spec:?}"))?;
    let host_port = parts.next().unwrap_or("").to_string();
    let host_ip = parts
        .next()
        .map(|ip| ip.trim_start_matches('[').trim_end_matches(']').to_string())
        .filter(|s| !s.is_empty());
    let (num, proto) = ctr.split_once('/').unwrap_or((ctr, "tcp"));
    if num.parse::<u16>().is_err() || !host_port.is_empty() && host_port.parse::<u16>().is_err() {
        bail!("invalid port {spec:?}");
    }
    Ok(PortSpec {
        container: format!("{num}/{proto}"),
        host_ip,
        host_port,
    })
}

/// Expand `~` in the host side of a `/host:/ctr[:ro]` bind (named volumes pass through).
pub(crate) fn expand_volume(v: &str) -> String {
    match v.split_once(':') {
        Some((host, rest)) => format!("{}:{rest}", expand_tilde(host)),
        None => expand_tilde(v),
    }
}

fn container_config(
    image: &str,
    ports: &[String],
    env: &[String],
    volumes: &[String],
) -> Result<Config<String>> {
    let mut exposed: HashMap<String, HashMap<(), ()>> = HashMap::new();
    let mut bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
    for p in ports {
        let p = parse_port(p)?;
        exposed.insert(p.container.clone(), HashMap::new());
        bindings
            .entry(p.container)
            .or_insert_with(|| Some(Vec::new()))
            .get_or_insert_with(Vec::new)
            .push(PortBinding {
                host_ip: p.host_ip,
                host_port: Some(p.host_port),
            });
    }
    let binds: Vec<String> = volumes.iter().map(|v| expand_volume(v)).collect();
    Ok(Config {
        image: Some(image.to_string()),
        env: (!env.is_empty()).then(|| env.to_vec()),
        exposed_ports: (!exposed.is_empty()).then_some(exposed),
        host_config: Some(HostConfig {
            port_bindings: (!bindings.is_empty()).then_some(bindings),
            binds: (!binds.is_empty()).then_some(binds),
            restart_policy: Some(RestartPolicy {
                name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                maximum_retry_count: None,
            }),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// CPU% as `docker stats` computes it: container delta over system delta times CPUs.
fn cpu_percent(cpu: &bollard::container::CPUStats, pre: &bollard::container::CPUStats) -> f64 {
    let cpu_delta = cpu
        .cpu_usage
        .total_usage
        .saturating_sub(pre.cpu_usage.total_usage) as f64;
    let sys_delta = cpu
        .system_cpu_usage
        .unwrap_or(0)
        .saturating_sub(pre.system_cpu_usage.unwrap_or(0)) as f64;
    let cpus = cpu
        .online_cpus
        .filter(|n| *n > 0)
        .or_else(|| cpu.cpu_usage.percpu_usage.as_ref().map(|v| v.len() as u64))
        .unwrap_or(1) as f64;
    if cpu_delta > 0.0 && sys_delta > 0.0 {
        cpu_delta / sys_delta * cpus * 100.0
    } else {
        0.0
    }
}

/// Memory usage minus page cache, as `docker stats` reports it.
fn memory_usage(m: &bollard::container::MemoryStats) -> u64 {
    use bollard::container::MemoryStatsStats;
    let usage = m.usage.unwrap_or(0);
    let cache = match m.stats {
        Some(MemoryStatsStats::V1(s)) => s.total_inactive_file,
        Some(MemoryStatsStats::V2(s)) => s.inactive_file,
        None => 0,
    };
    if cache < usage {
        usage - cache
    } else {
        usage
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports() {
        assert_eq!(
            parse_port("8080:80").unwrap(),
            PortSpec {
                container: "80/tcp".into(),
                host_ip: None,
                host_port: "8080".into()
            }
        );
        assert_eq!(
            parse_port("127.0.0.1:8080:80").unwrap(),
            PortSpec {
                container: "80/tcp".into(),
                host_ip: Some("127.0.0.1".into()),
                host_port: "8080".into()
            }
        );
        assert_eq!(
            parse_port("80/udp").unwrap(),
            PortSpec {
                container: "80/udp".into(),
                host_ip: None,
                host_port: "".into()
            }
        );
        assert_eq!(
            parse_port("[::1]:53:53/udp").unwrap(),
            PortSpec {
                container: "53/udp".into(),
                host_ip: Some("::1".into()),
                host_port: "53".into()
            }
        );
        assert!(parse_port("abc").is_err());
        assert!(parse_port("x:80").is_err());
    }

    #[test]
    fn image_refs() {
        assert_eq!(split_image_ref("nginx"), ("nginx".into(), "latest".into()));
        assert_eq!(
            split_image_ref("nginx:alpine"),
            ("nginx".into(), "alpine".into())
        );
        assert_eq!(
            split_image_ref("localhost:5000/app"),
            ("localhost:5000/app".into(), "latest".into())
        );
        assert_eq!(
            split_image_ref("ghcr.io/a/b:1.2"),
            ("ghcr.io/a/b".into(), "1.2".into())
        );
        assert_eq!(
            split_image_ref("a/b@sha256:abc"),
            ("a/b@sha256:abc".into(), "".into())
        );
    }

    #[test]
    fn volumes_and_config() {
        let home = home().display().to_string();
        assert_eq!(
            expand_volume("~/data:/data:ro"),
            format!("{home}/data:/data:ro")
        );
        assert_eq!(expand_volume("named:/data"), "named:/data");
        let cfg = container_config(
            "nginx:alpine",
            &["8080:80".into(), "443".into()],
            &["A=b".into()],
            &[],
        )
        .unwrap();
        assert_eq!(cfg.env, Some(vec!["A=b".to_string()]));
        let exposed = cfg.exposed_ports.unwrap();
        assert!(exposed.contains_key("80/tcp") && exposed.contains_key("443/tcp"));
        let hc = cfg.host_config.unwrap();
        let pb = hc.port_bindings.unwrap();
        assert_eq!(
            pb["80/tcp"].as_ref().unwrap()[0].host_port.as_deref(),
            Some("8080")
        );
        assert_eq!(
            hc.restart_policy.unwrap().name,
            Some(RestartPolicyNameEnum::UNLESS_STOPPED)
        );
        assert!(hc.binds.is_none());
    }
}
