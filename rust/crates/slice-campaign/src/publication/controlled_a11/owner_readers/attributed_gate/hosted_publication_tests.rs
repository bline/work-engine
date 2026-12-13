use super::*;
use crate::publication::controlled_a11::{
    gate_b_cases::tests::capture,
    tests::{attempt, export_identity},
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn put(dir: &Path, name: &str, bytes: &[u8], mode: u32) -> String {
    let path = dir.join(name);
    if path.exists() {
        fs::remove_file(&path).unwrap();
    }
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    raw_sha256(bytes)
}

fn archive(dir: &Path, pin: &str) -> OwnerArchive {
    let fd = File::open(dir).unwrap();
    OwnerArchive::new(
        fd.try_clone().unwrap(),
        fd.metadata().unwrap().uid(),
        pin.into(),
    )
    .unwrap()
}

#[test]
fn hosted_gate_b_publication_rejoins_retained_build_and_never_uses_legacy_reader() {
    let gate = tempfile::tempdir().unwrap();
    let link = tempfile::tempdir().unwrap();
    let g = gate.path();
    let l = link.path();
    for path in [g, l] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let attempt = attempt();
    let identity = export_identity();
    let parent = "a".repeat(40);
    let gate_a = raw_sha256(b"Gate A");
    let policy = raw_sha256(b"protected execution policy");
    let freeze = raw_sha256(b"frozen evaluator manifest");
    let build_intent = raw_sha256(b"consumed Build");
    let build_integrity = raw_sha256(b"independent Build decision");
    let build_closure = raw_sha256(b"independent Build closure");
    let run_intent = raw_sha256(b"consumed Run");
    let ids = ["a", "b"];
    let cases = ids.map(str::to_string);
    let oracle = capture(&ids, true);
    let stdout = capture(&ids, false);
    let terminal: Vec<_> = stdout
        .split_inclusive(|b| *b == b'\n')
        .flat_map(|line| {
            line.strip_prefix(b"a11_case_observation_v1 ")
                .unwrap()
                .iter()
                .copied()
        })
        .collect();
    let executable = b"\x7fELF inert artifact fixture";
    let executable_sha = put(g, "gate-b-build-executable", executable, 0o500);
    let build = serde_json::to_vec(&json!({
        "schema":"work-engine.controlled-a11.gate-b-build-settlement.v1",
        "subject":{"attempt":attempt, "parent":parent, "commit":identity.commit, "tree":identity.tree,
            "taskPatchDigest":identity.task_patch_digest, "gateAReceiptSha256":gate_a,
            "executionPolicySha256":policy},
        "buildIntentSha256":build_intent, "buildIntegritySha256":build_integrity,
        "buildClosureSha256":build_closure, "executableSha256":executable_sha,
        "stderrSha256":raw_sha256(b""),
    })).unwrap();
    let settlement = put(g, "gate-b-build-settlement.json", &build, 0o400);
    let closure = put(l, "gate-b-link-closure", b"independent Run closure", 0o400);
    let link_pin = put(l, "gate-b-link-integrity.json", &serde_json::to_vec(&json!({
        "schema":HOSTED_LINK_SCHEMA, "disposition":"no_interference_in_exact_closure",
        "attempt":attempt, "export":identity, "harnessFreezeSha256":freeze,
        "executionPolicySha256":policy, "linkedClosureSha256":closure, "executableSha256":executable_sha,
        "buildSettlementSha256":settlement,
    })).unwrap(), 0o400);
    let harness = ObservedHarness {
        freeze_manifest_sha256: freeze.clone(),
        freeze_entries_sha256: freeze,
        freeze_entry_count: 1,
        harness_version: "terminal fixture".into(),
        cases_sha256: raw_sha256(&oracle),
    };
    let encode = |capture: &[u8]| {
        hosted_publication::encode_scope(
            &attempt,
            identity.clone(),
            &gate_a,
            &policy,
            &link_pin,
            &closure,
            &executable_sha,
            &settlement,
            hosted_publication::HostedGateBRunCapture {
                producer: "protected keeper",
                harness: harness.clone(),
                case_ids: &cases,
                oracle: &oracle,
                terminal: capture,
                run_intent_sha256: &run_intent,
            },
        )
    };
    assert!(encode(&stdout).is_err());
    assert!(encode(&terminal[..terminal.len() - 1]).is_err());
    let integrity = IntegrityOwner::selected(archive(l, &link_pin), u32::MAX).unwrap();
    let observe = |capture: &[u8], accept_intent: bool| {
        let encoded = encode(capture).unwrap();
        put(g, "gate-b-terminal", capture, 0o400);
        put(g, "gate-b-oracle", &oracle, 0o400);
        put(g, "gate-b-terminal-execution", &encoded.execution, 0o400);
        let gate_pin = put(g, "gate-b-result.json", &encoded.result, 0o400);
        let keeper = archive(g, &gate_pin);
        assert!(
            read(
                &keeper,
                Some(&integrity),
                &cases,
                &policy,
                &attempt,
                &identity
            )
            .is_err()
        );
        hosted_readback::read_scope(
            &keeper,
            &integrity,
            &cases,
            &policy,
            &attempt,
            &identity,
            &parent,
            &gate_a,
            |seen| {
                if !accept_intent {
                    return Err(invalid("selected Run intent unavailable"));
                }
                assert_eq!(seen.run_intent_sha256, run_intent);
                assert_eq!(seen.build_intent_sha256, build_intent);
                assert_eq!(seen.build_settlement_sha256, settlement);
                assert_eq!(seen.build_integrity_sha256, build_integrity);
                assert_eq!(seen.build_closure_sha256, build_closure);
                assert_eq!(seen.run_integrity_sha256, link_pin);
                assert_eq!(seen.run_closure_sha256, closure);
                Ok(())
            },
        )
    };
    assert_eq!(
        observe(&terminal, true).unwrap().unwrap().verdict,
        GateBVerdict::Passed
    );
    assert!(observe(&terminal, false).is_err());
    let mismatch = std::str::from_utf8(&terminal).unwrap().replacen(
        "historical or different decision revision",
        "other refusal reason",
        1,
    );
    assert_eq!(
        observe(mismatch.as_bytes(), true).unwrap().unwrap().verdict,
        GateBVerdict::Failed
    );
    put(
        g,
        "gate-b-build-executable",
        b"\x7fELF other artifact",
        0o500,
    );
    assert!(observe(&terminal, true).is_err());
    put(g, "gate-b-build-executable", executable, 0o500);
    put(
        g,
        "gate-b-build-settlement.json",
        b"crossed retained Build",
        0o400,
    );
    assert!(observe(&terminal, true).is_err());
}
