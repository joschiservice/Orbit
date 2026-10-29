//! Node-level metrics via sysinfo.

use crate::MetricsSample;
use std::path::Path;
use std::time::Instant;
use sysinfo::{Disks, Networks, System};

/// Samples node metrics. Keeps the previous network counters so each sample reports
/// rx/tx bytes per second since the previous one (0 on the first sample).
pub struct NodeSampler {
    sys: System,
    disks: Disks,
    networks: Networks,
    prev_net: Option<(Instant, u64, u64)>,
}

impl Default for NodeSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeSampler {
    pub fn new() -> Self {
        let mut sys = System::new();
        // Prime CPU usage so the first real sample has a baseline.
        sys.refresh_cpu_usage();
        NodeSampler {
            sys,
            disks: Disks::new_with_refreshed_list(),
            networks: Networks::new_with_refreshed_list(),
            prev_net: None,
        }
    }

    /// Take a sample for node `node`. `services` is left empty.
    pub fn sample(&mut self, node: &str) -> MetricsSample {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        self.disks.refresh(true);
        self.networks.refresh(true);

        let (disk_used, disk_total) = self.root_disk();
        let (net_rx_bps, net_tx_bps) = self.net_rates();

        MetricsSample {
            node: node.to_string(),
            ts_unix_ms: crate::util::now_ms(),
            cpu_pct: self.sys.global_cpu_usage() as f64,
            mem_used: self.sys.used_memory(),
            mem_total: self.sys.total_memory(),
            load1: System::load_average().one,
            disk_used,
            disk_total,
            net_rx_bps,
            net_tx_bps,
            uptime_secs: System::uptime(),
            services: Vec::new(),
        }
    }

    /// `(used, total)` of the root filesystem. On macOS the APFS data volume is
    /// preferred (the sealed system volume at `/` under-reports usage); otherwise `/`,
    /// else the largest disk.
    fn root_disk(&self) -> (u64, u64) {
        let list = self.disks.list();
        let by_mount = |m: &str| list.iter().find(|d| d.mount_point() == Path::new(m));
        let disk = by_mount("/System/Volumes/Data")
            .filter(|_| cfg!(target_os = "macos"))
            .or_else(|| by_mount("/"))
            .or_else(|| list.iter().max_by_key(|d| d.total_space()));
        match disk {
            Some(d) => (
                d.total_space().saturating_sub(d.available_space()),
                d.total_space(),
            ),
            None => (0, 0),
        }
    }

    fn net_rates(&mut self) -> (u64, u64) {
        let (rx, tx) = self
            .networks
            .iter()
            .filter(|(name, _)| !name.starts_with("lo"))
            .fold((0u64, 0u64), |(r, t), (_, d)| {
                (r + d.total_received(), t + d.total_transmitted())
            });
        let now = Instant::now();
        let rates = match self.prev_net {
            Some((t, prx, ptx)) => {
                let secs = now.duration_since(t).as_secs_f64();
                if secs > 0.0 {
                    (
                        (rx.saturating_sub(prx) as f64 / secs) as u64,
                        (tx.saturating_sub(ptx) as f64 / secs) as u64,
                    )
                } else {
                    (0, 0)
                }
            }
            None => (0, 0),
        };
        self.prev_net = Some((now, rx, tx));
        rates
    }
}
