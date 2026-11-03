//! The local config replica (`orbit_config::ConfigLog`).

use orbit_core::{ConfigStore, DeviceKey};
use std::path::Path;
use std::sync::Arc;

pub(crate) fn open_existing(
    dir: &Path,
    key: &DeviceKey,
) -> anyhow::Result<Option<Arc<dyn ConfigStore>>> {
    if orbit_config::ConfigLog::exists(dir) {
        return Ok(Some(Arc::new(orbit_config::ConfigLog::open(
            dir,
            key.clone(),
        )?)));
    }
    Ok(None)
}

pub(crate) fn create_joining(
    dir: &Path,
    key: &DeviceKey,
    owner_key: &str,
) -> anyhow::Result<Arc<dyn ConfigStore>> {
    // A previous half-finished join may have left files behind.
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    Ok(Arc::new(orbit_config::ConfigLog::create_joining(
        dir,
        key.clone(),
        owner_key,
    )?))
}
