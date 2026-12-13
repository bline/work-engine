use super::*;

fn plan() -> serde_json::Value {
    json!({
        "schema": 2, "producer": "root-effect-adapter", "launcher_sha256": "1".repeat(64),
        "effect_adapter": { "path": "/a11/gate-b-effect", "sha256": "a".repeat(64) },
        "settlement": { "root": "/a11/private", "device": 12, "inode": 14 },
        "stage": { "root": "/a11/stage", "device": 12, "inode": 15 },
        "integrity_handoff": { "root": "/a11/handoff", "device": 12, "inode": 16 },
        "execution_uid": 65101, "execution_gid": 65110, "integrity_read_gid": 65111,
        "integrity_archive": { "root": "/a11/integrity", "uid": 65100, "device": 12, "inode": 13 },
        "harness": { "evaluator": "/a11/evaluator", "evaluator_tree_sha256": "2".repeat(64),
            "freeze_manifest": "/a11/freeze.json", "freeze_manifest_sha256": "3".repeat(64),
            "oracle": { "path": "/a11/oracle.txt", "sha256": "4".repeat(64) },
            "harness_version": "terminal-v1", "case_ids": ["equal", "negative"] },
        "build": { "runtime": "/a11/build", "runtime_sha256": "5".repeat(64),
            "worker": { "path": "/a11/build-worker", "sha256": "6".repeat(64) } },
        "run": { "runtime": "/a11/run", "runtime_sha256": "7".repeat(64),
            "worker": { "path": "/a11/capture-worker", "sha256": "8".repeat(64) } },
    })
}

#[test]
fn selection_fixes_split_inputs_and_leaves_future_dispositions_outside_the_plan() {
    let pinned = plan().to_string();
    let plan = Selection::parse(&pinned).unwrap();
    assert_eq!(plan.sha256, digest(pinned.as_bytes()));
    let (build, phase) = plan.phase(PhaseInput::Build);
    assert_eq!(build.tree, Path::new("/a11/build"));
    let Phase::Build {
        evaluator, worker, ..
    } = phase
    else {
        panic!("wrong phase")
    };
    assert_eq!(evaluator, Path::new("/a11/evaluator"));
    assert_eq!(worker.path, Path::new("/a11/build-worker"));
    let artifact = "9".repeat(64);
    let (run, phase) = plan.phase(PhaseInput::Run {
        linked: FilePin {
            path: Path::new("/a11/private/unselected-artifact"),
            sha256: &artifact,
        },
    });
    assert_eq!(run.tree, Path::new("/a11/run"));
    let Phase::Run { linked, worker, .. } = phase else {
        panic!("wrong phase")
    };
    assert_eq!(linked.sha256, artifact);
    assert_eq!(worker.path, Path::new("/a11/capture-worker"));
}

#[test]
fn a11h_gate_b_refuses_historical_inputs_before_opening_them() {
    let base = plan();
    let mut scoped = base.clone();
    let fields = [
        ("/effect_adapter/path", "/usr/local/libexec/work-engine-a11h/work-engine-a11-gate-b-effect"),
        ("/build/worker/path", "/usr/local/libexec/work-engine-a11h/work-engine-a11-gate-b-build"),
        ("/run/worker/path", "/usr/local/libexec/work-engine-a11h/work-engine-a11-gate-b-capture"),
        ("/build/runtime", "/var/lib/work-engine/a11h-gate-b/inputs/build-runtime"),
        ("/run/runtime", "/var/lib/work-engine/a11h-gate-b/inputs/run-runtime"),
        ("/harness/evaluator", "/var/lib/work-engine/a11h-gate-b/inputs/evaluator"),
        ("/harness/freeze_manifest", "/var/lib/work-engine/a11h-gate-b/inputs/harness-freeze.json"),
        ("/harness/oracle/path", "/var/lib/work-engine/a11h-gate-b/inputs/oracle.json"),
    ];
    for (key, value) in fields {
        *scoped.pointer_mut(key).unwrap() = json!(value);
    }
    let check = |v: &serde_json::Value| Selection::parse(&v.to_string()).unwrap().check_a11h_inputs();
    check(&scoped).unwrap();
    for (key, _) in fields {
        let mut crossed = scoped.clone();
        *crossed.pointer_mut(key).unwrap() = base.pointer(key).unwrap().clone();
        assert!(check(&crossed).is_err(), "{key}");
    }
}

#[test]
fn selection_refuses_overlap_crossed_workers_and_unbound_options() {
    for alteration in [
        ("/schema", json!(1)),
        ("/settlement/inode", json!(0)),
        ("/stage/root", json!("/a11/private/stage")),
        ("/execution_uid", json!(0)),
        ("/execution_uid", json!(65100)),
        ("/execution_uid", json!(null)),
        ("/execution_gid", json!(0)),
        ("/effect_adapter/path", json!("/a11/private/effect")),
        ("/effect_adapter/sha256", json!("not exact")),
        ("/integrity_read_gid", json!(65110)),
        ("/run/runtime", json!("/a11/build/nested")),
        ("/run/worker/sha256", json!("6".repeat(64))),
        ("/build/runtime", json!("/a11/./build")),
        ("/integrity_archive/root", json!("/a11/private/forged")),
        ("/harness/case_ids", json!(["same", "same"])),
        ("/harness/freeze_manifest_sha256", json!(null)),
    ] {
        let (field, value) = alteration;
        let mut bad = plan();
        *bad.pointer_mut(field).unwrap() = value;
        assert!(
            Selection::parse(&bad.to_string()).is_err(),
            "accepted {field}"
        );
    }
    let mut bad = plan();
    bad["approved_executable_sha256"] = json!("a".repeat(64));
    assert!(Selection::parse(&bad.to_string()).is_err());
}

#[test]
fn freeze_requires_exact_canonical_full_file_inventory() {
    fn freeze(entries: serde_json::Value) -> serde_json::Value {
        json!({
            "schema": "manual-orchestration.custody.freeze.v1", "label": "frozen evaluator", "root": "/provenance",
            "excludes": [], "frozen_at": "2026-11-30T00:00:00Z", "entry_count": entries.as_array().unwrap().len(),
            "entries_sha256": digest(&serde_json::to_vec(&entries).unwrap()), "entries": entries,
        })
    }
    let entries = json!([
        {"path":"Cargo.toml", "type":"file", "mode":420, "length":1, "sha256":"1".repeat(64)},
        {"path":"tests/validated_bundle.rs", "type":"file", "mode":420, "length":2, "sha256":"2".repeat(64)},
    ]);
    assert_eq!(
        Freeze::parse(freeze(entries.clone()).to_string().as_bytes())
            .unwrap()
            .entry_count,
        2
    );
    let mut reversed = entries.clone();
    reversed.as_array_mut().unwrap().reverse();
    assert!(Freeze::parse(freeze(reversed).to_string().as_bytes()).is_err());
    let mut excluded = freeze(entries.clone());
    excluded["excludes"] = json!(["extra"]);
    assert!(Freeze::parse(excluded.to_string().as_bytes()).is_err());
    let mut group_writable = entries.clone();
    group_writable[0]["mode"] = json!(0o664);
    assert!(Freeze::parse(freeze(group_writable).to_string().as_bytes()).is_err());
    let mut crossed = freeze(entries);
    crossed["entries"][0]["length"] = json!(5);
    assert!(Freeze::parse(crossed.to_string().as_bytes()).is_err());
}
