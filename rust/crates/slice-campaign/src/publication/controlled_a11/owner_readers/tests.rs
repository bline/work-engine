use super::*;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use super::super::tests::{attempt, export_identity, pins};

fn put(dir: &Path, file: &str, bytes: &[u8]) -> String {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(file))
        .unwrap()
        .write_all(bytes)
        .unwrap();
    raw_sha256(bytes)
}

use std::path::Path;

fn keeper_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

#[test]
fn keeper_rechecks_pin_and_rejects_links() {
    let t = keeper_dir();
    let path = t.path();
    let pin = put(path, "record", b"one keeper record");
    let dir = File::open(path).unwrap();
    let uid = dir.metadata().unwrap().uid();
    let archive = OwnerArchive::new(dir, uid, pin.clone()).unwrap();
    assert!(archive.read("absent", 50, &pin).unwrap().is_none());
    assert!(archive.read("record", 8, &pin).is_err());
    assert_eq!(
        archive.read("record", 50, &pin).unwrap().unwrap(),
        b"one keeper record"
    );
    fs::write(path.join("record"), b"changed").unwrap();
    assert!(archive.read("record", 50, &pin).is_err());
    std::os::unix::fs::symlink("record", path.join("symlink")).unwrap();
    assert!(archive.read("symlink", 50, &pin).is_err());
    fs::hard_link(path.join("record"), path.join("alias")).unwrap();
    assert!(archive.read("record", 50, &raw_sha256(b"changed")).is_err());
}

#[test]
fn archive_requires_all_exact_cases_and_retained_effective_readback() {
    let gate = keeper_dir();
    let d7 = keeper_dir();
    let pins = pins();
    let policy = raw_sha256(b"inert execution policy");
    let case_records = ["a", "b", "c"].map(|id| {
        json!({
            "inputId":id, "checkedResultSha256":raw_sha256(id.as_bytes()), "passed":true,
        })
    });
    let gate_digest = put(
        gate.path(),
        "gate-b-result.json",
        &serde_json::to_vec(&json!({
            "schema": "work-engine.controlled-a11.gate-b.v1", "attempt": attempt(),
            "producer": pins.gate_b_producer, "export": export_identity(),
            "gateAReceiptSha256": raw_sha256(b"inert gate A"),
            "harness": {
                "freezeManifestSha256":pins.harness.freeze_manifest_sha256,
                "freezeEntriesSha256":pins.harness.freeze_entries_sha256,
                "freezeEntryCount":pins.harness.freeze_entry_count,
                "harnessVersion":pins.harness.harness_version,
                "casesSha256":pins.harness.cases_sha256,
            },
            "executionPolicySha256": policy,
            "executionSha256": put(gate.path(), "gate-b-execution", b"inert terminal"),
            "cleanupSha256": put(gate.path(), "gate-b-cleanup", b"inert cleanup"),
            "cases": case_records,
            "verdict": "passed",
        }))
        .unwrap(),
    );
    let d7_digest = put(
        d7.path(),
        "d7-result.json",
        &serde_json::to_vec(&json!({
            "schema": "work-engine.controlled-a11.d7.v1", "attempt": attempt(),
            "observer": pins.d7_observer, "actorSha256": pins.d7_actor_sha256,
            "confinementPolicySha256": pins.d7_confinement_policy_sha256,
            "enforcement": "effective", "status": "confined",
            "effectiveReadbackSha256": raw_sha256(b"inert observed-state bytes"),
        }))
        .unwrap(),
    );
    let keep = |dir: &Path, digest: &str| {
        let file = File::open(dir).unwrap();
        let uid = file.metadata().unwrap().uid();
        OwnerArchive::new(file, uid, digest.into()).unwrap()
    };
    let cases = vec!["a".to_owned(), "b".into(), "c".into()];
    assert!(
        RetainedReaders::new(
            keep(gate.path(), &gate_digest),
            keep(d7.path(), &d7_digest),
            u32::MAX,
            cases.clone(),
            policy.clone()
        )
        .is_err(),
        "one UID is not independent custody"
    );
    // Exercise byte-level readers only, bypassing the installer constructor
    // with same-UID facts. This is not a positive independent-keeper fixture.
    let mut readers = RetainedReaders {
        gate_b: keep(gate.path(), &gate_digest),
        d7: keep(d7.path(), &d7_digest),
        cases,
        execution_policy_sha256: policy,
    };
    assert!(
        readers.gate(&attempt(), &export_identity()).is_err(),
        "case flags alone are insufficient"
    );
    for (i, id) in ["a", "b", "c"].iter().enumerate() {
        put(gate.path(), &format!("gate-b-case-{i}"), id.as_bytes());
    }
    let seen = readers
        .gate(&attempt(), &export_identity())
        .unwrap()
        .unwrap();
    assert_eq!(seen.cases_passed, 3);
    let mut crossed = attempt();
    crossed.approval_sha256 = raw_sha256(b"crossed");
    assert!(readers.gate(&crossed, &export_identity()).is_err());
    readers.cases.swap(1, 2);
    assert!(readers.gate(&attempt(), &export_identity()).is_err());
    assert!(
        readers.confinement(&attempt()).is_err(),
        "summary alone is not the observed readback"
    );
    put(
        d7.path(),
        "d7-effective-readback",
        b"inert observed-state bytes",
    );
    assert_eq!(
        readers.confinement(&attempt()).unwrap().unwrap().status,
        D7Status::Confined
    );
    assert!(readers.confinement(&crossed).is_err());
}
