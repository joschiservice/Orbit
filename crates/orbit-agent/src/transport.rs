//! Advertise-address detection. `transport = "tailscale"` uses `tailscale ip -4`
//! (falling back to local IPs); `"static"` uses `advertise` from agent.toml.

use orbit_core::paths::AgentSettings;
use std::net::{IpAddr, SocketAddr, UdpSocket};

fn listen_port(listen: &str) -> u16 {
    listen
        .parse::<SocketAddr>()
        .map(|a| a.port())
        .ok()
        .or_else(|| listen.rsplit(':').next()?.parse().ok())
        .unwrap_or(orbit_core::paths::DEFAULT_PORT)
}

fn tailscale_ip() -> Option<IpAddr> {
    let candidates = [
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/usr/local/bin/tailscale",
        "/opt/homebrew/bin/tailscale",
    ];
    for bin in candidates {
        let Ok(out) = std::process::Command::new(bin)
            .args(["ip", "-4"])
            .stderr(std::process::Stdio::null())
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        if let Some(ip) = String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|l| l.trim().parse::<IpAddr>().ok())
        {
            return Some(ip);
        }
    }
    None
}

/// The primary outbound local IP (no packets are sent).
fn local_ip() -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    s.local_addr()
        .ok()
        .map(|a| a.ip())
        .filter(|ip| !ip.is_unspecified())
}

/// Addresses other devices should use to reach this node.
pub fn advertise_addrs(settings: &AgentSettings) -> Vec<String> {
    if !settings.advertise.is_empty() {
        return settings.advertise.clone();
    }
    let port = listen_port(&settings.listen);
    if let Ok(a) = settings.listen.parse::<SocketAddr>() {
        if a.ip().is_loopback() {
            return vec![a.to_string()];
        }
        if !a.ip().is_unspecified() && settings.transport != "tailscale" {
            return vec![a.to_string()];
        }
    }
    let mut out = Vec::new();
    if settings.transport == "tailscale" {
        if let Some(ip) = tailscale_ip() {
            out.push(SocketAddr::new(ip, port).to_string());
        }
    }
    if out.is_empty() {
        if let Some(ip) = local_ip() {
            out.push(SocketAddr::new(ip, port).to_string());
        }
    }
    if out.is_empty() {
        out.push(format!("127.0.0.1:{port}"));
    }
    out
}

/// Where a local client (CLI) reaches the agent: the listen address with an
/// unspecified IP replaced by loopback.
pub fn local_connect_addr(settings: &AgentSettings) -> String {
    match settings.listen.parse::<SocketAddr>() {
        Ok(a) if a.ip().is_unspecified() => {
            let ip: IpAddr = if a.is_ipv4() {
                "127.0.0.1".parse().unwrap()
            } else {
                "::1".parse().unwrap()
            };
            SocketAddr::new(ip, a.port()).to_string()
        }
        Ok(a) => a.to_string(),
        Err(_) => settings.listen.clone(),
    }
}

pub fn os_name() -> String {
    std::env::consts::OS.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn addrs() {
        let s = AgentSettings {
            listen: "127.0.0.1:7444".into(),
            ..Default::default()
        };
        assert_eq!(advertise_addrs(&s), vec!["127.0.0.1:7444".to_string()]);
        let s = AgentSettings {
            listen: "0.0.0.0:7443".into(),
            ..Default::default()
        };
        assert_eq!(local_connect_addr(&s), "127.0.0.1:7443");
        assert!(!advertise_addrs(&s).is_empty());
        let s = AgentSettings {
            advertise: vec!["x:1".into()],
            ..Default::default()
        };
        assert_eq!(advertise_addrs(&s), vec!["x:1".to_string()]);
    }
}
