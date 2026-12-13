use super::*;
use std::os::unix::fs::symlink;

fn subject() -> BuildSubject {
    BuildSubject {
        attempt: serde_json::from_value(json!({
            "rootId": "campaign-root", "identity": {
                "runId": "run", "sliceNumber": 1, "attemptId": "attempt", "planVersion": "1"
            },
            "revision": "0".repeat(64), "objectiveSha256": "1".repeat(64),
            "baseline": {"acceptedCommit": "a".repeat(40), "acceptedTree": "b".repeat(40),
                         "interSliceCommit": "a".repeat(40)},
            "approvalId": "approval", "approvalSha256": "2".repeat(64),
            "attemptId": "3".repeat(64), "operationId": "4".repeat(64),
            "serverJobSha256": "5".repeat(64), "hostSelectionSha256": "6".repeat(64),
            "taskSha256": "7".repeat(64), "taskByteBound": 10, "expiresAtUnixMs": 20
        }))
        .unwrap(),
        parent: "a".repeat(40),
        commit: "b".repeat(40),
        tree: "c".repeat(40),
        task_patch_digest: "d".repeat(64),
        gate_a_receipt_sha256: "e".repeat(64),
        execution_policy_sha256: "f".repeat(64),
    }
}

fn archive() -> (tempfile::TempDir, AttemptArchive) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("attempt");
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    let dir = File::from(open(&path, DIR, Mode::empty()).unwrap());
    (
        temp,
        AttemptArchive {
            path,
            dir,
            mode: 0o700,
            gid: None,
        },
    )
}

fn collect_fixture(output: &str) -> Result<SettledStreams> {
    let mut child = Command::new("/bin/sh")
        .args(["-c", output])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    collect(&mut child, Duration::from_secs(2), 1024)
}

fn retain(archive: &AttemptArchive) -> Result<String> {
    archive.retain_build(
        subject(),
        &digest(b"intent"),
        &digest(b"build integrity"),
        &digest(b"build closure"),
        collect_fixture("printf '\\177ELFinert'; printf diagnostics >&2")?,
    )
}

#[test]
fn retains_exact_build_output_without_selecting_it_for_execution() {
    let (_temp, archive) = archive();
    let sha = retain(&archive).unwrap();
    let retained = archive.read_build(&subject()).unwrap();
    assert_eq!(retained.sha256, sha);
    assert_eq!(retained.record.build_intent_sha256, digest(b"intent"));
    assert_eq!(retained.record.executable_sha256, digest(b"\x7fELFinert"));
    assert_eq!(
        archive.read(BUILD_DIAGNOSTICS, 20, 0o400).unwrap(),
        b"diagnostics"
    );
    assert!(retain(&archive).is_err());
    assert_eq!(archive.read_build(&subject()).unwrap().sha256, sha);
    let mut other = subject();
    other.gate_a_receipt_sha256 = digest(b"other Gate A");
    assert!(archive.read_build(&other).is_err());
}

#[test]
fn neither_failed_launch_nor_partial_archive_supplies_a_build_settlement() {
    let (_temp, archive) = archive();
    assert!(collect_fixture("printf '\\177ELFlookalike'; exit 23").is_err());
    let stream = collect_fixture("printf not-elf").unwrap();
    assert!(
        archive
            .retain_build(
                subject(),
                &"0".repeat(64),
                &"1".repeat(64),
                &"2".repeat(64),
                stream
            )
            .is_err()
    );
    assert!(!archive.path.join(LINKED_BINARY).exists());
    archive
        .write(LINKED_BINARY, b"\x7fELFpartial", Mode::RUSR | Mode::XUSR)
        .unwrap();
    assert!(archive.read_build(&subject()).is_err());
    assert!(retain(&archive).is_err());
    assert!(!archive.path.join(BUILD_RESULT).exists());
}

#[test]
fn readback_rejects_linked_members_and_crossed_executable_bytes() {
    let (_temp, archive) = archive();
    retain(&archive).unwrap();
    let elf = archive.path.join(LINKED_BINARY);
    let other = archive.path.join("other");
    fs::hard_link(&elf, &other).unwrap();
    assert!(archive.read_build(&subject()).is_err());
    fs::remove_file(&elf).unwrap();
    symlink(&other, &elf).unwrap();
    assert!(archive.read_build(&subject()).is_err());
    fs::remove_file(&elf).unwrap();
    archive
        .write(LINKED_BINARY, b"\x7fELFsubstitute", Mode::RUSR | Mode::XUSR)
        .unwrap();
    assert!(archive.read_build(&subject()).is_err());
}
