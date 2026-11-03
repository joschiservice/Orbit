//! JSON RPC methods (see ARCHITECTURE.md "Rpc methods") plus the pluggable registry.

use crate::agent::Core;
use crate::mesh::NodeStatus;
use orbit_config::enroll::{self, JoinToken};
use orbit_core::{
    ConfigEdit, Device, DeviceId, DeviceKind, EditOp, ErrorCode, OrbitError, Result, RpcCtx,
    SearchHit,
};
use orbit_net::PeerInfo;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

const DEFAULT_TOKEN_TTL_SECS: u64 = 3600;

fn params<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| OrbitError::invalid(format!("bad params: {e}")))
}

fn kind_str(k: DeviceKind) -> &'static str {
    match k {
        DeviceKind::Node => "node",
        DeviceKind::Client => "client",
    }
}

#[derive(Deserialize)]
struct CreateTokenParams {
    name: String,
    #[serde(default)]
    kind: DeviceKind,
    #[serde(default)]
    ttl_secs: Option<u64>,
}

#[derive(Deserialize)]
struct JoinParams {
    token: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    addrs: Vec<String>,
    #[serde(default)]
    os: String,
}

#[derive(Deserialize)]
struct SearchParams {
    #[serde(default)]
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}

impl Core {
    pub(crate) fn self_status(&self) -> NodeStatus {
        NodeStatus {
            device_id: self.key.id().0,
            name: self.node_name.clone(),
            online: true,
            anchor: self.is_anchor(),
            addrs: self.advertise.clone(),
            version: orbit_core::VERSION.into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            rtt_ms: Some(0.0),
            is_self: true,
        }
    }

    pub(crate) fn host(&self) -> String {
        let a = self.advertise.first().cloned().unwrap_or_default();
        match a.rsplit_once(':') {
            Some((h, _)) => h.trim_start_matches('[').trim_end_matches(']').to_string(),
            None => a,
        }
    }

    pub(crate) async fn rpc(
        &self,
        peer: &PeerInfo,
        from_node: bool,
        method: &str,
        params_v: Value,
    ) -> Result<Value> {
        match method {
            "node.info" => {
                let cfg = self.config.snapshot();
                Ok(json!({
                    "name": self.node_name,
                    "device_id": self.key.id().0,
                    "anchor": self.is_anchor(),
                    "addrs": self.advertise,
                    "os": std::env::consts::OS,
                    "arch": std::env::consts::ARCH,
                    "version": orbit_core::VERSION,
                    "uptime_secs": self.started.elapsed().as_secs(),
                    "owner_node": self.owner.is_some(),
                    "services": cfg.services_on(&self.node_name).count(),
                }))
            }
            // Agent extensions used by the CLI.
            "mesh.status" | "nodes.list" => {
                let mut nodes = vec![self.self_status()];
                nodes.extend(self.mesh.nodes());
                Ok(serde_json::to_value(nodes)?)
            }
            "intents.list" => {
                Ok(json!({ "intents": self.all_intents(), "events": self.all_events() }))
            }
            "metrics.history" => {
                let since = params_v
                    .get("since_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(orbit_core::now_ms() - 3600 * 1000);
                let limit = params_v.get("limit").and_then(Value::as_u64).unwrap_or(720) as usize;
                Ok(Value::Array(self.metrics_history(since, limit).await))
            }
            "glances.list" => {
                let mut out = vec![];
                for a in self.adapters() {
                    if let Ok(Some(g)) =
                        tokio::time::timeout(Duration::from_secs(5), a.glance()).await
                    {
                        out.push(g);
                    }
                }
                Ok(serde_json::to_value(out)?)
            }
            "search" => {
                let p: SearchParams = params(params_v)?;
                Ok(serde_json::to_value(
                    self.search(&p.query, p.limit.unwrap_or(20)).await,
                )?)
            }
            "config.get" => Ok(serde_json::to_value(&*self.config.snapshot())?),
            "config.edit" => {
                let edit: ConfigEdit = params(params_v)?;
                self.config.edit(edit)?;
                Ok(json!({}))
            }
            "config.conflicts" => Ok(serde_json::to_value(self.config.conflicts())?),
            "config.resolve" => {
                #[derive(Deserialize)]
                struct P {
                    path: Vec<String>,
                    value: Value,
                }
                let p: P = params(params_v)?;
                let message = format!("resolve {}", p.path.join("."));
                self.config.edit(ConfigEdit {
                    ops: vec![EditOp::Set {
                        path: p.path,
                        value: p.value,
                    }],
                    message,
                })?;
                Ok(json!({}))
            }
            "config.history" => {
                let limit = params_v.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
                Ok(serde_json::to_value(self.config.history(limit))?)
            }
            "config.known" => Ok(Value::Array(
                self.config
                    .known_hashes()
                    .iter()
                    .map(|h| Value::String(hex::encode(h)))
                    .collect(),
            )),
            "enroll.create_token" => self.create_token(params(params_v)?).await,
            "enroll.join" => self.join(peer, params(params_v)?).await,
            "enroll.revoke" => {
                let owner = self
                    .owner
                    .as_ref()
                    .ok_or_else(|| OrbitError::denied("this node does not hold owner.key"))?;
                let id = params_v
                    .get("device_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| OrbitError::invalid("missing device_id"))?;
                let id = DeviceId(id.to_string());
                if self.config.snapshot().device(&id).is_none() {
                    return Err(OrbitError::not_found(format!("unknown device {id}")));
                }
                enroll::revoke_device(&self.log, owner, &id)?;
                Ok(json!({}))
            }
            "push.register" => {
                let token = params_v
                    .get("token")
                    .and_then(Value::as_str)
                    .ok_or_else(|| OrbitError::invalid("missing token"))?;
                let env = params_v
                    .get("env")
                    .and_then(Value::as_str)
                    .unwrap_or("production");
                let id = &peer.device_id.0;
                self.config.edit(ConfigEdit {
                    ops: vec![
                        EditOp::Set {
                            path: vec!["devices".into(), id.clone(), "push_token".into()],
                            value: json!(token),
                        },
                        EditOp::Set {
                            path: vec!["devices".into(), id.clone(), "push_env".into()],
                            value: json!(env),
                        },
                    ],
                    message: "register push token".into(),
                })?;
                Ok(json!({}))
            }
            "models.status" => Ok(self.models_status().await),
            // Store the APNs .p8 key in this node's secrets.toml (sent to the anchor
            // by `orbit push configure`).
            "push.set_key" => {
                let pem = params_v
                    .get("pem")
                    .and_then(Value::as_str)
                    .filter(|p| p.contains("PRIVATE KEY"))
                    .ok_or_else(|| {
                        OrbitError::invalid("missing or invalid `pem` (.p8 contents)")
                    })?;
                let name = params_v
                    .get("secret")
                    .and_then(Value::as_str)
                    .unwrap_or("apns_key");
                let path = self.paths.secrets_toml();
                let mut secrets = orbit_core::paths::Secrets::load(&path)?;
                secrets.insert(name, pem);
                secrets.save(&path)?;
                Ok(json!({ "secret": name, "node": self.node_name }))
            }
            // Store an api.nasa.gov key in this node's secrets.toml (sent to the anchor
            // by `orbit nasa key`). The adapter picks it up when secrets.toml changes.
            // Install and start orbit-mail on this node (sent by `orbit mail setup`).
            "mail.setup" => {
                let bin = params_v
                    .get("bin")
                    .and_then(Value::as_str)
                    .map(String::from);
                let listen = params_v
                    .get("listen")
                    .and_then(Value::as_str)
                    .unwrap_or("127.0.0.1:7480")
                    .to_string();
                let print = params_v
                    .get("print")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let paths = self.paths.clone();
                let mut r = tokio::task::spawn_blocking(move || {
                    crate::mail_setup::setup(&paths, bin.as_deref(), &listen, print)
                })
                .await
                .map_err(|e| OrbitError::internal(e.to_string()))?
                .map_err(|e| OrbitError::internal(format!("{e:#}")))?;
                r["node"] = json!(self.node_name);
                Ok(r)
            }
            // Store mail account credentials in this node's secrets.toml (`mail_*` only;
            // sent by `orbit mail account add/rm` to the node running orbit-mail).
            "mail.set_secrets" => {
                let set = params_v
                    .get("secrets")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let remove: Vec<String> = params_v
                    .get("remove")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let names = crate::mail_setup::set_secrets(&self.paths, &set, &remove)
                    .map_err(|e| OrbitError::invalid(format!("{e:#}")))?;
                Ok(json!({ "node": self.node_name, "secrets": names, "removed": remove }))
            }
            "nasa.set_key" => {
                let key = params_v
                    .get("key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|k| {
                        !k.is_empty()
                            && k.len() <= 200
                            && k.chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    })
                    .ok_or_else(|| OrbitError::invalid("missing or invalid `key`"))?;
                let name = params_v
                    .get("secret")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("nasa_api_key");
                let path = self.paths.secrets_toml();
                let mut secrets = orbit_core::paths::Secrets::load(&path)?;
                secrets.insert(name, key);
                secrets.save(&path)?;
                Ok(json!({ "secret": name, "node": self.node_name }))
            }
            // Browse, install and remove apps on this node (see apps.rs).
            m if m.starts_with("apps.") => self.apps_rpc(m, params_v).await,
            _ => self.rpc_registry(peer, from_node, method, params_v).await,
        }
    }

    async fn rpc_registry(
        &self,
        peer: &PeerInfo,
        from_node: bool,
        method: &str,
        params_v: Value,
    ) -> Result<Value> {
        let handler = self
            .rpc_handlers
            .read()
            .unwrap()
            .iter()
            .find(|h| {
                h.methods()
                    .iter()
                    .any(|m| m == method || (m.ends_with('.') && method.starts_with(m.as_str())))
            })
            .cloned();
        if let Some(h) = handler {
            let ctx = RpcCtx {
                peer: peer.device_id.clone(),
                enrolled: peer.enrolled,
            };
            return h.call(&ctx, method, params_v).await;
        }
        // Clients may send anchor methods to any node: forward once.
        if !from_node && !self.is_anchor() {
            if let Ok(conn) = self.mesh.anchor_conn().await {
                return conn.rpc(method, params_v).await;
            }
        }
        Err(OrbitError::not_found(format!("unknown method {method}")))
    }

    async fn create_token(&self, p: CreateTokenParams) -> Result<Value> {
        let t = self
            .issue_token(
                &p.name,
                p.kind,
                p.ttl_secs.unwrap_or(DEFAULT_TOKEN_TTL_SECS),
                None,
            )
            .await?;
        Ok(json!({ "token": t.encode(), "expires_ms": t.expires_ms, "owner_key": t.owner_key }))
    }

    /// Issues a one-time join token (owner nodes only) and records its secret hash.
    /// `addr` overrides the address the joiner dials (default: first advertise address).
    pub(crate) async fn issue_token(
        &self,
        name: &str,
        kind: DeviceKind,
        ttl_secs: u64,
        addr: Option<String>,
    ) -> Result<JoinToken> {
        let owner = self
            .owner
            .as_ref()
            .ok_or_else(|| OrbitError::denied("this node does not hold owner.key"))?;
        if name.trim().is_empty() {
            return Err(OrbitError::invalid("name is required"));
        }
        let addr = match addr {
            Some(a) => a,
            None => self
                .advertise
                .first()
                .cloned()
                .ok_or_else(|| OrbitError::unavailable("this node has no advertise address"))?,
        };
        let t = enroll::new_token(owner, &addr, &self.key.id(), name, kind, ttl_secs);
        let hash = t.secret_hash();
        let (name, kind, expires) = (t.name.clone(), kind_str(t.kind).to_string(), t.expires_ms);
        self.store
            .with(move |c| {
                c.execute(
                    "INSERT INTO agent_enroll_tokens(secret_hash, name, kind, expires_ms, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![hash, name, kind, expires, orbit_core::now_ms()],
                )?;
                Ok(())
            })
            .await?;
        Ok(t)
    }

    async fn join(&self, peer: &PeerInfo, p: JoinParams) -> Result<Value> {
        let owner = self
            .owner
            .as_ref()
            .ok_or_else(|| OrbitError::unavailable("this node does not hold owner.key"))?;
        let t = JoinToken::decode(&p.token)
            .map_err(|e| OrbitError::invalid(format!("bad token: {e}")))?;
        if t.node_device_id != self.key.id().0 {
            return Err(OrbitError::invalid("token was issued by another node"));
        }
        if t.owner_key != owner.id().0 {
            return Err(OrbitError::invalid("token owner key does not match"));
        }
        let hash = hex::encode(Sha256::digest(t.secret.as_bytes()));
        let h2 = hash.clone();
        let row: Option<(String, String, i64, i64, String)> = self
            .store
            .with(move |c| {
                Ok(c.query_row(
                    "SELECT name, kind, expires_ms, used_ms, device_id FROM agent_enroll_tokens WHERE secret_hash=?1",
                    [h2],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?)
            })
            .await?;
        let Some((tname, tkind, expires_ms, used_ms, used_by)) = row else {
            return Err(OrbitError::new(
                ErrorCode::Unauthenticated,
                "unknown join token",
            ));
        };
        let device_id = peer.device_id.clone();
        if used_ms != 0 {
            if used_by == device_id.0 {
                return Ok(json!({ "owner_key": owner.id().0, "device_id": device_id.0 }));
            }
            return Err(OrbitError::new(
                ErrorCode::Unauthenticated,
                "join token was already used",
            ));
        }
        if expires_ms < orbit_core::now_ms() {
            return Err(OrbitError::new(
                ErrorCode::Unauthenticated,
                "join token expired",
            ));
        }
        let name = if p.name.trim().is_empty() {
            tname
        } else {
            p.name.trim().to_string()
        };
        let kind = if tkind == "client" {
            DeviceKind::Client
        } else {
            DeviceKind::Node
        };
        let cfg = self.config.snapshot();
        if cfg
            .devices
            .iter()
            .any(|(id, d)| id != &device_id.0 && !d.revoked && d.kind == kind && d.name == name)
        {
            return Err(OrbitError::new(
                ErrorCode::Conflict,
                format!("a {} named {name} already exists", kind_str(kind)),
            ));
        }
        let device = Device {
            name: name.clone(),
            kind,
            addrs: p.addrs,
            os: p.os,
            enrolled_at: orbit_core::now_ms(),
            ..Default::default()
        };
        enroll::enroll_device(&self.log, owner, &device_id, device)?;
        let id2 = device_id.0.clone();
        self.store
            .with(move |c| {
                c.execute(
                    "UPDATE agent_enroll_tokens SET used_ms=?1, device_id=?2 WHERE secret_hash=?3",
                    rusqlite::params![orbit_core::now_ms(), id2, hash],
                )?;
                Ok(())
            })
            .await?;
        tracing::info!(%name, device = %device_id.short(), kind = kind_str(kind), "device enrolled");
        Ok(json!({ "owner_key": owner.id().0, "device_id": device_id.0 }))
    }

    /// This node's services, intents and adapter results matching `query`.
    pub(crate) async fn search(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        let q = query.trim().to_lowercase();
        let mut hits = vec![];
        let cfg = self.config.snapshot();
        let host = self.host();
        let score = |name: &str, text: &str| -> Option<f64> {
            let n = name.to_lowercase();
            if q.is_empty() {
                Some(0.1)
            } else if n == q {
                Some(1.0)
            } else if n.starts_with(&q) {
                Some(0.8)
            } else if n.contains(&q) {
                Some(0.6)
            } else if text.to_lowercase().contains(&q) {
                Some(0.4)
            } else {
                None
            }
        };
        for s in cfg.services_on(&self.node_name) {
            if let Some(sc) = score(&s.name, &format!("{} {}", s.description, s.runtime.kind())) {
                hits.push(SearchHit {
                    id: format!("service:{}", s.name),
                    title: s.name.clone(),
                    snippet: if s.description.is_empty() {
                        format!("{} service on {}", s.runtime.kind(), s.node)
                    } else {
                        s.description.clone()
                    },
                    kind: "service".into(),
                    service: s.name.clone(),
                    node: s.node.clone(),
                    url: s.web_ui.replace("{host}", &host),
                    score: sc,
                    open_intent: String::new(),
                    open_input: Value::Null,
                });
            }
        }
        for d in self.local_intents().into_iter().filter(|d| !d.internal) {
            if let Some(sc) = score(&d.name, &format!("{} {}", d.title, d.description)) {
                hits.push(SearchHit {
                    id: format!("intent:{}", d.name),
                    title: d.title.clone(),
                    snippet: d.description.clone(),
                    kind: "intent".into(),
                    service: d.adapter.clone(),
                    node: self.node_name.clone(),
                    url: String::new(),
                    score: sc * 0.9,
                    open_intent: d.name.clone(),
                    open_input: json!({}),
                });
            }
        }
        if !q.is_empty() {
            for a in self.adapters() {
                match tokio::time::timeout(Duration::from_secs(8), a.search(query, limit)).await {
                    Ok(Ok(mut h)) => {
                        for hit in &mut h {
                            if hit.node.is_empty() {
                                hit.node = self.node_name.clone();
                            }
                        }
                        hits.extend(h)
                    }
                    Ok(Err(e)) => tracing::debug!(adapter = a.id(), "search failed: {}", e.message),
                    Err(_) => tracing::debug!(adapter = a.id(), "search timed out"),
                }
            }
        }
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(limit);
        hits
    }
}
