//! TEMPORARY stand-in for the `orbit-config` crate (Automerge signed config log),
//! which is developed in parallel. It mirrors that crate's public API so swapping is
//! only an import change (`use orbit_config::{ConfigLog, enroll}`).
//!
//! Implementation: an append-only set of signed changes, each a JSON body
//! `{ts_ms, author, message, ops}` hashed with SHA-256 and signed by its author.
//! The materialized `OrbitConfig` is the result of applying all changes ordered by
//! `(ts_ms, hash)` (last-writer-wins per path), so replicas that hold the same change
//! set converge. Sync is set reconciliation by hash, exactly like the real log.
//! Conflict detection is not implemented (always empty).

use orbit_core::{
    ChangeInfo, ConfigEdit, ConfigStore, Conflict, Device, DeviceId, DeviceKey, EditOp,
    MergeReport, OrbitConfig, OrbitError, SignedChange,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

const META: &str = "meta.json";
const CHANGES: &str = "changes.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChangeBody {
    ts_ms: i64,
    author: String,
    #[serde(default)]
    message: String,
    ops: Vec<EditOp>,
    #[serde(default)]
    nonce: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Meta {
    owner_key: String,
}

struct State {
    owner_key: String,
    changes: Vec<SignedChange>,
    hashes: HashSet<Vec<u8>>,
    config: Arc<OrbitConfig>,
}

pub struct ConfigLog {
    dir: PathBuf,
    device: DeviceKey,
    state: Mutex<State>,
    tx: watch::Sender<Arc<OrbitConfig>>,
}

fn body_of(c: &SignedChange) -> Option<ChangeBody> {
    serde_json::from_slice(&c.change).ok()
}

fn set_path(root: &mut Value, path: &[String], value: Value) {
    if path.is_empty() {
        *root = value;
        return;
    }
    if !root.is_object() {
        *root = Value::Object(Map::new());
    }
    let obj = root.as_object_mut().unwrap();
    if path.len() == 1 {
        obj.insert(path[0].clone(), value);
        return;
    }
    let child = obj
        .entry(path[0].clone())
        .or_insert_with(|| Value::Object(Map::new()));
    set_path(child, &path[1..], value);
}

fn delete_path(root: &mut Value, path: &[String]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut cur = root;
    for p in parents {
        match cur.get_mut(p) {
            Some(v) => cur = v,
            None => return,
        }
    }
    if let Some(o) = cur.as_object_mut() {
        o.remove(last);
    }
}

fn apply_ops(root: &mut Value, ops: &[EditOp]) {
    for op in ops {
        match op {
            EditOp::Set { path, value } => set_path(root, path, value.clone()),
            EditOp::Delete { path } => delete_path(root, path),
        }
    }
}

/// Apply all changes in deterministic order. Changes that would make the document
/// invalid are skipped.
fn materialize(owner_key: &str, changes: &[SignedChange]) -> OrbitConfig {
    let mut bodies: Vec<(i64, &Vec<u8>, ChangeBody)> = changes
        .iter()
        .filter_map(|c| body_of(c).map(|b| (b.ts_ms, &c.hash, b)))
        .collect();
    bodies.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    let mut root = serde_json::to_value(OrbitConfig {
        owner_key: owner_key.to_string(),
        ..Default::default()
    })
    .unwrap();
    for (_, _, b) in &bodies {
        let mut next = root.clone();
        apply_ops(&mut next, &b.ops);
        if serde_json::from_value::<OrbitConfig>(next.clone()).is_ok() {
            root = next;
        } else {
            tracing::warn!(
                "skipping config change that makes the document invalid: {}",
                b.message
            );
        }
    }
    let mut cfg: OrbitConfig = serde_json::from_value(root).unwrap_or_default();
    if cfg.owner_key.is_empty() {
        cfg.owner_key = owner_key.to_string();
    }
    cfg
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

impl ConfigLog {
    pub fn exists(dir: &Path) -> bool {
        dir.join(META).exists()
    }

    pub fn open(dir: &Path, device: DeviceKey) -> anyhow::Result<ConfigLog> {
        let meta: Meta = serde_json::from_slice(&std::fs::read(dir.join(META))?)?;
        let changes: Vec<SignedChange> = match std::fs::read(dir.join(CHANGES)) {
            Ok(b) => serde_json::from_slice(&b)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.into()),
        };
        Ok(Self::from_parts(dir, device, meta.owner_key, changes))
    }

    fn from_parts(
        dir: &Path,
        device: DeviceKey,
        owner_key: String,
        changes: Vec<SignedChange>,
    ) -> ConfigLog {
        let config = Arc::new(materialize(&owner_key, &changes));
        let hashes = changes.iter().map(|c| c.hash.clone()).collect();
        let (tx, _) = watch::channel(config.clone());
        ConfigLog {
            dir: dir.to_path_buf(),
            device,
            state: Mutex::new(State {
                owner_key,
                changes,
                hashes,
                config,
            }),
            tx,
        }
    }

    fn init_dir(dir: &Path, owner_key: &str) -> anyhow::Result<()> {
        std::fs::create_dir_all(dir)?;
        write_atomic(
            &dir.join(META),
            &serde_json::to_vec_pretty(&Meta {
                owner_key: owner_key.to_string(),
            })?,
        )?;
        write_atomic(&dir.join(CHANGES), b"[]")?;
        Ok(())
    }

    /// Genesis on the first node: pins owner key, enrolls `self_device` (owner-signed).
    pub fn create(
        dir: &Path,
        device: DeviceKey,
        owner: &DeviceKey,
        self_device: Device,
    ) -> anyhow::Result<ConfigLog> {
        let owner_key = owner.id().0;
        Self::init_dir(dir, &owner_key)?;
        let log = Self::from_parts(dir, device.clone(), owner_key.clone(), vec![]);
        log.edit_as(
            owner,
            ConfigEdit {
                ops: vec![EditOp::Set {
                    path: vec!["owner_key".into()],
                    value: Value::String(owner_key),
                }],
                message: "genesis".into(),
            },
        )?;
        enroll::enroll_device(&log, owner, &device.id(), self_device)?;
        Ok(log)
    }

    /// A joining device before its first pull: empty log that pins the owner public key.
    pub fn create_joining(
        dir: &Path,
        device: DeviceKey,
        owner_key: &str,
    ) -> anyhow::Result<ConfigLog> {
        Self::init_dir(dir, owner_key)?;
        Ok(Self::from_parts(dir, device, owner_key.to_string(), vec![]))
    }

    fn persist(&self, st: &State) -> orbit_core::Result<()> {
        let bytes = serde_json::to_vec(&st.changes)?;
        write_atomic(&self.dir.join(CHANGES), &bytes)?;
        Ok(())
    }

    fn rematerialize(&self, st: &mut State) {
        let cfg = Arc::new(materialize(&st.owner_key, &st.changes));
        if *cfg != *st.config {
            st.config = cfg.clone();
            self.tx.send_replace(cfg);
        }
    }

    /// Apply an edit signed by `key` (the device key, or the owner key for enrollment).
    pub(crate) fn edit_as(&self, key: &DeviceKey, edit: ConfigEdit) -> orbit_core::Result<()> {
        let mut st = self.state.lock().unwrap();
        // Validate against the current document first.
        let mut probe = serde_json::to_value(&*st.config)?;
        apply_ops(&mut probe, &edit.ops);
        serde_json::from_value::<OrbitConfig>(probe)
            .map_err(|e| OrbitError::invalid(format!("edit makes config invalid: {e}")))?;
        let last_ts = st
            .changes
            .iter()
            .filter_map(body_of)
            .map(|b| b.ts_ms)
            .max()
            .unwrap_or(0);
        let body = ChangeBody {
            // Strictly after everything we've seen so local edits always win locally.
            ts_ms: orbit_core::now_ms().max(last_ts + 1),
            author: key.id().0,
            message: edit.message,
            ops: edit.ops,
            nonce: uuid::Uuid::new_v4().to_string(),
        };
        let change = serde_json::to_vec(&body)?;
        let hash = Sha256::digest(&change).to_vec();
        let signature = key.sign(&hash);
        st.hashes.insert(hash.clone());
        st.changes.push(SignedChange {
            hash,
            change,
            author: key.id(),
            signature,
        });
        self.persist(&st)?;
        self.rematerialize(&mut st);
        Ok(())
    }

    pub fn owner_key(&self) -> String {
        self.state.lock().unwrap().owner_key.clone()
    }
}

impl ConfigStore for ConfigLog {
    fn snapshot(&self) -> Arc<OrbitConfig> {
        self.state.lock().unwrap().config.clone()
    }

    fn watch(&self) -> watch::Receiver<Arc<OrbitConfig>> {
        self.tx.subscribe()
    }

    fn edit(&self, edit: ConfigEdit) -> orbit_core::Result<()> {
        let key = self.device.clone();
        self.edit_as(&key, edit)
    }

    fn known_hashes(&self) -> Vec<Vec<u8>> {
        self.state
            .lock()
            .unwrap()
            .changes
            .iter()
            .map(|c| c.hash.clone())
            .collect()
    }

    fn missing_for(&self, known: &[Vec<u8>]) -> Vec<SignedChange> {
        let known: HashSet<&Vec<u8>> = known.iter().collect();
        self.state
            .lock()
            .unwrap()
            .changes
            .iter()
            .filter(|c| !known.contains(&c.hash))
            .cloned()
            .collect()
    }

    fn merge(&self, changes: Vec<SignedChange>) -> orbit_core::Result<MergeReport> {
        let mut st = self.state.lock().unwrap();
        let mut report = MergeReport::default();
        let mut pending: Vec<SignedChange> = Vec::new();
        for c in changes {
            if st.hashes.contains(&c.hash) {
                continue;
            }
            if Sha256::digest(&c.change).as_slice() != c.hash.as_slice() {
                report.rejected += 1;
                report.reasons.push("hash mismatch".into());
                continue;
            }
            if !c.author.verify(&c.hash, &c.signature) {
                report.rejected += 1;
                report
                    .reasons
                    .push(format!("bad signature from {}", c.author.short()));
                continue;
            }
            match body_of(&c) {
                Some(b) if b.author == c.author.0 => pending.push(c),
                _ => {
                    report.rejected += 1;
                    report.reasons.push("malformed change".into());
                }
            }
        }
        pending.sort_by_key(|c| body_of(c).map(|b| b.ts_ms).unwrap_or(0));
        // Accept iteratively: enrollment changes earlier in the batch authorize later ones.
        loop {
            let mut progressed = false;
            let mut rest = Vec::new();
            for c in pending {
                let ok = c.author.0 == st.owner_key || st.config.is_enrolled(&c.author);
                if ok {
                    st.hashes.insert(c.hash.clone());
                    st.changes.push(c);
                    report.accepted += 1;
                    progressed = true;
                    let cfg = Arc::new(materialize(&st.owner_key, &st.changes));
                    st.config = cfg;
                } else {
                    rest.push(c);
                }
            }
            pending = rest;
            if !progressed || pending.is_empty() {
                break;
            }
        }
        for c in pending {
            report.rejected += 1;
            report
                .reasons
                .push(format!("author {} is not enrolled", c.author.short()));
        }
        if report.accepted > 0 {
            self.persist(&st)?;
            let cfg = st.config.clone();
            self.tx.send_replace(cfg);
        }
        Ok(report)
    }

    fn conflicts(&self) -> Vec<Conflict> {
        vec![]
    }

    fn history(&self, limit: usize) -> Vec<ChangeInfo> {
        let st = self.state.lock().unwrap();
        let mut items: Vec<(ChangeBody, String)> = st
            .changes
            .iter()
            .filter_map(|c| body_of(c).map(|b| (b, hex::encode(&c.hash))))
            .collect();
        items.sort_by(|a, b| b.0.ts_ms.cmp(&a.0.ts_ms));
        items
            .into_iter()
            .take(limit)
            .map(|(b, hash)| {
                let author_name = if b.author == st.owner_key {
                    "owner".to_string()
                } else {
                    st.config
                        .devices
                        .get(&b.author)
                        .map(|d| d.name.clone())
                        .unwrap_or_default()
                };
                ChangeInfo {
                    hash,
                    author: b.author,
                    author_name,
                    ts_ms: b.ts_ms,
                    message: b.message,
                }
            })
            .collect()
    }

    fn device_id(&self) -> DeviceId {
        self.device.id()
    }
}

pub mod enroll {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use base64::Engine;
    use orbit_core::{enrollment_message, revocation_message, DeviceKind};
    use rand::RngCore;

    const PREFIX: &str = "orbit1.";

    /// Token string: "orbit1." + base64url(JSON {addr, node_device_id, owner_key, secret, name, kind, expires_ms})
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct JoinToken {
        pub addr: String,
        pub node_device_id: String,
        pub owner_key: String,
        pub secret: String,
        pub name: String,
        pub kind: DeviceKind,
        pub expires_ms: i64,
    }

    impl JoinToken {
        pub fn encode(&self) -> String {
            format!(
                "{PREFIX}{}",
                B64.encode(serde_json::to_vec(self).expect("token json"))
            )
        }
        pub fn decode(s: &str) -> anyhow::Result<JoinToken> {
            let body = s
                .trim()
                .strip_prefix(PREFIX)
                .ok_or_else(|| anyhow::anyhow!("not an orbit join token"))?;
            Ok(serde_json::from_slice(&B64.decode(body)?)?)
        }
    }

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
            expires_ms: orbit_core::now_ms() + (ttl_secs as i64) * 1000,
        }
    }

    /// Owner-signed edit adding the device to `devices.<id>`.
    pub fn enroll_device(
        log: &ConfigLog,
        owner: &DeviceKey,
        id: &DeviceId,
        mut device: Device,
    ) -> orbit_core::Result<()> {
        device.enrollment_sig =
            B64.encode(owner.sign(&enrollment_message(id, &device.name, device.kind)));
        if device.enrolled_at == 0 {
            device.enrolled_at = orbit_core::now_ms();
        }
        device.revoked = false;
        let value = serde_json::to_value(&device)?;
        log.edit_as(
            owner,
            ConfigEdit {
                ops: vec![EditOp::Set {
                    path: vec!["devices".into(), id.0.clone()],
                    value,
                }],
                message: format!("enroll {}", device.name),
            },
        )
    }

    pub fn revoke_device(
        log: &ConfigLog,
        owner: &DeviceKey,
        id: &DeviceId,
    ) -> orbit_core::Result<()> {
        let sig = B64.encode(owner.sign(&revocation_message(id)));
        log.edit_as(
            owner,
            ConfigEdit {
                ops: vec![
                    EditOp::Set {
                        path: vec!["devices".into(), id.0.clone(), "revoked".into()],
                        value: Value::Bool(true),
                    },
                    EditOp::Set {
                        path: vec!["devices".into(), id.0.clone(), "revocation_sig".into()],
                        value: Value::String(sig),
                    },
                ],
                message: format!("revoke {}", id.short()),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_core::DeviceKind;

    #[test]
    fn genesis_join_sync() {
        let a_dir = tempfile::tempdir().unwrap();
        let b_dir = tempfile::tempdir().unwrap();
        let owner = DeviceKey::generate();
        let a = DeviceKey::generate();
        let b = DeviceKey::generate();
        let la = ConfigLog::create(
            a_dir.path(),
            a.clone(),
            &owner,
            Device {
                name: "a".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(la.snapshot().is_enrolled(&a.id()));
        enroll::enroll_device(
            &la,
            &owner,
            &b.id(),
            Device {
                name: "b".into(),
                ..Default::default()
            },
        )
        .unwrap();

        let lb = ConfigLog::create_joining(b_dir.path(), b.clone(), &owner.id().0).unwrap();
        let r = lb.merge(la.missing_for(&lb.known_hashes())).unwrap();
        assert_eq!(r.rejected, 0);
        assert_eq!(lb.snapshot(), la.snapshot());

        lb.edit(ConfigEdit {
            ops: vec![EditOp::Set {
                path: vec!["push".into(), "apns_topic".into()],
                value: "x".into(),
            }],
            message: "t".into(),
        })
        .unwrap();
        la.merge(lb.missing_for(&la.known_hashes())).unwrap();
        assert_eq!(la.snapshot().push.apns_topic, "x");

        // Unenrolled author rejected.
        let c_dir = tempfile::tempdir().unwrap();
        let stranger =
            ConfigLog::create_joining(c_dir.path(), DeviceKey::generate(), &owner.id().0).unwrap();
        stranger
            .edit(ConfigEdit {
                ops: vec![EditOp::Set {
                    path: vec!["push".into(), "apns_topic".into()],
                    value: "evil".into(),
                }],
                message: String::new(),
            })
            .unwrap();
        let r = la.merge(stranger.missing_for(&[])).unwrap();
        assert_eq!(r.accepted, 0);
        assert_eq!(r.rejected, 1);

        // Reopen from disk.
        drop(la);
        let la = ConfigLog::open(a_dir.path(), a).unwrap();
        assert_eq!(la.snapshot().push.apns_topic, "x");
        assert!(la.history(10).len() >= 3);

        let t = enroll::new_token(
            &owner,
            "1.2.3.4:7443",
            &b.id(),
            "phone",
            DeviceKind::Client,
            600,
        );
        assert_eq!(enroll::JoinToken::decode(&t.encode()).unwrap(), t);

        // Invalid edit refused.
        assert!(lb
            .edit(ConfigEdit {
                ops: vec![EditOp::Set {
                    path: vec!["devices".into()],
                    value: "nope".into()
                }],
                message: String::new()
            })
            .is_err());
    }
}
