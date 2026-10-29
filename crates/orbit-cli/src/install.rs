//! `orbit agent install|uninstall`: run orbit-agent under launchd (macOS) or systemd (Linux).

use anyhow::{bail, Context, Result};
use orbit_core::paths::Paths;
use std::path::PathBuf;
use std::process::Command;

pub const LAUNCHD_LABEL: &str = "dev.orbit.agent";

fn agent_bin(bin: Option<String>) -> Result<PathBuf> {
    if let Some(b) = bin {
        return std::fs::canonicalize(&b).with_context(|| format!("{b} not found"));
    }
    let exe = std::env::current_exe()?;
    let candidate = exe.with_file_name("orbit-agent");
    if candidate.exists() {
        return Ok(candidate);
    }
    bail!(
        "orbit-agent not found next to {}; pass --bin",
        exe.display()
    )
}

fn uid() -> String {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "501".into())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn launchd_plist(bin: &str, home: &str) -> String {
    let (bin, home) = (xml_escape(bin), xml_escape(home));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{bin}</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>ORBIT_HOME</key><string>{home}</string>
    <key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Background</string>
  <key>StandardOutPath</key><string>{home}/agent.log</string>
  <key>StandardErrorPath</key><string>{home}/agent.log</string>
</dict>
</plist>
"#
    )
}

pub fn systemd_unit(bin: &str, home: &str, system: bool) -> String {
    let wanted = if system {
        "multi-user.target"
    } else {
        "default.target"
    };
    format!(
        "[Unit]
Description=Orbit agent
After=network-online.target tailscaled.service
Wants=network-online.target

[Service]
ExecStart={bin}
Environment=ORBIT_HOME={home}
Restart=always
RestartSec=3
KillSignal=SIGTERM

[Install]
WantedBy={wanted}
"
    )
}

/// Whether a launchd job is currently loaded (`launchctl print` exits 0).
fn launchd_loaded(target: &str) -> bool {
    Command::new("launchctl")
        .args(["print", target])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run(cmd: &mut Command) -> Result<()> {
    let st = cmd.status().with_context(|| format!("running {cmd:?}"))?;
    if !st.success() {
        bail!("{cmd:?} failed ({st})");
    }
    Ok(())
}

fn is_root() -> bool {
    uid() == "0"
}

pub fn install(paths: &Paths, bin: Option<String>, print: bool) -> Result<()> {
    let bin = agent_bin(bin)?;
    let bin = bin.display().to_string();
    let home = std::fs::canonicalize(&paths.home)
        .unwrap_or(paths.home.clone())
        .display()
        .to_string();
    if cfg!(target_os = "macos") {
        let plist = launchd_plist(&bin, &home);
        if print {
            print!("{plist}");
            return Ok(());
        }
        let path = dirs::home_dir()
            .context("no home dir")?
            .join("Library/LaunchAgents")
            .join(format!("{LAUNCHD_LABEL}.plist"));
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, plist)?;
        let domain = format!("gui/{}", uid());
        let target = format!("{domain}/{LAUNCHD_LABEL}");
        // Only unload a previous install if one is actually loaded, so real
        // bootout errors stay visible instead of being expected noise.
        if launchd_loaded(&target) {
            run(Command::new("launchctl").args(["bootout", &target]))?;
            // bootout returns before the job is fully gone; bootstrap would fail with EIO.
            for _ in 0..50 {
                if !launchd_loaded(&target) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        run(Command::new("launchctl")
            .args(["bootstrap", &domain])
            .arg(&path))?;
        println!(
            "installed {} and loaded it ({domain}/{LAUNCHD_LABEL}); logs: {home}/agent.log",
            path.display()
        );
    } else {
        let system = is_root();
        let unit = systemd_unit(&bin, &home, system);
        if print {
            print!("{unit}");
            return Ok(());
        }
        let path = if system {
            PathBuf::from("/etc/systemd/system/orbit-agent.service")
        } else {
            dirs::config_dir()
                .context("no config dir")?
                .join("systemd/user/orbit-agent.service")
        };
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, unit)?;
        let user: &[&str] = if system { &[] } else { &["--user"] };
        run(Command::new("systemctl").args(user).arg("daemon-reload"))?;
        run(Command::new("systemctl")
            .args(user)
            .args(["enable", "--now", "orbit-agent.service"]))?;
        println!(
            "installed {} and started it; logs: journalctl {}-u orbit-agent -f",
            path.display(),
            if system { "" } else { "--user " }
        );
        if !system {
            println!(
                "hint: `loginctl enable-linger $USER` keeps it running without a login session"
            );
        }
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    if cfg!(target_os = "macos") {
        let path = dirs::home_dir()
            .context("no home dir")?
            .join("Library/LaunchAgents")
            .join(format!("{LAUNCHD_LABEL}.plist"));
        let target = format!("gui/{}/{LAUNCHD_LABEL}", uid());
        if launchd_loaded(&target) {
            run(Command::new("launchctl").args(["bootout", &target]))?;
        }
        let _ = std::fs::remove_file(&path);
        println!("removed {}", path.display());
    } else {
        let system = is_root();
        let user: &[&str] = if system { &[] } else { &["--user"] };
        let _ = Command::new("systemctl")
            .args(user)
            .args(["disable", "--now", "orbit-agent.service"])
            .status();
        let path = if system {
            PathBuf::from("/etc/systemd/system/orbit-agent.service")
        } else {
            dirs::config_dir()
                .context("no config dir")?
                .join("systemd/user/orbit-agent.service")
        };
        let _ = std::fs::remove_file(&path);
        println!("removed {}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn units() {
        assert!(
            launchd_plist("/usr/local/bin/orbit-agent", "/Users/x/.orbit")
                .contains("<string>/usr/local/bin/orbit-agent</string>")
        );
        assert!(
            systemd_unit("/usr/local/bin/orbit-agent", "/root/.orbit", true)
                .contains("WantedBy=multi-user.target")
        );
    }
}
