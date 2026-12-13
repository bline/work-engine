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
fn terminal_gate_readback_requires_exact_link_decision_exit_and_per_case_rows() {
    use super::super::gate_b_cases::tests::capture;
    let ids = ["a", "b"];
    let cases = ids.map(str::to_owned);
    let oracle = capture(&ids, true);
    let stdout = capture(&ids, false);
    let bare = |capture: &[u8]| {
        let mut terminal = Vec::new();
        for l in capture.split_inclusive(|b| *b == b'\n') {
            terminal.extend(l.strip_prefix(b"a11_case_observation_v1 ").unwrap());
        }
        terminal
    };
    let terminal = bare(&stdout);
    let different = bare(&capture(&[ids[0]], false));
    let gate_a = raw_sha256(b"checked Gate A");
    let policy = raw_sha256(b"pinned policy");
    let freeze = raw_sha256(b"frozen evaluator");
    let exe = raw_sha256(b"exact linked executable");
    let attempt = attempt();
    let export = export_identity();
    let run = |terminal: &[u8], change: Option<(&str, Value)>, approved: bool| {
        let gate = keeper_dir();
        let integrity = keeper_dir();
        let link_closure = put(integrity.path(), "gate-b-link-closure", b"resolved closure including exact export");
        let link = put(integrity.path(), "gate-b-link-integrity.json", &serde_json::to_vec(&json!({
            "schema":"work-engine.controlled-a11.gate-b-link-integrity.v1",
            "disposition": if approved { "no_interference_in_exact_closure" } else { "unestablished" },
            "attempt":attempt, "export":export, "harnessFreezeSha256":freeze,
            "executionPolicySha256":policy, "linkedClosureSha256":link_closure, "executableSha256":exe,
        })).unwrap());
        let terminal_sha = if terminal.is_empty() { raw_sha256(terminal) }
            else { put(gate.path(), "gate-b-terminal", terminal) };
        let mut execution = json!({
            "schema":"work-engine.controlled-a11.gate-b-terminal-execution.v1",
            "attempt":attempt, "export":export, "gateAReceiptSha256":gate_a,
            "executionPolicySha256":policy, "linkIntegritySha256":link, "linkedClosureSha256":link_closure,
            "executableSha256":exe, "terminalSha256":terminal_sha,
            "exitCode":0, "exactChildReaped":true, "terminalEof":true, "writerScopeSettled":true,
        });
        if let Some((key, val)) = change { execution[key] = val; }
        let execution = put(gate.path(), "gate-b-terminal-execution", &serde_json::to_vec(&execution).unwrap());
        let oracle_digest = put(gate.path(), "gate-b-oracle", &oracle);
        let record = put(gate.path(), "gate-b-result.json", &serde_json::to_vec(&json!({
            "schema":"work-engine.controlled-a11.gate-b.v3", "attempt":attempt, "export":export,
            "producer":"keeper", "gateAReceiptSha256":gate_a, "executionPolicySha256":policy,
            "linkIntegritySha256":link, "executionSha256":execution,
            "harness": { "freezeManifestSha256":freeze, "freezeEntriesSha256":freeze,
                "freezeEntryCount":7, "harnessVersion":"terminal-v1", "casesSha256":oracle_digest },
        })).unwrap());
        let keep = |dir: &Path, pin| {
            let fd = File::open(dir).unwrap();
            let uid = fd.metadata().unwrap().uid();
            OwnerArchive::new(fd, uid, pin).unwrap()
        };
        let integrity = attributed_gate::IntegrityOwner::selected(keep(integrity.path(), link), u32::MAX).unwrap();
        attributed_gate::read(&keep(gate.path(), record), Some(&integrity), &cases, &policy, &attempt, &export)
    };
    assert_eq!(run(&terminal, None, true).unwrap().unwrap().verdict, GateBVerdict::Passed);
    assert!(run(&terminal, None, false).is_err());
    for capture in [&stdout[..], &different[..], &[][..], &[terminal.clone(), terminal.clone()].concat()[..]] {
        assert!(run(capture, None, true).is_err());
    }
    let mut crossed = export.clone();
    crossed.commit = "f".repeat(40);
    for change in [("exactChildReaped", json!(false)), ("terminalEof", json!(false)),
        ("writerScopeSettled", json!(false)), ("exitCode", json!(101)),
        ("executableSha256", json!(raw_sha256(b"other linked code"))), ("export", json!(crossed))] {
        assert!(run(&terminal, Some(change), true).is_err());
    }
    let nonmatch = std::str::from_utf8(&terminal)
        .unwrap()
        .replacen("historical or different decision revision", "different reason", 1);
    assert_eq!(run(nonmatch.as_bytes(), None, true).unwrap().unwrap().verdict, GateBVerdict::Failed);
}

#[test]
fn unattributed_lookalike_never_becomes_gate_b_and_d7_stays_independent() {
    let gate = keeper_dir();
    let d7 = keeper_dir();
    let pins = pins();
    let policy = raw_sha256(b"inert execution policy");
    use super::super::gate_b_cases::tests::capture;
    let ids = ["a", "b", "c"];
    let cases = ids.map(str::to_owned).to_vec();
    let oracle = capture(&ids, true);
    // This child has no traversal of the evaluator/target at all. It can
    // produce the same prefix and typed rows as the old shared stdout route.
    let output = std::process::Command::new("/usr/bin/printf")
        .args(["%s", std::str::from_utf8(&capture(&ids, false)).unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = output.stdout;
    let gate_a = raw_sha256(b"inert gate A");
    let execution = serde_json::to_vec(&json!({
        "schema":"work-engine.controlled-a11.gate-b-execution.v1",
        "attempt":attempt(), "export":export_identity(), "gateAReceiptSha256":gate_a,
        "executionPolicySha256":policy, "target":"validated_bundle", "exitCode":0,
        "stdoutSha256":raw_sha256(&stdout),
    }))
    .unwrap();
    let cleanup = serde_json::to_vec(&json!({
        "schema":"work-engine.controlled-a11.gate-b-cleanup.v1",
        "executionSha256":raw_sha256(&execution), "settled":true,
    }))
    .unwrap();
    let harness = ObservedHarness {
        freeze_manifest_sha256: pins.harness.freeze_manifest_sha256,
        freeze_entries_sha256: pins.harness.freeze_entries_sha256,
        freeze_entry_count: pins.harness.freeze_entry_count,
        harness_version: pins.harness.harness_version,
        cases_sha256: raw_sha256(&oracle),
    };
    let scope = FeatureScope {
        attempt: &attempt(),
        export: &export_identity(),
        gate_a: &gate_a,
        policy: &policy,
    };
    let input = || GateBArchiveInput {
        producer: &pins.gate_b_producer,
        harness: &harness,
        case_ids: &cases,
        frozen_oracle: &oracle,
        feature_stdout: &stdout,
        execution_record: &execution,
        cleanup_record: &cleanup,
    };
    assert!(
        assemble_gate_b_archive(
            &scope,
            GateBArchiveInput {
                cleanup_record: b"{}",
                ..input()
            }
        )
        .is_err()
    );
    assert!(
        assemble_gate_b_archive(
            &scope,
            GateBArchiveInput {
                feature_stdout: &oracle,
                ..input()
            }
        )
        .is_err()
    );
    let mut archive = assemble_gate_b_archive(&scope, input()).unwrap();
    let (name, bytes) = archive.pop().unwrap();
    assert_eq!(name, "gate-b-result.json");
    let gate_digest = put(gate.path(), &name, &bytes);
    for (name, bytes) in &archive {
        if !name.starts_with("gate-b-case-") {
            put(gate.path(), name, bytes);
        }
    }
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
    assert!(
        RetainedReaders::new(
            keep(gate.path(), &gate_digest),
            keep(d7.path(), &d7_digest),
            u32::MAX,
            cases.clone(),
            policy.clone(),
            None,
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
        link_integrity: None,
    };
    assert!(
        readers
            .check_unattributed_archive_for_replay(&attempt(), &export_identity())
            .is_err(),
        "case flags alone are insufficient"
    );
    for (name, bytes) in archive {
        if name.starts_with("gate-b-case-") {
            put(gate.path(), &name, &bytes);
        }
    }
    let seen = readers
        .check_unattributed_archive_for_replay(&attempt(), &export_identity())
        .unwrap()
        .unwrap();
    assert_eq!(
        seen.cases_passed, 3,
        "byte checks alone accept the lookalike"
    );
    assert!(matches!(
        readers.read_gate_b(&attempt(), &export_identity()),
        OwnerReadback::Unresolved(reason) if reason.contains("keeper-attributed")
    ));
    let mut crossed = attempt();
    crossed.approval_sha256 = raw_sha256(b"crossed");
    assert!(
        readers
            .check_unattributed_archive_for_replay(&crossed, &export_identity())
            .is_err()
    );
    let mut crossed_export = export_identity();
    crossed_export.commit = "d".repeat(40);
    assert!(
        readers
            .check_unattributed_archive_for_replay(&attempt(), &crossed_export)
            .is_err()
    );
    // Even a fresh keeper pin over a syntactically stronger self-assertion
    // cannot establish that the typed return came from the selected call.
    let claimed = serde_json::to_vec(&json!({
        "schema":"work-engine.controlled-a11.gate-b.v2",
        "attempt":attempt(), "export":export_identity(),
        "producer":pins.gate_b_producer,
        "typedReturnAttribution":"keeper-observed",
        "verdict":"passed",
    }))
    .unwrap();
    let asserted = keeper_dir();
    let pin = put(asserted.path(), "gate-b-result.json", &claimed);
    readers.gate_b = keep(asserted.path(), &pin);
    assert!(matches!(
        readers.read_gate_b(&attempt(), &export_identity()),
        OwnerReadback::Unresolved(reason) if reason.contains("keeper-attributed")
    ));
    readers.gate_b = keep(gate.path(), &gate_digest);
    readers.cases.swap(1, 2);
    assert!(
        readers
            .check_unattributed_archive_for_replay(&attempt(), &export_identity())
            .is_err()
    );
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
