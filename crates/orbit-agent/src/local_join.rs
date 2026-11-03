//! Same-machine enrollment: an owner node keeps a short-lived, one-time client join
//! token in `ORBIT_HOME/local-join.json` (mode 0600). A client app on the same Mac
//! reads it and joins without the user copying a token.
//!
//! This grants nothing new: the file sits next to `owner.key` and `device.key`, which
//! any process running as this user can already read. Other users can't read it.
//! Disable with `ORBIT_NO_LOCAL_JOIN=1`.

use crate::agent::Core;
use orbit_core::DeviceKind;
use serde::Serialize;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const FILE_NAME: &str = "local-join.json";
/// Token lifetime; the file is refreshed well before it runs out.
const TTL_SECS: u64 = 15 * 60;
const CHECK_EVERY: Duration = Duration::from_secs(20);
/// Reissue when less than this much lifetime is left.
const REFRESH_BEFORE_MS: i64 = 5 * 60 * 1000;

#[derive(Serialize)]
struct LocalJoin<'a> {
    /// `orbit1.` join token for a client device, dialing this node over loopback.
    token: &'a str,
    expires_ms: i64,
    node: &'a str,
    owner_key: &'a str,
}

pub fn path(home: &Path) -> PathBuf {
    home.join(FILE_NAME)
}

/// Loopback address for `listen` (or the listen address itself when it is bound to one IP).
fn dial_addr(listen: SocketAddr) -> String {
    if listen.ip().is_unspecified() || listen.ip().is_loopback() {
        format!("127.0.0.1:{}", listen.port())
    } else {
        listen.to_string()
    }
}

pub(crate) async fn run(core: Arc<Core>, listen: SocketAddr) {
    if core.owner.is_none() || std::env::var("ORBIT_NO_LOCAL_JOIN").is_ok_and(|v| v == "1") {
        return;
    }
    let file = path(&core.paths.home);
    let addr = dial_addr(listen);
    // (secret hash, expires) of the token currently in the file.
    let mut current: Option<(String, i64)> = None;
    loop {
        let stale = match &current {
            None => true,
            Some((hash, expires)) => {
                let h = hash.clone();
                let used = core
                    .store
                    .with(move |c| {
                        Ok(c.query_row(
                            "SELECT used_ms FROM agent_enroll_tokens WHERE secret_hash=?1",
                            [h],
                            |r| r.get::<_, i64>(0),
                        )
                        .unwrap_or(1))
                    })
                    .await
                    .unwrap_or(1);
                used != 0 || *expires - orbit_core::now_ms() < REFRESH_BEFORE_MS
            }
        };
        if stale {
            match core
                .issue_token("Mac app", DeviceKind::Client, TTL_SECS, Some(addr.clone()))
                .await
            {
                Ok(t) => {
                    let owner_key = t.owner_key.clone();
                    let body = LocalJoin {
                        token: &t.encode(),
                        expires_ms: t.expires_ms,
                        node: &core.node_name,
                        owner_key: &owner_key,
                    };
                    match write_private(
                        &file,
                        &serde_json::to_vec_pretty(&body).unwrap_or_default(),
                    ) {
                        Ok(()) => {
                            if let Some((old, _)) = current.replace((t.secret_hash(), t.expires_ms))
                            {
                                // Drop the replaced token if nobody used it.
                                let _ = core
                                    .store
                                    .with(move |c| {
                                        c.execute("DELETE FROM agent_enroll_tokens WHERE secret_hash=?1 AND used_ms=0", [old])?;
                                        Ok(())
                                    })
                                    .await;
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, file = %file.display(), "could not write local join token")
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "could not issue local join token"),
            }
        }
        tokio::time::sleep(CHECK_EVERY).await;
    }
}

/// Writes `bytes` to `path` atomically with mode 0600.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dial_addr_prefers_loopback() {
        assert_eq!(dial_addr("0.0.0.0:7443".parse().unwrap()), "127.0.0.1:7443");
        assert_eq!(dial_addr("[::]:7443".parse().unwrap()), "127.0.0.1:7443");
        assert_eq!(
            dial_addr("100.64.0.2:7443".parse().unwrap()),
            "100.64.0.2:7443"
        );
    }

    #[test]
    fn written_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let p = path(dir.path());
        write_private(&p, b"{}").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
