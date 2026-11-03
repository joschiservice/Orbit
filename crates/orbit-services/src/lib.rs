//! Service runtimes and node metrics for the Orbit agent.
//!
//! [`ServiceManager`] drives a [`ServiceSpec`] through its [`Runtime`]:
//!
//! - `docker`: a single container managed through the Docker API (bollard),
//! - `compose`: a `docker compose` project (shelling out to the CLI),
//! - `launchd`: a macOS launchd job in the `gui/<uid>` domain,
//! - `systemd`: a Linux systemd unit (system or `--user`),
//! - `command`: arbitrary shell commands.
//!
//! [`NodeSampler`] samples node-level metrics (cpu, memory, disk, network) via sysinfo.

mod command;
mod compose;
mod docker;
mod launchd;
mod node;
mod proc;
mod systemd;
mod util;

use orbit_core::model::{Runtime, ServiceSpec, ServiceState};
use std::sync::Arc;

pub use node::NodeSampler;
pub use orbit_proto::{LogLine, MetricsSample, ServiceMetrics};
pub use util::expand_tilde;

/// A stream of log lines; dropping it stops following and kills any helper process.
pub type LogStream = futures::stream::BoxStream<'static, LogLine>;

/// Executes lifecycle actions, status queries, log tails and metrics for services.
///
/// Cheap to clone; all clones share the same (lazily connected) Docker client and
/// metric caches.
#[derive(Clone)]
pub struct ServiceManager {
    inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) docker: docker::DockerConn,
    /// Previous network counters per service, for rx/tx bps.
    pub(crate) net_prev: std::sync::Mutex<util::RateTracker>,
    /// Process table used for pid-based (launchd/systemd) metrics.
    pub(crate) sys: std::sync::Mutex<sysinfo::System>,
}

impl ServiceManager {
    /// Create a manager. `docker_host` may be empty (use `DOCKER_HOST` or the local
    /// socket, probing common macOS locations), a socket path, `unix://...` or
    /// `tcp://host:port`. Never fails: Docker is connected lazily on first use.
    pub fn new(docker_host: &str) -> Self {
        ServiceManager {
            inner: Arc::new(Inner {
                docker: docker::DockerConn::new(docker_host),
                net_prev: std::sync::Mutex::new(util::RateTracker::default()),
                sys: std::sync::Mutex::new(sysinfo::System::new()),
            }),
        }
    }

    /// Current state of a service. Never errors: problems are reported as
    /// `RunState::Unknown` / `RunState::Failed` with a `detail`.
    pub async fn status(&self, spec: &ServiceSpec) -> ServiceState {
        let mut st = base_state(spec);
        let probe = match &spec.runtime {
            Runtime::Docker { container, .. } => self.inner.docker.status(container).await,
            Runtime::Compose {
                file,
                project,
                main,
            } => compose::status(&self.inner.docker, file, project, main).await,
            Runtime::Launchd { label, .. } => launchd::status(&self.inner, label).await,
            Runtime::Systemd { unit, user } => systemd::status(unit, *user).await,
            Runtime::Command { status, .. } => command::status(status).await,
        };
        st.state = probe.state;
        st.detail = probe.detail;
        st.since_unix = probe.since_unix;
        st
    }

    /// Start the service; returns a human readable message.
    pub async fn start(&self, spec: &ServiceSpec) -> anyhow::Result<String> {
        match &spec.runtime {
            Runtime::Docker { .. } => self.inner.docker.start(&spec.runtime).await,
            Runtime::Compose { file, project, .. } => compose::start(file, project).await,
            Runtime::Launchd { label, plist } => launchd::start(label, plist).await,
            Runtime::Systemd { unit, user } => systemd::systemctl(unit, *user, "start").await,
            Runtime::Command { start, .. } => command::run_action("start", start).await,
        }
    }

    /// Stop the service; stopping an already stopped service is not an error.
    pub async fn stop(&self, spec: &ServiceSpec) -> anyhow::Result<String> {
        match &spec.runtime {
            Runtime::Docker { container, .. } => self.inner.docker.stop(container).await,
            Runtime::Compose { file, project, .. } => compose::stop(file, project).await,
            Runtime::Launchd { label, plist } => launchd::stop(label, plist).await,
            Runtime::Systemd { unit, user } => systemd::systemctl(unit, *user, "stop").await,
            Runtime::Command { stop, .. } => command::run_action("stop", stop).await,
        }
    }

    /// Restart the service (starting it if it is not running).
    pub async fn restart(&self, spec: &ServiceSpec) -> anyhow::Result<String> {
        match &spec.runtime {
            Runtime::Docker { .. } => self.inner.docker.restart(&spec.runtime).await,
            Runtime::Compose { file, project, .. } => compose::restart(file, project).await,
            Runtime::Launchd { label, plist } => launchd::restart(label, plist).await,
            Runtime::Systemd { unit, user } => systemd::systemctl(unit, *user, "restart").await,
            Runtime::Command { start, stop, .. } => command::restart(start, stop).await,
        }
    }

    /// Update the service to the latest version (pull + recreate for containers).
    pub async fn update(&self, spec: &ServiceSpec) -> anyhow::Result<String> {
        match &spec.runtime {
            Runtime::Docker { .. } => self.inner.docker.update(&spec.runtime).await,
            Runtime::Compose { file, project, .. } => compose::update(file, project).await,
            Runtime::Launchd { .. } => Ok("update not supported for launchd".into()),
            Runtime::Systemd { unit, user } => {
                let msg = systemd::systemctl(unit, *user, "restart").await?;
                Ok(format!("{msg} (systemd has no update; restarted instead)"))
            }
            Runtime::Command { update, .. } => {
                if update.trim().is_empty() {
                    Ok("no update command".into())
                } else {
                    command::run_action("update", update).await
                }
            }
        }
    }

    /// Dispatch by action name: `start` | `stop` | `restart` | `update`.
    pub async fn action(&self, spec: &ServiceSpec, action: &str) -> anyhow::Result<String> {
        match action {
            "start" => self.start(spec).await,
            "stop" => self.stop(spec).await,
            "restart" => self.restart(spec).await,
            "update" => self.update(spec).await,
            other => anyhow::bail!("unknown action {other:?} (expected start|stop|restart|update)"),
        }
    }

    /// The last `lines` log lines, then (if `follow`) new lines until the stream is
    /// dropped. Errors are reported in-band as a single line with stream `system`.
    pub fn logs(&self, spec: &ServiceSpec, lines: u32, follow: bool) -> LogStream {
        let name = spec.name.clone();
        match &spec.runtime {
            Runtime::Docker { container, .. } => {
                self.inner.docker.logs(name, container, lines, follow)
            }
            Runtime::Compose {
                file,
                project,
                main,
            } => compose::logs(name, file, project, main, lines, follow),
            Runtime::Launchd { label, plist } => launchd::logs(name, label, plist, lines, follow),
            Runtime::Systemd { unit, user } => systemd::logs(name, unit, *user, lines, follow),
            Runtime::Command { logs, .. } => command::logs(name, logs, lines, follow),
        }
    }

    /// Docker engine version; errors when Docker isn't installed or not running.
    pub async fn docker_version(&self) -> anyhow::Result<String> {
        self.inner.docker.version().await
    }

    /// Pull an image with byte progress (`done`, `total` over all layers).
    pub async fn pull_image(
        &self,
        image: &str,
        mut progress: impl FnMut(u64, u64) + Send,
    ) -> anyhow::Result<()> {
        self.inner.docker.pull_progress(image, &mut progress).await
    }

    /// Per-service resource usage, or `None` if unsupported or not running.
    pub async fn metrics(&self, spec: &ServiceSpec) -> Option<ServiceMetrics> {
        let mut m = match &spec.runtime {
            Runtime::Docker { container, .. } => {
                let s = self.inner.docker.stats(container).await?;
                self.with_rates(&spec.name, s)
            }
            Runtime::Compose {
                file,
                project,
                main,
            } => {
                let s = compose::stats(&self.inner.docker, file, project, main).await?;
                self.with_rates(&spec.name, s)
            }
            Runtime::Launchd { label, .. } => {
                let pid = launchd::pid(label).await?;
                util::pid_metrics(&self.inner.sys, pid, None)?
            }
            Runtime::Systemd { unit, user } => {
                systemd::metrics(&self.inner.sys, unit, *user).await?
            }
            Runtime::Command { .. } => return None,
        };
        m.name = spec.name.clone();
        Some(m)
    }

    fn with_rates(&self, name: &str, s: docker::RawStats) -> ServiceMetrics {
        let (rx_bps, tx_bps) = self
            .inner
            .net_prev
            .lock()
            .map(|mut t| t.rate(name, s.net_rx, s.net_tx))
            .unwrap_or((0, 0));
        ServiceMetrics {
            name: name.to_string(),
            cpu_pct: s.cpu_pct,
            mem_bytes: s.mem_bytes,
            net_rx_bps: rx_bps,
            net_tx_bps: tx_bps,
        }
    }
}

/// Result of a runtime status probe.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Probe {
    pub state: orbit_core::model::RunState,
    pub detail: String,
    pub since_unix: i64,
}

impl Probe {
    pub(crate) fn new(state: orbit_core::model::RunState, detail: impl Into<String>) -> Self {
        Probe {
            state,
            detail: detail.into(),
            since_unix: 0,
        }
    }
    pub(crate) fn since(mut self, since_unix: i64) -> Self {
        self.since_unix = since_unix;
        self
    }
}

fn base_state(spec: &ServiceSpec) -> ServiceState {
    ServiceState {
        name: spec.name.clone(),
        node: spec.node.clone(),
        runtime: spec.runtime.kind().to_string(),
        desired: spec.desired,
        web_ui: spec.web_ui.clone(),
        adapter: spec.adapter.clone(),
        ..Default::default()
    }
}
