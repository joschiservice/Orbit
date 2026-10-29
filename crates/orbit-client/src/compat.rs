//! Compatibility replica for agents that still run the temporary JSON config log
//! (`orbit_agent::devconfig`, a stand-in for `orbit-config`). Vendored verbatim
//! (minus genesis/enrollment helpers) so the client can sync with those agents.
//! The client picks this format only when the pulled changes are JSON; otherwise it
//! uses the real Automerge `orbit_config::ConfigLog`. Remove once every agent uses
//! `orbit-config`.

use orbit_core::{
    ChangeInfo, ConfigEdit, ConfigStore, Conflict, DeviceId, DeviceKey, EditOp,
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
    fn edit_as(&self, key: &DeviceKey, edit: ConfigEdit) -> orbit_core::Result<()> {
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

    #[allow(dead_code)]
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

