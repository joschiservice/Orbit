use automerge::transaction::{Transactable, Transaction};
use automerge::{ActorId, Automerge, Change, ObjType, ReadDoc, ROOT};
use orbit_config::enroll::{self, JoinToken};
use orbit_config::rpc::ConfigRpc;
use orbit_config::ConfigLog;
use orbit_core::*;
use serde_json::json;
use std::sync::Arc;

fn dev(name: &str, kind: DeviceKind) -> Device {
    Device {
        name: name.into(),
        kind,
        addrs: vec![format!("{name}:7443")],
        ..Default::default()
    }
}

fn set(path: &[&str], value: serde_json::Value) -> EditOp {
    EditOp::Set {
        path: path.iter().map(|s| s.to_string()).collect(),
        value,
    }
}

fn edit(log: &ConfigLog, ops: Vec<EditOp>, msg: &str) -> orbit_core::Result<()> {
    log.edit(ConfigEdit {
        ops,
        message: msg.into(),
    })
}

/// Pull everything `from` has into `to`.
fn pull(to: &ConfigLog, from: &ConfigLog) -> MergeReport {
    to.merge(from.missing_for(&to.known_hashes())).unwrap()
}

fn sync(a: &ConfigLog, b: &ConfigLog) {
    pull(a, b);
    pull(b, a);
}

struct Orbit {
    _tmp: tempfile::TempDir,
    owner: DeviceKey,
    a: ConfigLog,
    b: ConfigLog,
    b_key: DeviceKey,
    c: ConfigLog,
}

/// Owner node A (create), node B and client C joined via create_joining + enroll + sync.
fn orbit() -> Orbit {
    let tmp = tempfile::tempdir().unwrap();
    let owner = DeviceKey::generate();
    let a_key = DeviceKey::generate();
    let a = ConfigLog::create(
        &tmp.path().join("a"),
        a_key,
        &owner,
        dev("node-a", DeviceKind::Node),
    )
    .unwrap();
    let b_key = DeviceKey::generate();
    let b = ConfigLog::create_joining(&tmp.path().join("b"), b_key.clone(), &owner.id().0).unwrap();
    enroll::enroll_device(&a, &owner, &b_key.id(), dev("node-b", DeviceKind::Node)).unwrap();
    let r = pull(&b, &a);
    assert_eq!(r.rejected, 0, "{:?}", r.reasons);
    let c_key = DeviceKey::generate();
    let c = ConfigLog::create_joining(&tmp.path().join("c"), c_key.clone(), &owner.id().0).unwrap();
    enroll::enroll_device(&a, &owner, &c_key.id(), dev("phone", DeviceKind::Client)).unwrap();
    pull(&c, &a);
    pull(&b, &a);
    assert!(b.snapshot().is_enrolled(&b_key.id()));
    assert!(c.snapshot().is_enrolled(&c_key.id()));
    assert!(a.conflicts().is_empty());
    Orbit {
        _tmp: tmp,
        owner,
        a,
        b,
        b_key,
        c,
    }
}

/// Build a raw change on top of `base`'s log, authored (actor) and signed by `key`.
fn forge(base: &ConfigLog, key: &DeviceKey, f: impl FnOnce(&mut Transaction<'_>)) -> SignedChange {
    let mut doc = Automerge::new().with_actor(ActorId::from(key.public_bytes().as_slice()));
    let changes: Vec<Change> = base
        .missing_for(&[])
        .into_iter()
        .map(|sc| Change::from_bytes(sc.change).unwrap())
        .collect();
    doc.apply_changes(changes).unwrap();
    let mut tx = doc.transaction();
    f(&mut tx);
    let h = tx.commit().0.unwrap();
    let ch = doc.get_change_by_hash(&h).unwrap();
    SignedChange {
        hash: h.0.to_vec(),
        change: ch.raw_bytes().to_vec(),
        author: key.id(),
        signature: key.sign(&h.0),
    }
}

fn map_id(tx: &Transaction<'_>, path: &[&str]) -> automerge::ObjId {
    let mut obj = ROOT;
    for p in path {
        obj = tx.get(&obj, *p).unwrap().unwrap().1;
    }
    obj
}

fn full_config() -> OrbitConfig {
    let mut cfg = OrbitConfig::default();
    cfg.services.insert(
        "paperless".into(),
        ServiceSpec {
            name: "paperless".into(),
            node: "node-a".into(),
            runtime: Runtime::Compose {
                file: "/srv/paperless/compose.yml".into(),
                project: "paperless".into(),
                main: "web".into(),
            },
            desired: Desired::Running,
            web_ui: "http://{host}:8000".into(),
            adapter: "paperless".into(),
            health_url: "http://{host}:8000/api/".into(),
            description: "Documents".into(),
            icon: "doc".into(),
        },
    );
    cfg.services.insert(
        "lms".into(),
        ServiceSpec {
            name: "lms".into(),
            node: "node-a".into(),
            runtime: Runtime::Docker {
                container: "lms".into(),
                image: "lms:latest".into(),
                ports: vec!["1234:1234".into()],
                env: vec!["A=1".into(), "B=2".into()],
                volumes: vec![],
            },
            desired: Desired::Stopped,
            ..Default::default()
        },
    );
    cfg.adapters.insert(
        "paperless".into(),
        AdapterConfig {
            kind: "paperless".into(),
            service: "paperless".into(),
            node: "node-a".into(),
            settings: json!({"base_url": "http://127.0.0.1:8000", "token_secret": "paperless_token", "n": 3, "f": 1.5, "on": true, "x": null}),
        },
    );
    cfg.tasks.insert(
        "t1".into(),
        TaskSpec {
            id: "t1".into(),
            title: "Watch invoices".into(),
            request: "tell me when an invoice arrives".into(),
            explanation: "Every 15 minutes...".into(),
            trigger: Trigger::Event {
                name: "paperless.document_added".into(),
                filter: Some(Condition::Contains {
                    path: "event.payload.title".into(),
                    needle: "invoice".into(),
                }),
            },
            check: Check {
                intent: "paperless.search".into(),
                input: json!({"query": "invoice", "limit": 5}),
                condition: Some(Condition::And {
                    all: vec![
                        Condition::Compare {
                            path: "result.count".into(),
                            cmp: Cmp::Gt,
                            value: json!(0),
                        },
                        Condition::Not {
                            cond: Box::new(Condition::Exists {
                                path: "result.err".into(),
                            }),
                        },
                    ],
                }),
            },
            fuzzy: Some(FuzzyCheck {
                question: "Is it an invoice?".into(),
                tier: Tier::Work,
            }),
            action: Action::Notify {
                title: "Invoice".into(),
                body: "{{result.count}} new".into(),
                url: String::new(),
            },
            end: End::OnDate {
                at_ms: 1_900_000_000_000,
            },
            state: TaskState::Armed,
            created_ms: 1_700_000_000_000,
            created_by: "user".into(),
        },
    );
    cfg.grants.insert(
        "g1".into(),
        Grant {
            id: "g1".into(),
            intent: "paperless.*".into(),
            task_id: "t1".into(),
            permission: Permission::Write,
            created_ms: 5,
            expires_ms: 0,
        },
    );
    cfg.models.work_idle_unload_secs = 900;
    cfg.models.quick.model = "small".into();
    cfg.push.apns_topic = "dev.orbit.app".into();
    cfg
}

fn write_full(log: &ConfigLog, cfg: &OrbitConfig) {
    let v = serde_json::to_value(cfg).unwrap();
    let ops = ["services", "adapters", "tasks", "grants", "models", "push"]
        .iter()
        .map(|k| set(&[k], v[*k].clone()))
        .collect();
    edit(log, ops, "full").unwrap();
}

#[test]
fn edit_materialize_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let owner = DeviceKey::generate();
    let key = DeviceKey::generate();
    let log = ConfigLog::create(
        tmp.path(),
        key.clone(),
        &owner,
        dev("node-a", DeviceKind::Node),
    )
    .unwrap();
    let snap = log.snapshot();
    assert_eq!(snap.owner_key, owner.id().0);
    assert!(snap.is_enrolled(&key.id()));
    assert_eq!(log.owner_key(), owner.id().0);

    let mut expected = full_config();
    write_full(&log, &expected);
    expected.owner_key = owner.id().0;
    expected.devices = snap.devices.clone();
    assert_eq!(*log.snapshot(), expected);

    // Field edits, tagged-enum switch, deletes, list index set.
    edit(
        &log,
        vec![
            set(&["services", "paperless", "desired"], json!("stopped")),
            set(
                &["services", "lms", "runtime"],
                json!({"type": "systemd", "unit": "lms.service", "user": true}),
            ),
            set(&["services", "lms", "runtime", "user"], json!(false)),
            EditOp::Delete {
                path: vec!["grants".into(), "g1".into()],
            },
            EditOp::Delete {
                path: vec!["nope".into(), "deeper".into()],
            },
            set(
                &["adapters", "paperless", "settings", "nested", "deep"],
                json!([1, {"a": "b"}]),
            ),
        ],
        "tweak",
    )
    .unwrap();
    let s = log.snapshot();
    assert_eq!(s.services["paperless"].desired, Desired::Stopped);
    assert_eq!(
        s.services["lms"].runtime,
        Runtime::Systemd {
            unit: "lms.service".into(),
            user: false
        }
    );
    assert!(s.grants.is_empty());
    assert_eq!(
        s.adapters["paperless"].settings["nested"]["deep"],
        json!([1, {"a": "b"}])
    );
    assert_eq!(s.adapters["paperless"].settings["f"], json!(1.5));

    // A no-op edit produces no change.
    let n = log.known_hashes().len();
    edit(
        &log,
        vec![set(&["services", "paperless", "desired"], json!("stopped"))],
        "noop",
    )
    .unwrap();
    assert_eq!(log.known_hashes().len(), n);

    let h = log.history(10);
    assert_eq!(h[0].message, "tweak");
    assert_eq!(h[0].author, key.id().0);
    assert_eq!(h[0].author_name, "node-a");
    assert_eq!(h.last().unwrap().message, "genesis");
    assert_eq!(log.history(1).len(), 1);
}

#[test]
fn persistence_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let owner = DeviceKey::generate();
    let key = DeviceKey::generate();
    assert!(!ConfigLog::exists(tmp.path()));
    let log = ConfigLog::create(
        tmp.path(),
        key.clone(),
        &owner,
        dev("node-a", DeviceKind::Node),
    )
    .unwrap();
    assert!(ConfigLog::exists(tmp.path()));
    write_full(&log, &full_config());
    edit(
        &log,
        vec![set(&["services", "paperless", "desired"], json!("stopped"))],
        "stop",
    )
    .unwrap();
    let snap = log.snapshot();
    let hashes = log.known_hashes();
    let hist = log.history(10);
    drop(log);
    assert!(ConfigLog::create(tmp.path(), key.clone(), &owner, Device::default()).is_err());

    let log = ConfigLog::open(tmp.path(), key.clone()).unwrap();
    assert_eq!(log.snapshot(), snap);
    assert_eq!(log.known_hashes(), hashes);
    assert_eq!(log.history(10), hist);
    assert_eq!(log.owner_key(), owner.id().0);
    // Keeps working after reopen (actor sequence continues).
    edit(
        &log,
        vec![set(&["services", "paperless", "desired"], json!("running"))],
        "start",
    )
    .unwrap();
    drop(log);
    let log = ConfigLog::open(tmp.path(), key).unwrap();
    assert_eq!(
        log.snapshot().services["paperless"].desired,
        Desired::Running
    );
    assert_eq!(log.known_hashes().len(), hashes.len() + 1);

    // Joining log persists the pinned key with no changes.
    let j = tmp.path().join("join");
    ConfigLog::create_joining(&j, DeviceKey::generate(), &owner.id().0).unwrap();
    let jl = ConfigLog::open(&j, DeviceKey::generate()).unwrap();
    assert_eq!(jl.owner_key(), owner.id().0);
    assert!(jl.known_hashes().is_empty());
    assert!(
        ConfigLog::create_joining(&tmp.path().join("bad"), DeviceKey::generate(), "not-a-key")
            .is_err()
    );
}

#[test]
fn concurrent_edits_merge_and_conflict() {
    let o = orbit();
    write_full(&o.a, &full_config());
    sync(&o.a, &o.b);
    sync(&o.a, &o.c);

    // Offline concurrent edits to different fields (one of them a whole-object set).
    let mut svc = o.b.snapshot().services["paperless"].clone();
    svc.desired = Desired::Stopped;
    edit(
        &o.b,
        vec![set(
            &["services", "paperless"],
            serde_json::to_value(&svc).unwrap(),
        )],
        "stop paperless",
    )
    .unwrap();
    edit(
        &o.c,
        vec![set(&["services", "paperless", "icon"], json!("tray"))],
        "icon",
    )
    .unwrap();
    edit(
        &o.a,
        vec![set(&["models", "work_idle_unload_secs"], json!(60))],
        "idle",
    )
    .unwrap();
    for _ in 0..2 {
        sync(&o.a, &o.b);
        sync(&o.a, &o.c);
    }
    for r in [&o.a, &o.b, &o.c] {
        let s = r.snapshot();
        assert_eq!(s.services["paperless"].desired, Desired::Stopped);
        assert_eq!(s.services["paperless"].icon, "tray");
        assert_eq!(s.models.work_idle_unload_secs, 60);
        assert!(r.conflicts().is_empty(), "{:?}", r.conflicts());
    }
    assert_eq!(o.a.snapshot(), o.b.snapshot());
    assert_eq!(o.a.known_hashes().len(), o.c.known_hashes().len());

    // Concurrent edits to the same field: visible conflict everywhere.
    edit(
        &o.b,
        vec![set(&["services", "paperless", "node"], json!("node-b"))],
        "move to b",
    )
    .unwrap();
    edit(
        &o.c,
        vec![set(&["services", "paperless", "node"], json!("node-c"))],
        "move to c",
    )
    .unwrap();
    for _ in 0..2 {
        sync(&o.a, &o.b);
        sync(&o.a, &o.c);
    }
    let winner = o.a.snapshot().services["paperless"].node.clone();
    for r in [&o.a, &o.b, &o.c] {
        let cs = r.conflicts();
        assert_eq!(cs.len(), 1, "{cs:?}");
        let c = &cs[0];
        assert_eq!(c.path, vec!["services", "paperless", "node"]);
        assert_eq!(c.winner, json!(winner));
        let mut cands: Vec<(String, String)> = c
            .candidates
            .iter()
            .map(|v| (v.value.as_str().unwrap().to_string(), v.author.clone()))
            .collect();
        cands.sort();
        assert_eq!(
            cands,
            vec![
                ("node-b".into(), "node-b".into()),
                ("node-c".into(), "phone".into())
            ]
        );
        assert_eq!(r.snapshot().services["paperless"].node, winner);
    }

    // Resolve (via the Rpc handler on A, re-picking the current winner) clears it everywhere.
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let a = Arc::new(o.a);
    let rpc = ConfigRpc::new(a.clone());
    let ctx = RpcCtx {
        peer: DeviceKey::generate().id(),
        enrolled: true,
    };
    let conflicts = rt
        .block_on(rpc.call(&ctx, "config.conflicts", json!({})))
        .unwrap();
    assert_eq!(conflicts.as_array().unwrap().len(), 1);
    rt.block_on(rpc.call(
        &ctx,
        "config.resolve",
        json!({"path": ["services", "paperless", "node"], "value": winner}),
    ))
    .unwrap();
    assert!(a.conflicts().is_empty());
    for _ in 0..2 {
        sync(&a, &o.b);
        sync(&a, &o.c);
    }
    for r in [&*a, &o.b, &o.c] {
        assert!(r.conflicts().is_empty());
        assert_eq!(r.snapshot().services["paperless"].node, winner);
    }
    let hist = rt
        .block_on(rpc.call(&ctx, "config.history", json!({"limit": 3})))
        .unwrap();
    assert_eq!(
        hist[0]["message"],
        json!("resolve conflict at services.paperless.node")
    );
    let got = rt
        .block_on(rpc.call(&ctx, "config.get", json!({})))
        .unwrap();
    assert_eq!(got["services"]["paperless"]["node"], json!(winner));
    rt.block_on(rpc.call(&ctx, "config.edit", json!({"ops": [{"op": "set", "path": ["push", "apns_team_id"], "value": "T"}], "message": "m"})))
        .unwrap();
    assert_eq!(a.snapshot().push.apns_team_id, "T");
    let unenrolled = RpcCtx {
        peer: DeviceKey::generate().id(),
        enrolled: false,
    };
    assert!(rt
        .block_on(rpc.call(&unenrolled, "config.get", json!({})))
        .is_err());
}

#[test]
fn watch_updates() {
    let o = orbit();
    let mut rx = o.b.watch();
    rx.borrow_and_update();
    edit(&o.a, vec![set(&["push", "apns_topic"], json!("x"))], "t").unwrap();
    assert!(!rx.has_changed().unwrap());
    pull(&o.b, &o.a);
    assert!(rx.has_changed().unwrap());
    assert_eq!(rx.borrow_and_update().push.apns_topic, "x");
    edit(&o.b, vec![set(&["push", "apns_topic"], json!("y"))], "t").unwrap();
    assert_eq!(rx.borrow_and_update().push.apns_topic, "y");
}

#[test]
fn rejects_unenrolled_author() {
    let o = orbit();
    let stranger = DeviceKey::generate();
    let sc = forge(&o.a, &stranger, |tx| {
        let push = map_id(tx, &["push"]);
        tx.put(&push, "apns_topic", "evil").unwrap();
    });
    let r = o.b.merge(vec![sc]).unwrap();
    assert_eq!((r.accepted, r.rejected), (0, 1));
    assert!(
        r.reasons[0].contains("not an enrolled device"),
        "{:?}",
        r.reasons
    );
    assert_eq!(o.b.snapshot().push.apns_topic, "");

    // A stranger cannot self-enroll either (signature over its own key, not the owner's).
    let sc = forge(&o.a, &stranger, |tx| {
        let devices = map_id(tx, &["devices"]);
        let d = tx
            .put_object(&devices, stranger.id().0.as_str(), ObjType::Map)
            .unwrap();
        tx.put(&d, "name", "evil").unwrap();
        tx.put(
            &d,
            "enrollment_sig",
            enroll::sign_enrollment(&stranger, &stranger.id(), "evil", DeviceKind::Node),
        )
        .unwrap();
    });
    assert_eq!(o.a.merge(vec![sc]).unwrap().rejected, 1);
    assert!(!o.a.snapshot().is_enrolled(&stranger.id()));

    // Changes that depend on a rejected change are rejected too; unknown deps stay pending.
    let r = o.a.merge(vec![]).unwrap();
    assert_eq!(r.rejected, 0);
}

#[test]
fn rejects_tampered_signature_and_mismatched_actor() {
    let o = orbit();
    edit(&o.b, vec![set(&["push", "apns_topic"], json!("b"))], "t").unwrap();
    let mut changes = o.b.missing_for(&o.a.known_hashes());
    assert_eq!(changes.len(), 1);
    let good = changes[0].clone();
    changes[0].signature[3] ^= 0xff;
    let r = o.a.merge(changes).unwrap();
    assert_eq!((r.accepted, r.rejected), (0, 1));
    assert!(r.reasons[0].contains("bad signature"), "{:?}", r.reasons);

    // Re-signed by another enrolled device: actor does not match author.
    let c_key_change = SignedChange {
        author: o.a.device_id(),
        ..good.clone()
    };
    assert_eq!(o.a.merge(vec![c_key_change]).unwrap().rejected, 1);

    // Tampered bytes: hash mismatch.
    let mut bad = good.clone();
    bad.hash[0] ^= 1;
    assert_eq!(o.a.merge(vec![bad]).unwrap().rejected, 1);

    // The authentic copy is still accepted afterwards.
    let r = o.a.merge(vec![good]).unwrap();
    assert_eq!((r.accepted, r.rejected), (1, 0));
    assert_eq!(o.a.snapshot().push.apns_topic, "b");
}

#[test]
fn forged_enrollment_does_not_enroll() {
    let o = orbit();
    let x = DeviceKey::generate();
    // Enrolled-but-not-owner device B writes a device entry with a signature by B.
    let fake = Device {
        enrollment_sig: enroll::sign_enrollment(&o.b_key, &x.id(), "x", DeviceKind::Node),
        ..dev("x", DeviceKind::Node)
    };
    edit(
        &o.b,
        vec![set(
            &["devices", x.id().as_str()],
            serde_json::to_value(&fake).unwrap(),
        )],
        "forge",
    )
    .unwrap();
    assert!(!o.b.snapshot().is_enrolled(&x.id()));
    let r = pull(&o.a, &o.b);
    assert_eq!(r.accepted, 1);
    assert!(!o.a.snapshot().is_enrolled(&x.id()));
    assert!(o.a.snapshot().device(&x.id()).is_none());

    let sc = forge(&o.a, &x, |tx| {
        let push = map_id(tx, &["push"]);
        tx.put(&push, "apns_topic", "evil").unwrap();
    });
    let r = o.a.merge(vec![sc.clone()]).unwrap();
    assert_eq!((r.accepted, r.rejected), (0, 1));
    assert_eq!(o.c.merge(vec![sc]).unwrap().accepted, 0);

    // Renaming an enrolled device without a fresh owner signature un-enrolls it.
    edit(
        &o.b,
        vec![set(
            &["devices", o.c.device_id().as_str(), "name"],
            json!("renamed"),
        )],
        "rename",
    )
    .unwrap();
    pull(&o.a, &o.b);
    assert!(!o.a.snapshot().is_enrolled(&o.c.device_id()));
    // The owner re-signs it.
    let mut d = dev("renamed", DeviceKind::Client);
    d.addrs.clear();
    enroll::enroll_device(&o.a, &o.owner, &o.c.device_id(), d).unwrap();
    assert!(o.a.snapshot().is_enrolled(&o.c.device_id()));
    // A non-owner key cannot be used with enroll_device.
    assert!(enroll::enroll_device(&o.a, &o.b_key, &x.id(), dev("x", DeviceKind::Node)).is_err());
}

#[test]
fn revoked_device_rejected() {
    let o = orbit();
    enroll::revoke_device(&o.a, &o.owner, &o.b.device_id()).unwrap();
    assert!(!o.a.snapshot().is_enrolled(&o.b.device_id()));
    assert!(o.a.snapshot().devices[o.b.device_id().as_str()].revoked);
    pull(&o.b, &o.a);
    pull(&o.c, &o.a);
    // B knows it is revoked: local edits fail.
    let e = edit(&o.b, vec![set(&["push", "apns_topic"], json!("b"))], "t").unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    // A change crafted on top of the revocation is rejected by everyone.
    let sc = forge(&o.a, &o.b_key, |tx| {
        let push = map_id(tx, &["push"]);
        tx.put(&push, "apns_topic", "evil").unwrap();
    });
    assert_eq!(o.a.merge(vec![sc.clone()]).unwrap().rejected, 1);
    assert_eq!(o.c.merge(vec![sc]).unwrap().rejected, 1);
    // An enrolled device cannot un-revoke B.
    let path = |f: &str| {
        vec![
            "devices".to_string(),
            o.b.device_id().0.clone(),
            f.to_string(),
        ]
    };
    let e = o.c.edit(ConfigEdit {
        ops: vec![
            EditOp::Delete {
                path: path("revocation_sig"),
            },
            EditOp::Set {
                path: path("revoked"),
                value: json!(false),
            },
        ],
        message: "unrevoke".into(),
    });
    assert!(e.is_err());
    assert!(!o.c.snapshot().is_enrolled(&o.b.device_id()));
    // A bogus revocation (no owner signature) does not revoke C.
    edit(
        &o.a,
        vec![set(
            &["devices", o.c.device_id().as_str(), "revoked"],
            json!(true),
        )],
        "fake revoke",
    )
    .unwrap();
    assert!(o.a.snapshot().is_enrolled(&o.c.device_id()));
}

#[test]
fn owner_key_cannot_change() {
    let o = orbit();
    let other = DeviceKey::generate();
    let e = edit(
        &o.b,
        vec![set(&["owner_key"], json!(other.id().0))],
        "takeover",
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    // Even rewriting the same value is refused after genesis.
    assert!(edit(
        &o.a,
        vec![EditOp::Delete {
            path: vec!["owner_key".into()]
        }],
        "x"
    )
    .is_err());

    let sc = forge(&o.a, &o.b_key, |tx| {
        tx.put(ROOT, "owner_key", other.id().0).unwrap();
    });
    let r = o.a.merge(vec![sc]).unwrap();
    assert_eq!(r.rejected, 1);
    assert!(r.reasons[0].contains("owner_key"), "{:?}", r.reasons);
    let sc = forge(&o.a, &o.b_key, |tx| {
        tx.delete(ROOT, "owner_key").unwrap();
    });
    let r = o.a.merge(vec![sc]).unwrap();
    assert_eq!(r.rejected, 1);
    assert!(r.reasons[0].contains("owner_key"), "{:?}", r.reasons);
    assert_eq!(o.a.snapshot().owner_key, o.owner.id().0);
}

#[test]
fn joining_device_refuses_foreign_genesis() {
    let tmp = tempfile::tempdir().unwrap();
    let owner = DeviceKey::generate();
    let evil_owner = DeviceKey::generate();
    let evil = ConfigLog::create(
        &tmp.path().join("evil"),
        DeviceKey::generate(),
        &evil_owner,
        dev("evil", DeviceKind::Node),
    )
    .unwrap();
    edit(
        &evil,
        vec![set(&["push", "apns_topic"], json!("evil"))],
        "x",
    )
    .unwrap();
    let j = ConfigLog::create_joining(&tmp.path().join("j"), DeviceKey::generate(), &owner.id().0)
        .unwrap();
    let r = pull(&j, &evil);
    assert_eq!(r.accepted, 0);
    assert_eq!(r.rejected, 2, "{:?}", r.reasons);
    assert!(r.reasons[0].contains("pinned owner key"), "{:?}", r.reasons);
    assert!(j.snapshot().owner_key.is_empty());
    assert!(j.known_hashes().is_empty());
    // A joining device cannot edit before receiving genesis.
    assert!(edit(&j, vec![set(&["push", "apns_topic"], json!("j"))], "x").is_err());

    // Out-of-order delivery: a change arriving before its deps stays pending.
    let good = ConfigLog::create(
        &tmp.path().join("good"),
        DeviceKey::generate(),
        &owner,
        dev("good", DeviceKind::Node),
    )
    .unwrap();
    edit(
        &good,
        vec![set(&["push", "apns_topic"], json!("good"))],
        "x",
    )
    .unwrap();
    let all = good.missing_for(&[]);
    let r = j.merge(vec![all[1].clone()]).unwrap();
    assert_eq!((r.accepted, r.rejected), (0, 0));
    assert!(r.reasons[0].contains("pending"));
    let r = j.merge(vec![all[0].clone()]).unwrap();
    assert_eq!(r.accepted, 2);
    assert_eq!(j.snapshot().push.apns_topic, "good");
}

#[test]
fn token_roundtrip_and_expiry() {
    let owner = DeviceKey::generate();
    let node = DeviceKey::generate().id();
    let t = enroll::new_token(
        &owner,
        "100.64.0.1:7443",
        &node,
        "phone",
        DeviceKind::Client,
        600,
    );
    let s = t.encode();
    assert!(s.starts_with("orbit1."));
    let d = JoinToken::decode(&s).unwrap();
    assert_eq!(d.addr, "100.64.0.1:7443");
    assert_eq!(d.node_device_id, node.0);
    assert_eq!(d.owner_key, owner.id().0);
    assert_eq!(d.secret, t.secret);
    assert_eq!(d.kind, DeviceKind::Client);
    assert_eq!(d.name, "phone");
    assert_eq!(d.expires_ms, t.expires_ms);
    assert_eq!(d.secret_hash(), t.secret_hash());
    assert_eq!(d.secret_hash().len(), 64);
    assert!(!d.is_expired());
    assert!(d.is_expired_at(t.expires_ms));
    assert!(enroll::new_token(&owner, "a", &node, "x", DeviceKind::Node, 0).is_expired());
    assert_ne!(
        t.secret,
        enroll::new_token(&owner, "a", &node, "x", DeviceKind::Node, 1).secret
    );
    assert!(JoinToken::decode("orbit2.abc").is_err());
    assert!(JoinToken::decode("orbit1.!!!").is_err());

    let id = DeviceKey::generate().id();
    let sig = enroll::sign_enrollment(&owner, &id, "x", DeviceKind::Node);
    let d = Device {
        name: "x".into(),
        enrollment_sig: sig,
        ..Default::default()
    };
    assert!(orbit_config::enrollment_valid(&owner.id(), id.as_str(), &d));
    assert!(!orbit_config::enrollment_valid(
        &owner.id(),
        id.as_str(),
        &Device {
            name: "y".into(),
            ..d.clone()
        }
    ));
}
