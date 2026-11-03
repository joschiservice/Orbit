//! Push notifications for Orbit.
//!
//! * [`ApnsNotifier`]: Apple Push Notification service over HTTP/2 with an ES256
//!   provider token (JWT). Targets every enrolled, non-revoked client device with a
//!   `push_token`.
//! * [`LogNotifier`]: logs and keeps the last N notifications in memory (tests, nodes
//!   without APNs).
//! * [`MultiNotifier`]: fans a notification out to several notifiers.

use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use orbit_core::paths::Secrets;
use orbit_core::{
    DeviceKind, Notification, Notifier, NotifyReport, OrbitConfig, OrbitError, PushConfig, Result,
};
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use p256::pkcs8::DecodePrivateKey;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub const APNS_PRODUCTION: &str = "https://api.push.apple.com";
pub const APNS_SANDBOX: &str = "https://api.sandbox.push.apple.com";
/// Apple accepts provider tokens for up to 60 minutes; refresh well before that.
const JWT_TTL_SECS: i64 = 50 * 60;

pub type ConfigSnapshotFn = Arc<dyn Fn() -> Arc<OrbitConfig> + Send + Sync>;

// ---------------------------------------------------------------- JWT

/// Build an APNs provider token: `{"alg":"ES256","kid":key_id}.{"iss":team_id,"iat":iat}`
/// signed with the P-256 key from the `.p8` (PKCS#8 PEM) file.
pub fn build_jwt(
    key_pem: &str,
    key_id: &str,
    team_id: &str,
    iat_secs: i64,
) -> anyhow::Result<String> {
    let key = SigningKey::from_pkcs8_pem(key_pem.trim())
        .map_err(|e| anyhow::anyhow!("invalid APNs key: {e}"))?;
    let header = serde_json::json!({ "alg": "ES256", "kid": key_id });
    let claims = serde_json::json!({ "iss": team_id, "iat": iat_secs });
    let signing_input = format!(
        "{}.{}",
        B64.encode(header.to_string()),
        B64.encode(claims.to_string())
    );
    let sig: Signature = key.sign(signing_input.as_bytes());
    Ok(format!("{signing_input}.{}", B64.encode(sig.to_bytes())))
}

/// APNs JSON payload for a notification.
pub fn build_payload(n: &Notification) -> serde_json::Value {
    let thread = thread_id(n);
    let mut v = serde_json::json!({
        "aps": {
            "alert": { "title": n.title, "body": n.body },
            "sound": "default",
            "thread-id": thread,
        }
    });
    if !n.url.is_empty() {
        v["url"] = serde_json::json!(n.url);
    }
    if !n.task_id.is_empty() {
        v["task_id"] = serde_json::json!(n.task_id);
    }
    v
}

fn thread_id(n: &Notification) -> String {
    if !n.thread.is_empty() {
        n.thread.clone()
    } else if !n.task_id.is_empty() {
        format!("task-{}", n.task_id)
    } else {
        "orbit".into()
    }
}

/// A device that should receive pushes.
#[derive(Debug, Clone, PartialEq)]
pub struct PushTarget {
    pub device_id: String,
    pub name: String,
    pub token: String,
    /// "sandbox" | "production"
    pub env: String,
}

/// All enrolled, non-revoked client devices with a push token.
pub fn push_targets(cfg: &OrbitConfig) -> Vec<PushTarget> {
    cfg.devices
        .iter()
        .filter(|(_, d)| {
            d.kind == DeviceKind::Client && !d.revoked && !d.push_token.trim().is_empty()
        })
        .map(|(id, d)| PushTarget {
            device_id: id.clone(),
            name: d.name.clone(),
            token: d.push_token.trim().to_string(),
            env: if d.push_env.is_empty() {
                "production".into()
            } else {
                d.push_env.clone()
            },
        })
        .collect()
}

fn push_configured(p: &PushConfig) -> bool {
    !p.apns_team_id.is_empty()
        && !p.apns_key_id.is_empty()
        && !p.apns_topic.is_empty()
        && !p.apns_key_secret.is_empty()
}

// ---------------------------------------------------------------- APNs

struct CachedJwt {
    key_id: String,
    team_id: String,
    issued_secs: i64,
    token: String,
}

pub struct ApnsNotifier {
    config: ConfigSnapshotFn,
    secrets: Arc<Secrets>,
    http: reqwest::Client,
    production_url: String,
    sandbox_url: String,
    jwt: Mutex<Option<CachedJwt>>,
}

impl ApnsNotifier {
    pub fn new(config: ConfigSnapshotFn, secrets: Arc<Secrets>) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .pool_idle_timeout(std::time::Duration::from_secs(600))
            .build()?;
        Ok(ApnsNotifier {
            config,
            secrets,
            http,
            production_url: APNS_PRODUCTION.into(),
            sandbox_url: APNS_SANDBOX.into(),
            jwt: Mutex::new(None),
        })
    }

    /// Override the APNs endpoints (tests, proxies).
    pub fn with_base_urls(
        mut self,
        production: impl Into<String>,
        sandbox: impl Into<String>,
    ) -> Self {
        self.production_url = production.into();
        self.sandbox_url = sandbox.into();
        self
    }

    fn token(&self, push: &PushConfig, now_secs: i64) -> anyhow::Result<String> {
        let mut guard = self.jwt.lock().unwrap();
        if let Some(c) = guard.as_ref() {
            if c.key_id == push.apns_key_id
                && c.team_id == push.apns_team_id
                && now_secs - c.issued_secs < JWT_TTL_SECS
            {
                return Ok(c.token.clone());
            }
        }
        let pem = self
            .secrets
            .get_or_env(&push.apns_key_secret)
            .ok_or_else(|| {
                anyhow::anyhow!("APNs key secret '{}' not found", push.apns_key_secret)
            })?;
        let token = build_jwt(&pem, &push.apns_key_id, &push.apns_team_id, now_secs)?;
        *guard = Some(CachedJwt {
            key_id: push.apns_key_id.clone(),
            team_id: push.apns_team_id.clone(),
            issued_secs: now_secs,
            token: token.clone(),
        });
        Ok(token)
    }

    fn invalidate_token(&self) {
        *self.jwt.lock().unwrap() = None;
    }

    async fn send_one(
        &self,
        push: &PushConfig,
        jwt: &str,
        target: &PushTarget,
        n: &Notification,
        payload: &serde_json::Value,
    ) -> std::result::Result<(), (u16, String)> {
        let base = if target.env == "sandbox" {
            &self.sandbox_url
        } else {
            &self.production_url
        };
        let url = format!("{}/3/device/{}", base.trim_end_matches('/'), target.token);
        let thread = thread_id(n);
        let mut collapse = thread.clone();
        collapse.truncate(64);
        let resp = self
            .http
            .post(&url)
            .header("authorization", format!("bearer {jwt}"))
            .header("apns-topic", &push.apns_topic)
            .header("apns-push-type", "alert")
            .header("apns-priority", "10")
            .header("apns-collapse-id", collapse)
            .header("apns-thread-id", thread)
            .json(payload)
            .send()
            .await
            .map_err(|e| (0u16, format!("request failed: {e}")))?;
        let status = resp.status().as_u16();
        if status == 200 {
            return Ok(());
        }
        let body = resp.text().await.unwrap_or_default();
        let reason = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("reason").and_then(|r| r.as_str()).map(String::from))
            .unwrap_or(body);
        Err((status, reason))
    }
}

#[async_trait]
impl Notifier for ApnsNotifier {
    async fn notify(&self, n: Notification) -> Result<NotifyReport> {
        let cfg = (self.config)();
        let push = &cfg.push;
        let mut report = NotifyReport::default();
        if !push_configured(push) {
            report.errors.push("push not configured".into());
            return Ok(report);
        }
        let targets = push_targets(&cfg);
        if targets.is_empty() {
            report.errors.push("no devices registered for push".into());
            return Ok(report);
        }
        let jwt = match self.token(push, orbit_core::now_ms() / 1000) {
            Ok(t) => t,
            Err(e) => {
                report.failed = targets.len() as u32;
                report.errors.push(format!("{e:#}"));
                return Ok(report);
            }
        };
        let payload = build_payload(&n);
        for t in &targets {
            match self.send_one(push, &jwt, t, &n, &payload).await {
                Ok(()) => report.delivered += 1,
                Err((status, reason)) => {
                    report.failed += 1;
                    if status == 410 {
                        tracing::warn!(device = %t.name, "APNs token unregistered (410)");
                        report
                            .errors
                            .push(format!("{}: 410 Unregistered ({reason})", t.name));
                    } else {
                        if status == 403 && reason.contains("Token") {
                            // ExpiredProviderToken / InvalidProviderToken: mint a new JWT next time.
                            self.invalidate_token();
                        }
                        tracing::warn!(device = %t.name, status, %reason, "APNs delivery failed");
                        report.errors.push(format!("{}: {status} {reason}", t.name));
                    }
                }
            }
        }
        Ok(report)
    }
}

// ---------------------------------------------------------------- log / multi

/// Logs notifications and keeps the most recent `capacity` in memory.
pub struct LogNotifier {
    capacity: usize,
    recent: Mutex<VecDeque<Notification>>,
}

impl Default for LogNotifier {
    fn default() -> Self {
        Self::new(100)
    }
}

impl LogNotifier {
    pub fn new(capacity: usize) -> Self {
        LogNotifier {
            capacity: capacity.max(1),
            recent: Mutex::new(VecDeque::new()),
        }
    }
    /// Oldest first.
    pub fn recent(&self) -> Vec<Notification> {
        self.recent.lock().unwrap().iter().cloned().collect()
    }
    pub fn clear(&self) {
        self.recent.lock().unwrap().clear();
    }
}

#[async_trait]
impl Notifier for LogNotifier {
    async fn notify(&self, n: Notification) -> Result<NotifyReport> {
        tracing::info!(title = %n.title, body = %n.body, url = %n.url, task = %n.task_id, "notification");
        let mut q = self.recent.lock().unwrap();
        q.push_back(n);
        while q.len() > self.capacity {
            q.pop_front();
        }
        Ok(NotifyReport {
            delivered: 1,
            failed: 0,
            errors: vec![],
        })
    }
}

/// Delivers to every inner notifier and merges the reports.
pub struct MultiNotifier {
    inner: Vec<Arc<dyn Notifier>>,
}

impl MultiNotifier {
    pub fn new(inner: Vec<Arc<dyn Notifier>>) -> Self {
        MultiNotifier { inner }
    }
}

#[async_trait]
impl Notifier for MultiNotifier {
    async fn notify(&self, n: Notification) -> Result<NotifyReport> {
        let mut total = NotifyReport::default();
        let mut last_err: Option<OrbitError> = None;
        for x in &self.inner {
            match x.notify(n.clone()).await {
                Ok(r) => {
                    total.delivered += r.delivered;
                    total.failed += r.failed;
                    total.errors.extend(r.errors);
                }
                Err(e) => {
                    total.errors.push(e.message.clone());
                    last_err = Some(e);
                }
            }
        }
        match last_err {
            Some(e) if total.delivered == 0 && total.failed == 0 && self.inner.len() == 1 => Err(e),
            _ => Ok(total),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use orbit_core::Device;
    use p256::ecdsa::{signature::Verifier, VerifyingKey};
    use p256::pkcs8::{EncodePrivateKey, LineEnding};

    fn gen_pem() -> (String, VerifyingKey) {
        let sk = SigningKey::random(&mut rand::rngs::OsRng);
        let pem = sk.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
        (pem, *sk.verifying_key())
    }

    #[test]
    fn jwt_is_valid_es256() {
        let (pem, vk) = gen_pem();
        let jwt = build_jwt(&pem, "KEY123", "TEAM456", 1_700_000_000).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value =
            serde_json::from_slice(&B64.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header, serde_json::json!({"alg":"ES256","kid":"KEY123"}));
        let claims: serde_json::Value =
            serde_json::from_slice(&B64.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(
            claims,
            serde_json::json!({"iss":"TEAM456","iat":1_700_000_000})
        );
        let sig_bytes = B64.decode(parts[2]).unwrap();
        assert_eq!(sig_bytes.len(), 64, "ES256 JWS signatures are raw r||s");
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        vk.verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
            .unwrap();
    }

    #[test]
    fn jwt_rejects_bad_key() {
        assert!(build_jwt("not a key", "k", "t", 0).is_err());
    }

    #[test]
    fn payload_shape() {
        let n = Notification {
            title: "Back in stock".into(),
            body: "+ In stock".into(),
            url: "https://shop.example/item".into(),
            task_id: "t1".into(),
            thread: String::new(),
        };
        let p = build_payload(&n);
        assert_eq!(
            p,
            serde_json::json!({
                "aps": {"alert": {"title": "Back in stock", "body": "+ In stock"}, "sound": "default", "thread-id": "task-t1"},
                "url": "https://shop.example/item",
                "task_id": "t1"
            })
        );
        let p2 = build_payload(&Notification {
            title: "x".into(),
            ..Default::default()
        });
        assert_eq!(p2["aps"]["thread-id"], "orbit");
        assert!(p2.get("url").is_none());
    }

    fn device(name: &str, kind: DeviceKind, token: &str, env: &str, revoked: bool) -> Device {
        Device {
            name: name.into(),
            kind,
            push_token: token.into(),
            push_env: env.into(),
            revoked,
            ..Default::default()
        }
    }

    fn config_with_devices() -> OrbitConfig {
        let mut cfg = OrbitConfig::default();
        cfg.devices.insert(
            "a".into(),
            device("iphone", DeviceKind::Client, "tok-ok", "production", false),
        );
        cfg.devices.insert(
            "b".into(),
            device("ipad", DeviceKind::Client, "tok-gone", "sandbox", false),
        );
        cfg.devices.insert(
            "c".into(),
            device("old", DeviceKind::Client, "tok-rev", "", true),
        );
        cfg.devices.insert(
            "d".into(),
            device("mac-node", DeviceKind::Node, "tok-node", "", false),
        );
        cfg.devices.insert(
            "e".into(),
            device("watch", DeviceKind::Client, "", "", false),
        );
        cfg
    }

    #[test]
    fn target_selection() {
        let t = push_targets(&config_with_devices());
        let names: Vec<_> = t.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, vec!["iphone", "ipad"]);
        assert_eq!(t[0].env, "production");
        assert_eq!(t[1].env, "sandbox");
    }

    #[tokio::test]
    async fn not_configured_is_soft_error() {
        let cfg = Arc::new(config_with_devices());
        let n =
            ApnsNotifier::new(Arc::new(move || cfg.clone()), Arc::new(Secrets::default())).unwrap();
        let r = n
            .notify(Notification {
                title: "x".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(r.delivered, 0);
        assert_eq!(r.errors, vec!["push not configured".to_string()]);
    }

    /// (endpoint label, device token, headers, body)
    type Request = (String, String, HeaderMap, serde_json::Value);

    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<Request>>>);

    async fn spawn_mock(seen: Seen, label: &'static str) -> String {
        let app = axum::Router::new()
            .route(
                "/3/device/{token}",
                post(
                    move |State(seen): State<Seen>,
                          Path(token): Path<String>,
                          headers: HeaderMap,
                          body: String| async move {
                        let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                        seen.0
                            .lock()
                            .unwrap()
                            .push((label.to_string(), token.clone(), headers, v));
                        if token == "tok-gone" {
                            (
                                StatusCode::GONE,
                                r#"{"reason":"Unregistered","timestamp":1}"#.to_string(),
                            )
                        } else {
                            (StatusCode::OK, String::new())
                        }
                    },
                ),
            )
            .with_state(seen);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn delivers_via_http_and_handles_410() {
        let (pem, vk) = gen_pem();
        let mut cfg = config_with_devices();
        cfg.push = PushConfig {
            apns_team_id: "TEAM".into(),
            apns_key_id: "KID".into(),
            apns_topic: "dev.orbit.app".into(),
            apns_key_secret: "apns_key".into(),
        };
        let cfg = Arc::new(cfg);
        let mut secrets = Secrets::default();
        secrets.insert("apns_key", pem);
        let seen = Seen::default();
        let prod = spawn_mock(seen.clone(), "prod").await;
        let sandbox = spawn_mock(seen.clone(), "sandbox").await;
        let notifier = ApnsNotifier::new(Arc::new(move || cfg.clone()), Arc::new(secrets))
            .unwrap()
            .with_base_urls(prod, sandbox);

        let n = Notification {
            title: "Hello".into(),
            body: "World".into(),
            url: "orbit://x".into(),
            task_id: "t9".into(),
            thread: "".into(),
        };
        let r = notifier.notify(n.clone()).await.unwrap();
        assert_eq!(r.delivered, 1);
        assert_eq!(r.failed, 1);
        assert_eq!(r.errors.len(), 1);
        assert!(r.errors[0].contains("410 Unregistered"), "{:?}", r.errors);

        let seen = seen.0.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        let ok = seen.iter().find(|s| s.1 == "tok-ok").unwrap();
        assert_eq!(ok.0, "prod");
        let gone = seen.iter().find(|s| s.1 == "tok-gone").unwrap();
        assert_eq!(gone.0, "sandbox");
        let h = &ok.2;
        assert_eq!(h["apns-topic"], "dev.orbit.app");
        assert_eq!(h["apns-push-type"], "alert");
        assert_eq!(h["apns-priority"], "10");
        assert_eq!(h["apns-thread-id"], "task-t9");
        assert_eq!(h["apns-collapse-id"], "task-t9");
        assert_eq!(ok.3, build_payload(&n));
        // Bearer token verifies with the generated key.
        let auth = h["authorization"]
            .to_str()
            .unwrap()
            .strip_prefix("bearer ")
            .unwrap()
            .to_string();
        let parts: Vec<&str> = auth.split('.').collect();
        let sig = Signature::from_slice(&B64.decode(parts[2]).unwrap()).unwrap();
        vk.verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
            .unwrap();
        // Same JWT reused within the TTL (both requests used the cached token).
        assert_eq!(ok.2["authorization"], gone.2["authorization"]);
    }

    #[tokio::test]
    async fn log_and_multi() {
        let a = Arc::new(LogNotifier::new(2));
        let b = Arc::new(LogNotifier::default());
        let m = MultiNotifier::new(vec![a.clone(), b.clone()]);
        for i in 0..3 {
            let r = m
                .notify(Notification {
                    title: format!("n{i}"),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(r.delivered, 2);
        }
        let titles: Vec<_> = a.recent().into_iter().map(|n| n.title).collect();
        assert_eq!(titles, vec!["n1", "n2"]);
        assert_eq!(b.recent().len(), 3);
    }
}
