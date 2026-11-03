//! Device enrollment: join tokens and owner-signed enrollment / revocation edits.

use crate::ConfigLog;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use orbit_core::{
    enrollment_message, revocation_message, ConfigEdit, ConfigStore, Device, DeviceId, DeviceKey,
    DeviceKind, EditOp, OrbitError,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const TOKEN_PREFIX: &str = "orbit1.";

/// Token string: "orbit1." + base64url(JSON of the fields)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinToken {
    /// Address ("host:port") of the node that issued the token.
    pub addr: String,
    /// DeviceId of the issuing node (pin its TLS key).
    pub node_device_id: String,
    /// Owner public key the joiner pins.
    pub owner_key: String,
    /// Random one-time secret (base64url, 32 bytes).
    pub secret: String,
    /// Name and kind the device will be enrolled as.
    pub name: String,
    pub kind: DeviceKind,
    pub expires_ms: i64,
}

impl JoinToken {
    pub fn encode(&self) -> String {
        format!(
            "{TOKEN_PREFIX}{}",
            B64.encode(serde_json::to_vec(self).expect("token json"))
        )
    }

    pub fn decode(s: &str) -> anyhow::Result<JoinToken> {
        let body = s
            .trim()
            .strip_prefix(TOKEN_PREFIX)
            .ok_or_else(|| anyhow::anyhow!("not an orbit join token"))?;
        let bytes = B64
            .decode(body)
            .map_err(|e| anyhow::anyhow!("malformed join token: {e}"))?;
        serde_json::from_slice(&bytes).map_err(|e| anyhow::anyhow!("malformed join token: {e}"))
    }

    /// sha256 hex of the secret (what the issuing node stores).
    pub fn secret_hash(&self) -> String {
        hex::encode(Sha256::digest(self.secret.as_bytes()))
    }

    pub fn is_expired_at(&self, now_ms: i64) -> bool {
        now_ms >= self.expires_ms
    }

    pub fn is_expired(&self) -> bool {
        self.is_expired_at(orbit_core::now_ms())
    }
}

/// New token with a random 32-byte secret, valid for `ttl_secs`.
pub fn new_token(
    owner: &DeviceKey,
    addr: &str,
    node_device_id: &DeviceId,
    name: &str,
    kind: DeviceKind,
    ttl_secs: u64,
) -> JoinToken {
    let mut secret = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut secret);
    JoinToken {
        addr: addr.to_string(),
        node_device_id: node_device_id.0.clone(),
        owner_key: owner.id().0,
        secret: B64.encode(secret),
        name: name.to_string(),
        kind,
        expires_ms: orbit_core::now_ms() + (ttl_secs as i64).saturating_mul(1000),
    }
}

/// Owner signature (base64url) over `enrollment_message(id, name, kind)`.
pub fn sign_enrollment(owner: &DeviceKey, id: &DeviceId, name: &str, kind: DeviceKind) -> String {
    B64.encode(owner.sign(&enrollment_message(id, name, kind)))
}

/// Owner signature (base64url) over `revocation_message(id)`.
pub fn sign_revocation(owner: &DeviceKey, id: &DeviceId) -> String {
    B64.encode(owner.sign(&revocation_message(id)))
}

/// Owner-signed edit adding/updating the device at `devices.<id>` (fills
/// enrollment_sig, enrolled_at). Authored by the log's own device.
pub fn enroll_device(
    log: &ConfigLog,
    owner: &DeviceKey,
    id: &DeviceId,
    mut device: Device,
) -> orbit_core::Result<()> {
    if owner.id().0 != log.owner_key() {
        return Err(OrbitError::denied("key is not this Orbit's owner key"));
    }
    device.enrollment_sig = sign_enrollment(owner, id, &device.name, device.kind);
    if device.enrolled_at == 0 {
        device.enrolled_at = orbit_core::now_ms();
    }
    device.revoked = false;
    device.revocation_sig.clear();
    let message = format!("enroll {} ({})", device.name, id.short());
    log.edit(ConfigEdit {
        ops: vec![EditOp::Set {
            path: vec!["devices".into(), id.0.clone()],
            value: serde_json::to_value(&device)?,
        }],
        message,
    })
}

pub fn revoke_device(log: &ConfigLog, owner: &DeviceKey, id: &DeviceId) -> orbit_core::Result<()> {
    if owner.id().0 != log.owner_key() {
        return Err(OrbitError::denied("key is not this Orbit's owner key"));
    }
    let snap = log.snapshot();
    let dev = snap
        .device(id)
        .ok_or_else(|| OrbitError::not_found(format!("device {id} is not enrolled")))?;
    let path = |f: &str| vec!["devices".to_string(), id.0.clone(), f.to_string()];
    log.edit(ConfigEdit {
        ops: vec![
            EditOp::Set {
                path: path("revoked"),
                value: true.into(),
            },
            EditOp::Set {
                path: path("revocation_sig"),
                value: sign_revocation(owner, id).into(),
            },
        ],
        message: format!("revoke {} ({})", dev.name, id.short()),
    })
}
