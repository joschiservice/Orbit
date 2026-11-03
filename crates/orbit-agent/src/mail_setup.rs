//! Node-side setup for the `orbit-mail` service, executed by the agent that will run it
//! (Rpc `mail.setup`, sent by `orbit mail setup [--node N]`), plus `mail.set_secrets` for
//! account credentials (`orbit mail account add`).
//!
//! `mail.setup` writes a launchd plist (macOS, label `dev.orbit.mail`) or a systemd unit
//! (Linux, `orbit-mail.service`; a user unit unless the agent runs as root) for
//! `orbit-mail serve`, generates the API token into this node's `secrets.toml`
//! (`mail_api_token`) and starts the service. It returns the `Runtime` the CLI registers
//! as the Orbit service `mail`, so start/stop/restart/logs work like any other service.

use anyhow::{bail, Context, Result};
use orbit_core::paths::{Paths, Secrets};
use orbit_core::Runtime;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const LAUNCHD_LABEL: &str = "dev.orbit.mail";
pub const SYSTEMD_UNIT: &str = "orbit-mail.service";
pub const TOKEN_SECRET: &str = "mail_api_token";
/// Secrets `mail.set_secrets` may write (account credentials only).
pub const SECRET_PREFIX: &str = "mail_";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn launchd_plist(bin: &str, home: &str, listen: &str) -> String {
    let (bin, home, listen) = (xml_escape(bin), xml_escape(home), xml_escape(listen));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{bin}</string><string>serve</string><string>--listen</string><string>{listen}</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>ORBIT_HOME</key><string>{home}</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Background</string>
  <key>LowPriorityIO</key><true/>
  <key>Nice</key><integer>5</integer>
  <key>StandardOutPath</key><string>{home}/mail.log</string>
  <key>StandardErrorPath</key><string>{home}/mail.log</string>
</dict>
</plist>
"#
    )
}

pub fn systemd_unit(bin: &str, home: &str, listen: &str, system: bool) -> String {
    let wanted = if system {
        "multi-user.target"
    } else {
        "default.target"
    };
    format!(
        "[Unit]
Description=Orbit mail (IMAP sync and search)
After=network-online.target
Wants=network-online.target

[Service]
ExecStart={bin} serve --listen {listen}
Environment=ORBIT_HOME={home}
Restart=always
RestartSec=5
Nice=5
IOSchedulingClass=idle
KillSignal=SIGTERM
TimeoutStopSec=30

[Install]
WantedBy={wanted}
"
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

fn run(cmd: &mut Command) -> Result<()> {
    let out = cmd.output().with_context(|| format!("running {cmd:?}"))?;
    if !out.status.success() {
        bail!(
            "{cmd:?} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn launchd_loaded(target: &str) -> bool {
    Command::new("launchctl")
        .args(["print", target])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `orbit-mail` next to the running agent (or `bin`).
pub fn find_bin(bin: Option<&str>) -> Result<PathBuf> {
    if let Some(b) = bin.filter(|b| !b.is_empty()) {
        return std::fs::canonicalize(b).with_context(|| format!("{b} not found on this node"));
    }
    let exe = std::env::current_exe()?;
    let candidate = exe.with_file_name("orbit-mail");
    if candidate.exists() {
        return Ok(candidate);
    }
    for dir in ["/usr/local/bin", "/opt/homebrew/bin"] {
        let p = Path::new(dir).join("orbit-mail");
        if p.exists() {
            return Ok(p);
        }
    }
    bail!("orbit-mail not found next to {} or in /usr/local/bin: install it on this node (deploy/install.sh) or pass --bin", exe.display())
}

/// Ensure the API token secret exists; returns whether it was created.
pub fn ensure_token(paths: &Paths) -> Result<bool> {
    let path = paths.secrets_toml();
    let mut s = Secrets::load(&path)?;
    if s.get(TOKEN_SECRET).map(|t| !t.is_empty()).unwrap_or(false) {
        return Ok(false);
    }
    use rand::RngCore;
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    s.insert(TOKEN_SECRET, hex::encode(b));
    s.save(&path)?;
    Ok(true)
}

/// Store (or remove, with an empty value) `mail_*` secrets in this node's secrets.toml.
pub fn set_secrets(
    paths: &Paths,
    set: &serde_json::Map<String, Value>,
    remove: &[String],
) -> Result<Vec<String>> {
    let path = paths.secrets_toml();
    let mut s = Secrets::load(&path)?;
    let mut names = vec![];
    for (k, v) in set {
        if !k.starts_with(SECRET_PREFIX) || k == TOKEN_SECRET || k.len() > 100 {
            bail!(
                "refusing to write secret {k:?}: only mail_* account secrets can be set this way"
            );
        }
        let v = v.as_str().context("secret values must be strings")?;
        s.insert(k.clone(), v.to_string());
        names.push(k.clone());
    }
    for k in remove {
        if !k.starts_with(SECRET_PREFIX) || k == TOKEN_SECRET {
            bail!("refusing to remove secret {k:?}");
        }
        s.remove(k);
    }
    s.save(&path)?;
    Ok(names)
}

/// Write the unit/plist, generate the token and start orbit-mail on this node.
pub fn setup(paths: &Paths, bin: Option<&str>, listen: &str, print_only: bool) -> Result<Value> {
    let bin = find_bin(bin)?.display().to_string();
    let home = std::fs::canonicalize(&paths.home)
        .unwrap_or(paths.home.clone())
        .display()
        .to_string();
    let created_token = if print_only {
        false
    } else {
        ensure_token(paths)?
    };
    if cfg!(target_os = "macos") {
        let plist = launchd_plist(&bin, &home, listen);
        let path = dirs_home()?
            .join("Library/LaunchAgents")
            .join(format!("{LAUNCHD_LABEL}.plist"));
        if !print_only {
            std::fs::create_dir_all(path.parent().expect("parent"))?;
            std::fs::write(&path, &plist)?;
            let domain = format!("gui/{}", uid());
            let target = format!("{domain}/{LAUNCHD_LABEL}");
            if launchd_loaded(&target) {
                run(Command::new("launchctl").args(["bootout", &target]))?;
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
        }
        let runtime = Runtime::Launchd {
            label: LAUNCHD_LABEL.into(),
            plist: path.display().to_string(),
        };
        Ok(json!({
            "runtime": runtime, "bin": bin, "unit_path": path.display().to_string(), "unit": plist,
            "token_secret": TOKEN_SECRET, "token_created": created_token, "logs": format!("{home}/mail.log"),
        }))
    } else {
        let system = uid() == "0";
        let unit = systemd_unit(&bin, &home, listen, system);
        let path = if system {
            PathBuf::from("/etc/systemd/system").join(SYSTEMD_UNIT)
        } else {
            dirs_home()?.join(".config/systemd/user").join(SYSTEMD_UNIT)
        };
        if !print_only {
            std::fs::create_dir_all(path.parent().expect("parent"))?;
            std::fs::write(&path, &unit)?;
            let user: &[&str] = if system { &[] } else { &["--user"] };
            run(Command::new("systemctl").args(user).arg("daemon-reload"))?;
            run(Command::new("systemctl")
                .args(user)
                .args(["enable", "--now", SYSTEMD_UNIT]))?;
            // Pick up a changed unit / binary.
            run(Command::new("systemctl")
                .args(user)
                .args(["restart", SYSTEMD_UNIT]))?;
        }
        let runtime = Runtime::Systemd {
            unit: SYSTEMD_UNIT.into(),
            user: !system,
        };
        Ok(json!({
            "runtime": runtime, "bin": bin, "unit_path": path.display().to_string(), "unit": unit,
            "token_secret": TOKEN_SECRET, "token_created": created_token,
            "logs": format!("journalctl {}-u orbit-mail -f", if system { "" } else { "--user " }),
        }))
    }
}

fn dirs_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units() {
        let p = launchd_plist(
            "/usr/local/bin/orbit-mail",
            "/Users/x/.orbit",
            "127.0.0.1:7480",
        );
        assert!(p.contains("<string>/usr/local/bin/orbit-mail</string><string>serve</string>"));
        assert!(p.contains("<string>dev.orbit.mail</string>"));
        assert!(p.contains("/Users/x/.orbit/mail.log"));
        let u = systemd_unit(
            "/usr/local/bin/orbit-mail",
            "/root/.orbit",
            "127.0.0.1:7480",
            true,
        );
        assert!(u.contains("ExecStart=/usr/local/bin/orbit-mail serve --listen 127.0.0.1:7480"));
        assert!(u.contains("Environment=ORBIT_HOME=/root/.orbit"));
        assert!(u.contains("WantedBy=multi-user.target"));
    }

    #[test]
    fn secrets_are_restricted_to_mail() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        assert!(ensure_token(&paths).unwrap());
        assert!(!ensure_token(&paths).unwrap());
        let token = Secrets::load(&paths.secrets_toml())
            .unwrap()
            .get(TOKEN_SECRET)
            .unwrap()
            .to_string();
        assert_eq!(token.len(), 64);
        let mut m = serde_json::Map::new();
        m.insert("mail_me_password".into(), json!("pw"));
        assert_eq!(
            set_secrets(&paths, &m, &[]).unwrap(),
            vec!["mail_me_password"]
        );
        let s = Secrets::load(&paths.secrets_toml()).unwrap();
        assert_eq!(s.get("mail_me_password"), Some("pw"));
        assert_eq!(s.get(TOKEN_SECRET), Some(token.as_str()), "token kept");
        let mut bad = serde_json::Map::new();
        bad.insert("paperless_token".into(), json!("x"));
        assert!(set_secrets(&paths, &bad, &[]).is_err());
        let mut tok = serde_json::Map::new();
        tok.insert(TOKEN_SECRET.into(), json!("x"));
        assert!(set_secrets(&paths, &tok, &[]).is_err());
        set_secrets(
            &paths,
            &serde_json::Map::new(),
            &["mail_me_password".into()],
        )
        .unwrap();
        assert_eq!(
            Secrets::load(&paths.secrets_toml())
                .unwrap()
                .get("mail_me_password"),
            None
        );
    }
}
