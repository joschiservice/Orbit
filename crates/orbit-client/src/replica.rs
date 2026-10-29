//! The local config replica: `orbit_config::ConfigLog` (Automerge), or the JSON
//! compatibility log while agents still run `orbit_agent::devconfig`.

use crate::compat;
use orbit_core::{ConfigStore, DeviceKey, SignedChange};
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplicaKind {
    Automerge,
    Json,
}

impl ReplicaKind {
    /// JSON-bodied changes come from the compatibility log; anything else (Automerge
    /// binary changes, or an empty pull) uses the real log.
    pub fn detect(changes: &[SignedChange]) -> ReplicaKind {
        if changes.iter().any(|c| c.change.first() == Some(&b'{')) {
            ReplicaKind::Json
        } else {
            ReplicaKind::Automerge
        }
    }
}

pub(crate) fn open_existing(dir: &Path, key: &DeviceKey) -> anyhow::Result<Option<Arc<dyn ConfigStore>>> {
    if orbit_config::ConfigLog::exists(dir) {
        return Ok(Some(Arc::new(orbit_config::ConfigLog::open(dir, key.clone())?)));
    }
    if compat::ConfigLog::exists(dir) {
        return Ok(Some(Arc::new(compat::ConfigLog::open(dir, key.clone())?)));
    }
    Ok(None)
}

pub(crate) fn create_joining(
    kind: ReplicaKind,
    dir: &Path,
    key: &DeviceKey,
    owner_key: &str,
) -> anyhow::Result<Arc<dyn ConfigStore>> {
    // A previous half-finished join may have left files behind.
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    Ok(match kind {
        ReplicaKind::Automerge => Arc::new(orbit_config::ConfigLog::create_joining(dir, key.clone(), owner_key)?),
        ReplicaKind::Json => Arc::new(compat::ConfigLog::create_joining(dir, key.clone(), owner_key)?),
    })
}
