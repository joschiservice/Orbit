//! Default notifier: APNs (when push is configured and the key secret exists on this
//! node) plus an in-memory [`LogNotifier`]. The APNs client is rebuilt when the push
//! config or the key secret changes, so `orbit push configure` needs no restart.

use async_trait::async_trait;
use orbit_core::paths::{Paths, Secrets};
use orbit_core::{ConfigStore, Notification, Notifier, NotifyReport, Result};
use orbit_push::{ApnsNotifier, LogNotifier, MultiNotifier};
use std::sync::{Arc, Mutex};

pub struct AgentNotifier {
    paths: Paths,
    config: Arc<dyn ConfigStore>,
    log: Arc<LogNotifier>,
    /// (fingerprint of push config + key, notifier)
    apns: Mutex<Option<(String, Arc<ApnsNotifier>)>>,
}

impl AgentNotifier {
    pub fn new(paths: Paths, config: Arc<dyn ConfigStore>) -> Self {
        AgentNotifier {
            paths,
            config,
            log: Arc::new(LogNotifier::new(100)),
            apns: Mutex::new(None),
        }
    }

    /// Recent notifications (all of them, delivered or not).
    pub fn log(&self) -> Arc<LogNotifier> {
        self.log.clone()
    }

    fn apns(&self) -> Option<Arc<ApnsNotifier>> {
        let cfg = self.config.snapshot();
        let p = &cfg.push;
        if p.apns_team_id.is_empty()
            || p.apns_key_id.is_empty()
            || p.apns_topic.is_empty()
            || p.apns_key_secret.is_empty()
        {
            return None;
        }
        let secrets = Secrets::load(&self.paths.secrets_toml()).unwrap_or_default();
        let key = secrets.get_or_env(&p.apns_key_secret)?;
        let fp = format!(
            "{}|{}|{}|{}|{}",
            p.apns_team_id,
            p.apns_key_id,
            p.apns_topic,
            p.apns_key_secret,
            hex::encode(<sha2::Sha256 as sha2::Digest>::digest(key.as_bytes()))
        );
        let mut g = self.apns.lock().unwrap();
        if let Some((f, n)) = g.as_ref() {
            if *f == fp {
                return Some(n.clone());
            }
        }
        let config = self.config.clone();
        match ApnsNotifier::new(Arc::new(move || config.snapshot()), Arc::new(secrets)) {
            Ok(n) => {
                let n = Arc::new(n);
                *g = Some((fp, n.clone()));
                Some(n)
            }
            Err(e) => {
                tracing::warn!("APNs notifier unavailable: {e:#}");
                None
            }
        }
    }
}

#[async_trait]
impl Notifier for AgentNotifier {
    async fn notify(&self, n: Notification) -> Result<NotifyReport> {
        let mut inner: Vec<Arc<dyn Notifier>> = vec![];
        if let Some(a) = self.apns() {
            inner.push(a);
        }
        inner.push(self.log.clone());
        MultiNotifier::new(inner).notify(n).await
    }
}
