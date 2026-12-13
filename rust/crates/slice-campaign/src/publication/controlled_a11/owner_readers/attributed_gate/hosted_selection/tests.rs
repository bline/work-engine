use super::*;
use crate::publication::controlled_a11::tests::{attempt, export_identity};
use serde_json::json;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

fn archive_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

#[test]
fn protected_reader_refuses_crossed_keeper_or_integrity_principals() {
    let plan = json!({
        "schema": 2, "producer": "root-effect-adapter",
        "settlement": { "root": "/a11/keeper", "device": 22, "inode": 23 },
        "stage": { "root": "/a11/stage", "device": 22, "inode": 25 },
        "integrity_handoff": { "root": "/a11/handoff", "device": 22, "inode": 26 },
        "execution_uid": 701, "execution_gid": 710, "integrity_read_gid": 711,
        "integrity_archive": { "root": "/a11/independent", "uid": 702, "device": 22, "inode": 24 },
        "harness": { "freeze_manifest_sha256": raw_sha256(b"fixture freeze"),
            "harness_version": "terminal-v1", "oracle": { "sha256": raw_sha256(b"typed oracle") },
            "case_ids": ["equal", "negative"] },
    });
    let selected = Selection::parse(&plan.to_string(), 700, 709).unwrap();
    assert_eq!(
        (
            selected.settlement_archive().uid,
            selected.settlement_archive().inode
        ),
        (0, 23)
    );
    for (field, wrong) in [
        ("/schema", json!(1)),
        ("/execution_uid", json!(0)),
        ("/execution_uid", json!(700)),
        ("/execution_uid", json!(702)),
        ("/execution_gid", json!(709)),
        ("/integrity_read_gid", json!(710)),
        ("/integrity_read_gid", json!(709)),
        ("/stage/root", json!("/a11/keeper/crossed")),
        ("/integrity_archive/uid", json!(700)),
        ("/integrity_archive/root", json!("/a11/keeper/nested")),
        ("/harness/case_ids", json!(["same", "same"])),
        ("/harness/oracle/sha256", json!("loose")),
    ] {
        let mut crossed = plan.clone();
        *crossed.pointer_mut(field).unwrap() = wrong;
        assert!(
            Selection::parse(&crossed.to_string(), 700, 709).is_err(),
            "accepted {field}"
        );
    }
}

#[test]
fn capture_needs_a_stable_independent_member_not_a_loose_digest() {
    let dir = archive_dir();
    let record = dir.path().join(BUILD_RECORD);
    let fd = || File::open(dir.path()).unwrap();
    let uid = fd().metadata().unwrap().uid();
    assert!(OwnerArchive::capture(fd(), uid, BUILD_RECORD).is_err());
    fs::write(&record, b"exact independent decision").unwrap();
    fs::set_permissions(&record, fs::Permissions::from_mode(0o644)).unwrap();
    let (archive, bytes) = OwnerArchive::capture(fd(), uid, BUILD_RECORD).unwrap();
    assert_eq!(archive.record_sha256, raw_sha256(&bytes));
    assert!(OwnerArchive::capture(fd(), uid ^ 1, BUILD_RECORD).is_err());
    fs::hard_link(&record, dir.path().join("hard")).unwrap();
    assert!(OwnerArchive::capture(fd(), uid, BUILD_RECORD).is_err());
    fs::remove_file(&record).unwrap();
    symlink("hard", &record).unwrap();
    assert!(OwnerArchive::capture(fd(), uid, BUILD_RECORD).is_err());
}

#[test]
fn pre_build_approval_checks_exact_export_freeze_policy_and_retained_closure() {
    let dir = archive_dir();
    let closure = b"independent closure record";
    let path = dir.path().join("gate-b-build-closure");
    fs::write(&path, closure).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let fd = File::open(dir.path()).unwrap();
    let uid = fd.metadata().unwrap().uid();
    let archive = OwnerArchive::new(fd, uid, raw_sha256(b"record")).unwrap();
    let attempt = attempt();
    let export = export_identity();
    let gate_a = raw_sha256(b"Gate A");
    let policy = raw_sha256(b"plan");
    let freeze = raw_sha256(b"freeze");
    let decision = json!({
        "schema": "work-engine.controlled-a11.gate-b-build-integrity.v1",
        "disposition": "no_interference_in_exact_build_inputs",
        "attempt": attempt, "export": export, "gateAReceiptSha256": gate_a,
        "harnessFreezeSha256": freeze, "executionPolicySha256": policy,
        "buildClosureSha256": raw_sha256(closure),
    });
    let check = |decision: &serde_json::Value| {
        check_build(
            &archive,
            &serde_json::to_vec(decision).unwrap(),
            &attempt,
            &export,
            &gate_a,
            &policy,
            &freeze,
        )
    };
    assert_eq!(check(&decision).unwrap(), raw_sha256(closure));
    for (field, wrong) in [
        ("disposition", json!("unestablished")),
        ("attempt", json!(null)),
        (
            "export",
            json!({"commit": "f".repeat(40), "tree": export.tree,
                         "taskPatchDigest": export.task_patch_digest}),
        ),
        ("gateAReceiptSha256", json!(raw_sha256(b"other receipt"))),
        ("harnessFreezeSha256", json!(raw_sha256(b"other freeze"))),
        ("executionPolicySha256", json!(raw_sha256(b"other policy"))),
        ("buildClosureSha256", json!(raw_sha256(b"absent bytes"))),
    ] {
        let mut crossed = decision.clone();
        crossed[field] = wrong;
        assert!(check(&crossed).is_err(), "accepted crossed {field}");
    }
    fs::remove_file(&path).unwrap();
    assert!(check(&decision).is_err());
}

#[test]
fn hosted_link_must_clear_this_retained_build_not_just_an_executable_digest() {
    let dir = archive_dir();
    let closure = b"independent linked closure";
    let path = dir.path().join("gate-b-link-closure");
    fs::write(&path, closure).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let fd = File::open(dir.path()).unwrap();
    let uid = fd.metadata().unwrap().uid();
    let archive = OwnerArchive::new(fd, uid, raw_sha256(b"record")).unwrap();
    let attempt = attempt();
    let export = export_identity();
    let policy = raw_sha256(b"plan");
    let freeze = raw_sha256(b"freeze");
    let executable = raw_sha256(b"elf");
    let settlement = raw_sha256(b"build result");
    let mut decision = json!({
        "schema": HOSTED_LINK_SCHEMA,
        "disposition": "no_interference_in_exact_closure",
        "attempt": attempt, "export": export,
        "harnessFreezeSha256": freeze, "executionPolicySha256": policy,
        "linkedClosureSha256": raw_sha256(closure),
        "executableSha256": executable,
        "buildSettlementSha256": settlement,
    });
    let check = |decision: &serde_json::Value, artifact: &str, build: &str| {
        check_hosted_link(
            &archive,
            &serde_json::to_vec(decision).unwrap(),
            &attempt,
            &export,
            &policy,
            &freeze,
            artifact,
            build,
        )
    };
    assert_eq!(
        check(&decision, &executable, &settlement).unwrap(),
        raw_sha256(closure)
    );
    assert!(check(&decision, &executable, &raw_sha256(b"other build")).is_err());
    assert!(check(&decision, &raw_sha256(b"other executable"), &settlement).is_err());
    decision["schema"] = json!(LINK_SCHEMA);
    assert!(check(&decision, &executable, &settlement).is_err());
    decision
        .as_object_mut()
        .unwrap()
        .remove("buildSettlementSha256");
    assert!(check(&decision, &executable, &settlement).is_err());
}
