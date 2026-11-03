//! Replicated, signed config log.
//!
//! The config is an Automerge document whose JSON layout equals
//! `serde_json::to_value(OrbitConfig)`. Every local edit is exactly one Automerge
//! change whose actor id is the authoring device's ed25519 public key; the change hash
//! is signed with that key ([`SignedChange`]).
//!
//! ## Trust rules (applied to every change, local or remote, in causal order)
//!
//! * the bytes parse, their hash equals `SignedChange.hash`, the signature by `author`
//!   over the hash verifies, and the change's actor id equals the author's public key;
//! * all dependencies are accepted (otherwise the change waits in a pending set);
//! * the resulting `owner_key` equals the owner key pinned locally at create/join time;
//! * *genesis* (the state before the change has no `owner_key`): the author must be
//!   owner-enrolled in the state produced by the change itself;
//! * otherwise the author must be enrolled and not revoked in the state as of the
//!   change's dependencies, and the change must not write `owner_key`;
//! * a change may not un-revoke a validly revoked device.
//!
//! A `devices.<id>` entry counts only if its `enrollment_sig` is a valid owner signature
//! over `enrollment_message(id, name, kind)`; it is revoked iff `revocation_sig` is a
//! valid owner signature over `revocation_message(id)`. The materialized
//! [`ConfigStore::snapshot`] only contains validly enrolled devices, with `revoked`
//! normalized accordingly, so `OrbitConfig::is_enrolled` is trustworthy.
//!
//! ## Storage
//!
//! `<dir>/log.json` (written atomically via temp file + rename):
//! `{"version":1,"owner_key":"<b64url>","changes":[{"hash":"<hex>","change":"<b64url>",
//! "author":"<device id>","signature":"<b64url>"}]}` in causal (application) order.
//! On open the document is rebuilt from the changes, re-running all trust checks.

mod doc;
pub mod enroll;
pub mod rpc;

use automerge::transaction::CommitOptions;
use automerge::{ActorId, Automerge, Change, ChangeHash, ReadDoc, ROOT};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use orbit_core::{
    enrollment_message, revocation_message, ChangeInfo, ConfigEdit, ConfigStore, Conflict,
    ConflictValue, Device, DeviceId, DeviceKey, EditOp, MergeReport, OrbitConfig, OrbitError,
    SignedChange,
};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::watch;

const LOG_FILE: &str = "log.json";

// ---------------------------------------------------------------- trust helpers

fn decode_sig(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() {
        return None;
    }
    B64.decode(s).ok()
}

/// `enrollment_sig` of `dev` is a valid owner signature for `id`.
pub fn enrollment_valid(owner: &DeviceId, id: &str, dev: &Device) -> bool {
    let Some(sig) = decode_sig(&dev.enrollment_sig) else {
        return false;
    };
    owner.verify(
        &enrollment_message(&DeviceId(id.to_string()), &dev.name, dev.kind),
        &sig,
    )
}

/// `revocation_sig` of `dev` is a valid owner signature for `id`.
pub fn revocation_valid(owner: &DeviceId, id: &str, dev: &Device) -> bool {
    let Some(sig) = decode_sig(&dev.revocation_sig) else {
        return false;
    };
    owner.verify(&revocation_message(&DeviceId(id.to_string())), &sig)
}

fn lenient_map<T: serde::de::DeserializeOwned>(
    v: Option<&Json>,
    field: &str,
) -> BTreeMap<String, T> {
    let mut out = BTreeMap::new();
    if let Some(Json::Object(m)) = v {
        for (k, v) in m {
            match serde_json::from_value(v.clone()) {
                Ok(t) => {
                    out.insert(k.clone(), t);
                }
                Err(e) => {
                    tracing::warn!(%field, key = %k, error = %e, "skipping unreadable config entry")
                }
            }
        }
    }
    out
}

fn lenient_field<T: serde::de::DeserializeOwned + Default>(v: Option<&Json>) -> T {
    v.and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

/// JSON → `OrbitConfig`, skipping entries that fail to deserialize (e.g. a half-merged
/// tagged enum) instead of failing the whole config.
pub(crate) fn materialize(json: Json) -> OrbitConfig {
    if let Ok(c) = serde_json::from_value::<OrbitConfig>(json.clone()) {
        return c;
    }
    let o = json.as_object();
    let f = |k: &str| o.and_then(|o| o.get(k));
    OrbitConfig {
        owner_key: lenient_field(f("owner_key")),
        devices: lenient_map(f("devices"), "devices"),
        services: lenient_map(f("services"), "services"),
        adapters: lenient_map(f("adapters"), "adapters"),
        models: lenient_field(f("models")),
        tasks: lenient_map(f("tasks"), "tasks"),
        grants: lenient_map(f("grants"), "grants"),
        push: lenient_field(f("push")),
    }
}

/// Keep only owner-enrolled devices; `revoked` = valid owner revocation signature.
pub(crate) fn trusted(mut cfg: OrbitConfig, owner_key: &str) -> OrbitConfig {
    let owner = DeviceId(owner_key.to_string());
    cfg.devices.retain(|id, d| enrollment_valid(&owner, id, d));
    for (id, d) in cfg.devices.iter_mut() {
        d.revoked = revocation_valid(&owner, id, d);
    }
    cfg
}

fn short_hex(h: &[u8]) -> String {
    hex::encode(&h[..h.len().min(6)])
}

// ---------------------------------------------------------------- storage

#[derive(Serialize, Deserialize)]
struct StoredChange {
    hash: String,
    change: String,
    author: DeviceId,
    signature: String,
}

#[derive(Serialize, Deserialize)]
struct LogFile {
    version: u32,
    owner_key: String,
    changes: Vec<StoredChange>,
}

impl StoredChange {
    fn from_signed(sc: &SignedChange) -> Self {
        StoredChange {
            hash: hex::encode(&sc.hash),
            change: B64.encode(&sc.change),
            author: sc.author.clone(),
            signature: B64.encode(&sc.signature),
        }
    }
    fn to_signed(&self) -> anyhow::Result<SignedChange> {
        Ok(SignedChange {
            hash: hex::decode(&self.hash)?,
            change: B64.decode(&self.change)?,
            author: self.author.clone(),
            signature: B64.decode(&self.signature)?,
        })
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- the log

struct Entry {
    signed: SignedChange,
    ts_ms: i64,
    message: String,
}

/// A change that passed the cheap checks (parse, hash, signature, actor).
struct Candidate {
    signed: SignedChange,
    change: Change,
}

struct Inner {
    doc: Automerge,
    entries: Vec<Entry>,
    index: HashSet<ChangeHash>,
    pending: Vec<Candidate>,
    rejected: HashSet<ChangeHash>,
    /// Lenient materialization of the whole document (untrusted device entries included,
    /// used for author names).
    raw: OrbitConfig,
}

pub struct ConfigLog {
    dir: PathBuf,
    key: DeviceKey,
    owner_key: String,
    inner: Mutex<Inner>,
    tx: watch::Sender<Arc<OrbitConfig>>,
}

impl ConfigLog {
    pub fn exists(dir: &Path) -> bool {
        dir.join(LOG_FILE).exists()
    }

    fn empty(dir: &Path, device: DeviceKey, owner_key: String) -> ConfigLog {
        let doc = Automerge::new().with_actor(ActorId::from(device.public_bytes().as_slice()));
        let (tx, _) = watch::channel(Arc::new(OrbitConfig::default()));
        ConfigLog {
            dir: dir.to_path_buf(),
            key: device,
            owner_key,
            inner: Mutex::new(Inner {
                doc,
                entries: vec![],
                index: HashSet::new(),
                pending: vec![],
                rejected: HashSet::new(),
                raw: OrbitConfig::default(),
            }),
            tx,
        }
    }

    pub fn open(dir: &Path, device: DeviceKey) -> anyhow::Result<ConfigLog> {
        let path = dir.join(LOG_FILE);
        let file: LogFile = serde_json::from_slice(&std::fs::read(&path)?)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
        anyhow::ensure!(
            file.version == 1,
            "unsupported config log version {}",
            file.version
        );
        let log = ConfigLog::empty(dir, device, file.owner_key);
        let mut changes = Vec::with_capacity(file.changes.len());
        for c in &file.changes {
            changes.push(c.to_signed()?);
        }
        {
            let mut inner = log.lock();
            let report = log.merge_locked(&mut inner, changes);
            if report.rejected > 0 || !inner.pending.is_empty() {
                tracing::warn!(reasons = ?report.reasons, "config log: stored changes failed verification on load");
            }
            log.refresh(&mut inner);
        }
        Ok(log)
    }

    /// Genesis on the first node: pins owner key, sets owner_key and enrolls `self_device`
    /// (owner-signed) in one change authored by `device`.
    pub fn create(
        dir: &Path,
        device: DeviceKey,
        owner: &DeviceKey,
        mut self_device: Device,
    ) -> anyhow::Result<ConfigLog> {
        anyhow::ensure!(
            !Self::exists(dir),
            "config log already exists at {}",
            dir.display()
        );
        std::fs::create_dir_all(dir)?;
        let id = device.id();
        let owner_key = owner.id().0;
        self_device.enrollment_sig =
            enroll::sign_enrollment(owner, &id, &self_device.name, self_device.kind);
        if self_device.enrolled_at == 0 {
            self_device.enrolled_at = orbit_core::now_ms();
        }
        self_device.revoked = false;
        self_device.revocation_sig.clear();
        let mut cfg = OrbitConfig {
            owner_key: owner_key.clone(),
            ..Default::default()
        };
        cfg.devices.insert(id.0.clone(), self_device);
        let log = ConfigLog::empty(dir, device, owner_key);
        let Json::Object(top) = serde_json::to_value(&cfg)? else {
            unreachable!()
        };
        let ops = top
            .into_iter()
            .map(|(k, v)| EditOp::Set {
                path: vec![k],
                value: v,
            })
            .collect();
        log.edit(ConfigEdit {
            ops,
            message: "genesis".into(),
        })
        .map_err(|e| anyhow::anyhow!("genesis: {e}"))?;
        Ok(log)
    }

    /// A joining device before its first pull: empty log that pins the owner public key.
    pub fn create_joining(
        dir: &Path,
        device: DeviceKey,
        owner_key: &str,
    ) -> anyhow::Result<ConfigLog> {
        anyhow::ensure!(
            !Self::exists(dir),
            "config log already exists at {}",
            dir.display()
        );
        DeviceId(owner_key.to_string())
            .verifying_key()
            .map_err(|e| anyhow::anyhow!("invalid owner key: {e}"))?;
        std::fs::create_dir_all(dir)?;
        let log = ConfigLog::empty(dir, device, owner_key.to_string());
        {
            let inner = log.lock();
            log.persist(&inner).map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        Ok(log)
    }

    /// The pinned owner public key (base64url DeviceId string).
    pub fn owner_key(&self) -> String {
        self.owner_key.clone()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn persist(&self, inner: &Inner) -> Result<(), OrbitError> {
        let file = LogFile {
            version: 1,
            owner_key: self.owner_key.clone(),
            changes: inner
                .entries
                .iter()
                .map(|e| StoredChange::from_signed(&e.signed))
                .collect(),
        };
        let bytes = serde_json::to_vec(&file)?;
        std::fs::create_dir_all(&self.dir)?;
        write_atomic(&self.dir.join(LOG_FILE), &bytes)?;
        Ok(())
    }

    fn refresh(&self, inner: &mut Inner) {
        inner.raw = materialize(doc::root_json(&inner.doc, None));
        let snap = Arc::new(trusted(inner.raw.clone(), &self.owner_key));
        self.tx.send_replace(snap);
    }

    /// Cheap checks that need no document state.
    fn precheck(sc: SignedChange) -> Result<Candidate, String> {
        let change = Change::from_bytes(sc.change.clone())
            .map_err(|e| format!("unparseable change: {e}"))?;
        let hash = change.hash();
        if hash.0.as_slice() != sc.hash.as_slice() {
            return Err(format!("change {}: hash mismatch", short_hex(&sc.hash)));
        }
        if !sc.author.verify(&sc.hash, &sc.signature) {
            return Err(format!(
                "change {}: bad signature by {}",
                short_hex(&sc.hash),
                sc.author.short()
            ));
        }
        let author_bytes = sc
            .author
            .verifying_key()
            .map(|k| k.to_bytes().to_vec())
            .unwrap_or_default();
        if change.actor_id().to_bytes() != author_bytes.as_slice() {
            return Err(format!(
                "change {}: actor does not match author {}",
                short_hex(&sc.hash),
                sc.author.short()
            ));
        }
        Ok(Candidate { signed: sc, change })
    }

    /// Trust checks for `change`, already applied to `trial` (whose other changes are
    /// all accepted).
    fn check(&self, trial: &Automerge, change: &Change, author: &DeviceId) -> Result<(), String> {
        let deps: Vec<ChangeHash> = change.deps().to_vec();
        let head = [change.hash()];
        let hx = short_hex(&change.hash().0);
        let before = trusted(
            materialize(doc::root_json(trial, Some(&deps))),
            &self.owner_key,
        );
        let after = trusted(
            materialize(doc::root_json(trial, Some(&head))),
            &self.owner_key,
        );
        if after.owner_key != self.owner_key {
            return Err(format!(
                "change {hx}: owner_key {:?} does not match the pinned owner key",
                after.owner_key
            ));
        }
        if before.owner_key.is_empty() {
            if !after.is_enrolled(author) {
                return Err(format!(
                    "change {hx}: genesis author {} is not owner-enrolled",
                    author.short()
                ));
            }
        } else {
            if !before.is_enrolled(author) {
                return Err(format!(
                    "change {hx}: author {} is not an enrolled device",
                    author.short()
                ));
            }
            let ids = |h: &[ChangeHash]| -> Vec<String> {
                trial
                    .get_all_at(ROOT, "owner_key", h)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(_, id)| id.to_string())
                    .collect()
            };
            if ids(&deps) != ids(&head) {
                return Err(format!("change {hx}: modifies owner_key"));
            }
        }
        for (id, d) in &before.devices {
            if d.revoked && after.devices.get(id).map(|a| !a.revoked).unwrap_or(false) {
                return Err(format!("change {hx}: un-revokes device {id}"));
            }
        }
        Ok(())
    }

    fn accept(&self, inner: &mut Inner, trial: Automerge, cand: Candidate) {
        let hash = cand.change.hash();
        inner.doc = trial;
        inner.index.insert(hash);
        inner.entries.push(Entry {
            ts_ms: cand.change.timestamp(),
            message: cand.change.message().unwrap_or_default().to_string(),
            signed: cand.signed,
        });
    }

    fn merge_locked(&self, inner: &mut Inner, changes: Vec<SignedChange>) -> MergeReport {
        let mut report = MergeReport::default();
        for sc in changes {
            let Ok(hash) = ChangeHash::try_from(sc.hash.as_slice()) else {
                report.rejected += 1;
                report.reasons.push("malformed change hash".into());
                continue;
            };
            if inner.index.contains(&hash) || inner.pending.iter().any(|p| p.change.hash() == hash)
            {
                continue;
            }
            if inner.rejected.contains(&hash) {
                report.rejected += 1;
                report.reasons.push(format!(
                    "change {}: previously rejected",
                    short_hex(&hash.0)
                ));
                continue;
            }
            match Self::precheck(sc) {
                Ok(c) => inner.pending.push(c),
                Err(r) => {
                    // Signature/hash failures are not remembered: a valid copy may arrive later.
                    report.rejected += 1;
                    report.reasons.push(r);
                }
            }
        }
        loop {
            let mut progress = false;
            let mut i = 0;
            while i < inner.pending.len() {
                let deps = inner.pending[i].change.deps().to_vec();
                if deps.iter().any(|d| inner.rejected.contains(d)) {
                    let c = inner.pending.remove(i);
                    let hash = c.change.hash();
                    inner.rejected.insert(hash);
                    report.rejected += 1;
                    report.reasons.push(format!(
                        "change {}: depends on a rejected change",
                        short_hex(&hash.0)
                    ));
                    progress = true;
                    continue;
                }
                if !deps.iter().all(|d| inner.index.contains(d)) {
                    i += 1;
                    continue;
                }
                let c = inner.pending.remove(i);
                progress = true;
                let hash = c.change.hash();
                let mut trial = inner.doc.clone();
                let res = trial
                    .apply_changes([c.change.clone()])
                    .map_err(|e| format!("change {}: apply failed: {e}", short_hex(&hash.0)))
                    .and_then(|_| self.check(&trial, &c.change, &c.signed.author));
                match res {
                    Ok(()) => {
                        self.accept(inner, trial, c);
                        report.accepted += 1;
                    }
                    Err(r) => {
                        tracing::warn!(reason = %r, "config change rejected");
                        inner.rejected.insert(hash);
                        report.rejected += 1;
                        report.reasons.push(r);
                    }
                }
            }
            if !progress {
                break;
            }
        }
        for p in &inner.pending {
            report.reasons.push(format!(
                "change {}: pending (waiting for dependencies)",
                short_hex(&p.change.hash().0)
            ));
        }
        report
    }

    fn author_name(raw: &OrbitConfig, id: &str) -> String {
        raw.devices
            .get(id)
            .map(|d| d.name.clone())
            .unwrap_or_default()
    }
}

impl ConfigStore for ConfigLog {
    fn snapshot(&self) -> Arc<OrbitConfig> {
        self.tx.borrow().clone()
    }

    fn watch(&self) -> watch::Receiver<Arc<OrbitConfig>> {
        self.tx.subscribe()
    }

    fn edit(&self, edit: ConfigEdit) -> orbit_core::Result<()> {
        let mut inner = self.lock();
        let mut trial = inner.doc.clone();
        let hash = {
            let mut tx = trial.transaction();
            for op in &edit.ops {
                if let Err(e) = doc::apply_op(&mut tx, op) {
                    tx.rollback();
                    return Err(e);
                }
            }
            let mut opts = CommitOptions::default().with_time(orbit_core::now_ms());
            if !edit.message.is_empty() {
                opts = opts.with_message(edit.message.clone());
            }
            tx.commit_with(opts).0
        };
        let Some(hash) = hash else { return Ok(()) };
        let change = trial
            .get_change_by_hash(&hash)
            .ok_or_else(|| OrbitError::internal("committed change not found"))?;
        let me = self.key.id();
        self.check(&trial, &change, &me)
            .map_err(OrbitError::denied)?;
        let signed = SignedChange {
            hash: hash.0.to_vec(),
            change: change.raw_bytes().to_vec(),
            author: me,
            signature: self.key.sign(&hash.0),
        };
        self.accept(&mut inner, trial, Candidate { signed, change });
        self.persist(&inner)?;
        self.refresh(&mut inner);
        Ok(())
    }

    fn known_hashes(&self) -> Vec<Vec<u8>> {
        self.lock()
            .entries
            .iter()
            .map(|e| e.signed.hash.clone())
            .collect()
    }

    fn missing_for(&self, known: &[Vec<u8>]) -> Vec<SignedChange> {
        let known: HashSet<&[u8]> = known.iter().map(|k| k.as_slice()).collect();
        self.lock()
            .entries
            .iter()
            .filter(|e| !known.contains(e.signed.hash.as_slice()))
            .map(|e| e.signed.clone())
            .collect()
    }

    fn merge(&self, changes: Vec<SignedChange>) -> orbit_core::Result<MergeReport> {
        let mut inner = self.lock();
        let report = self.merge_locked(&mut inner, changes);
        if report.accepted > 0 {
            self.persist(&inner)?;
            self.refresh(&mut inner);
        }
        Ok(report)
    }

    fn conflicts(&self) -> Vec<Conflict> {
        let inner = self.lock();
        doc::scan_conflicts(&inner.doc)
            .into_iter()
            .map(|c| Conflict {
                path: c.path,
                winner: c.winner,
                candidates: c
                    .candidates
                    .into_iter()
                    .map(|(value, actor)| {
                        let author = match <[u8; 32]>::try_from(actor.as_slice()) {
                            Ok(b) => {
                                let id = DeviceId::from_public_bytes(&b);
                                let name = Self::author_name(&inner.raw, id.as_str());
                                if name.is_empty() {
                                    id.0
                                } else {
                                    name
                                }
                            }
                            Err(_) => hex::encode(&actor),
                        };
                        ConflictValue { value, author }
                    })
                    .collect(),
            })
            .collect()
    }

    fn history(&self, limit: usize) -> Vec<ChangeInfo> {
        let inner = self.lock();
        let mut list: Vec<&Entry> = inner.entries.iter().rev().collect();
        list.sort_by_key(|e| std::cmp::Reverse(e.ts_ms));
        list.into_iter()
            .take(limit)
            .map(|e| ChangeInfo {
                hash: hex::encode(&e.signed.hash),
                author: e.signed.author.0.clone(),
                author_name: Self::author_name(&inner.raw, e.signed.author.as_str()),
                ts_ms: e.ts_ms,
                message: e.message.clone(),
            })
            .collect()
    }

    fn device_id(&self) -> DeviceId {
        self.key.id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_sync() {
        fn assert<T: Send + Sync>() {}
        assert::<ConfigLog>();
    }
}
