use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::*;
use crate::test_support::setup;

const NOW: i64 = 1_800_000_000_000;

/// A fresh controlled pre-build root at `Implementing`, plus one owner approval.
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    prebuild: Vec<u8>,
    prebuild_sha256: String,
    expected: CampaignRef,
    approval: Value,
}

impl Fixture {
    fn new() -> Self {
        let (temp, repository, workspace, mut identity, baseline, _) = setup();
        identity.run_id = "isolated-controlled".into();
        identity.attempt_id = "first-build".into();
        let root = temp.path().join("prebuild-campaign");
        let objective = raw_sha256(b"fixture approved objective");
        let prebuild = serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "root": root,
            "repository": repository,
            "workspace": workspace,
            "identity": identity,
            "acceptedBoundary": {"reference": "fixture approved objective", "sha256": objective},
            "baseline": baseline,
            "writerIdentity": "isolated-writer",
        }))
        .unwrap();
        let prebuild_sha256 = raw_sha256(&prebuild);
        let fresh = prebuild::start(Some(&prebuild_sha256), &prebuild).unwrap();
        let expected = fresh.reference().clone();
        let approval = json!({
            "schemaVersion": 1,
            "approvalId": "owner-approval-1",
            "rootId": expected.root_id,
            "identity": identity,
            "objectiveSha256": objective,
            "baseline": baseline,
            "serverJobSha256": raw_sha256(b"server job"),
            "hostSelectionSha256": raw_sha256(b"typed host selection"),
            "taskSha256": raw_sha256(b"opaque task"),
            "taskByteBound": 4096,
            "expiresAtUnixMs": NOW + 60_000,
        });
        FIXTURE_NOW_MS.set(Some(NOW));
        LOSE_COMMIT_ACKNOWLEDGMENT.set(false);
        Self {
            _temp: temp,
            root,
            prebuild,
            prebuild_sha256,
            expected,
            approval,
        }
    }

    fn approval_bytes(&self) -> (Vec<u8>, String) {
        let bytes = serde_json::to_vec(&self.approval).unwrap();
        let digest = raw_sha256(&bytes);
        (bytes, digest)
    }

    fn with<R>(&self, f: impl FnOnce(OwnerPins<'_>) -> R) -> R {
        self.with_approval(&self.approval, f)
    }

    fn with_approval<R>(&self, approval: &Value, f: impl FnOnce(OwnerPins<'_>) -> R) -> R {
        let bytes = serde_json::to_vec(approval).unwrap();
        let digest = raw_sha256(&bytes);
        f(OwnerPins {
            prebuild_selected_sha256: Some(&self.prebuild_sha256),
            prebuild_document: &self.prebuild,
            approval_selected_sha256: Some(&digest),
            approval_document: &bytes,
        })
    }

    fn commit(&self) -> std::result::Result<CommittedBuilderAttempt, AdmissionError> {
        self.with(|pins| commit(pins, &self.expected))
    }

    fn reconcile(&self) -> AttemptHistory {
        self.with(reconcile).unwrap()
    }

    /// Hold the exclusive writer lock: any later open of this root fails.
    fn hold_writer(&self) -> Campaign {
        Campaign::open(prebuild::config(Some(&self.prebuild_sha256), &self.prebuild).unwrap())
            .unwrap()
    }

    fn admission_tables(&self) -> i64 {
        let conn = rusqlite::Connection::open_with_flags(
            self.root.join("slice-campaign.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'controlled_builder_%'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }
}

/// Names, sizes, inodes and modification times of every entry under `root`.
fn listing(root: &Path) -> BTreeMap<PathBuf, (u64, u64, i64, i64)> {
    let mut out = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                pending.push(path.clone());
            }
            out.insert(
                path,
                (meta.len(), meta.ino(), meta.mtime(), meta.mtime_nsec()),
            );
        }
    }
    out
}

fn refusal(result: std::result::Result<CommittedBuilderAttempt, AdmissionError>) -> String {
    match result {
        Err(AdmissionError::Refused(error)) => error.to_string(),
        other => panic!("expected refusal before commit, got {other:?}"),
    }
}

#[test]
fn unconfigured_approval_refuses_before_any_read() {
    let fixture = Fixture::new();
    let before = listing(fixture._temp.path());
    // Neither document is parsed: both are garbage and the pre-build pin is absent.
    let pins = OwnerPins {
        prebuild_selected_sha256: None,
        prebuild_document: b"not json",
        approval_selected_sha256: None,
        approval_document: b"not json",
    };
    let error = refusal(commit(pins, &fixture.expected));
    assert!(error.contains("not configured"), "{error}");
    assert!(
        reconcile(pins)
            .unwrap_err()
            .to_string()
            .contains("not configured")
    );
    assert!(
        revoke(pins)
            .unwrap_err()
            .to_string()
            .contains("not configured")
    );
    assert_eq!(listing(fixture._temp.path()), before);
}

#[test]
fn commit_pins_the_current_attempt_once_and_reconcile_observes_it() {
    let fixture = Fixture::new();
    let committed = fixture.commit().unwrap();
    let key = committed.key().clone();
    assert_eq!(key.root_id, fixture.expected.root_id);
    assert_eq!(key.identity, fixture.expected.identity);
    assert_eq!(key.revision, fixture.expected.revision);
    assert_eq!(
        key.objective_sha256,
        raw_sha256(b"fixture approved objective")
    );
    assert_eq!(key.task_byte_bound, 4096);
    let (attempt, operation) = attempt_ids(&key.root_id, "owner-approval-1").unwrap();
    assert_eq!(
        (key.attempt_id.as_str(), key.operation_id.as_str()),
        (attempt.as_str(), operation.as_str())
    );
    let serialized = serde_json::to_string(&key).unwrap();
    assert!(!serialized.contains("opaque task") && !serialized.contains("locator"));
    assert_eq!(fixture.reconcile(), AttemptHistory::Committed(key));

    let duplicate = refusal(fixture.commit());
    assert!(duplicate.contains("already committed"), "{duplicate}");
}

#[test]
fn stale_head_refuses_inside_the_owner_transaction_without_commit() {
    let fixture = Fixture::new();
    let stale = CampaignRef {
        revision: CampaignRevision::new(raw_sha256(b"other head")).unwrap(),
        ..fixture.expected.clone()
    };
    let error = refusal(fixture.with(|pins| commit(pins, &stale)));
    assert!(error.contains("current implementing revision"), "{error}");
    assert_eq!(fixture.admission_tables(), 0, "refusal committed no schema");
    assert_eq!(fixture.reconcile(), AttemptHistory::Absent);
    fixture.commit().unwrap();
}

#[test]
fn crossed_pins_and_expiry_refuse_before_opening_the_store() {
    let fixture = Fixture::new();
    let held = fixture.hold_writer();
    let crossings: [(&str, Value); 4] = [
        ("rootId", json!(raw_sha256(b"other root"))),
        ("objectiveSha256", json!(raw_sha256(b"other objective"))),
        (
            "baseline",
            json!({"acceptedCommit": "0".repeat(40), "acceptedTree": "1".repeat(40),
                   "interSliceCommit": "0".repeat(40)}),
        ),
        ("expiresAtUnixMs", json!(NOW)),
    ];
    for (field, value) in crossings {
        let mut crossed = fixture.approval.clone();
        crossed[field] = value;
        let error =
            refusal(fixture.with_approval(&crossed, |pins| commit(pins, &fixture.expected)));
        // The held writer lock would surface as a Root error if the store opened.
        assert!(!error.contains("writer"), "{field}: {error}");
    }
    let mut identity = fixture.expected.clone();
    identity.identity.run_id = "other-run".into();
    let error = refusal(fixture.with(|pins| commit(pins, &identity)));
    assert!(error.contains("outside the owner approval"), "{error}");
    drop(held);
    assert_eq!(fixture.admission_tables(), 0);
}

#[test]
fn changed_approval_bytes_refuse_against_the_owner_pin() {
    let fixture = Fixture::new();
    let (bytes, _) = fixture.approval_bytes();
    let pinned = raw_sha256(b"a different owner approval");
    let pins = OwnerPins {
        prebuild_selected_sha256: Some(&fixture.prebuild_sha256),
        prebuild_document: &fixture.prebuild,
        approval_selected_sha256: Some(&pinned),
        approval_document: &bytes,
    };
    let error = refusal(commit(pins, &fixture.expected));
    assert!(
        error.contains("differs from the current owner approval"),
        "{error}"
    );
}

#[test]
fn revocation_before_commit_refuses_and_after_commit_does_not_undo_it() {
    let fixture = Fixture::new();
    assert_eq!(fixture.with(revoke).unwrap(), AttemptHistory::Revoked);
    let error = refusal(fixture.commit());
    assert!(error.contains("revoked"), "{error}");
    assert_eq!(fixture.reconcile(), AttemptHistory::Revoked);

    let later = Fixture::new();
    let key = later.commit().unwrap().key().clone();
    assert_eq!(
        later.with(revoke).unwrap(),
        AttemptHistory::CommittedThenRevoked(key.clone())
    );
    assert_eq!(later.reconcile(), AttemptHistory::CommittedThenRevoked(key));
    assert!(refusal(later.commit()).contains("revoked"));
}

#[test]
fn lost_commit_acknowledgment_reconciles_the_same_attempt_and_never_recommits() {
    let fixture = Fixture::new();
    LOSE_COMMIT_ACKNOWLEDGMENT.set(true);
    let attempt_id = match fixture.commit() {
        Err(AdmissionError::OutcomeUnknown { attempt_id, .. }) => attempt_id,
        other => panic!("expected unknown outcome, got {other:?}"),
    };
    LOSE_COMMIT_ACKNOWLEDGMENT.set(false);
    match fixture.reconcile() {
        AttemptHistory::Committed(key) => assert_eq!(key.attempt_id, attempt_id),
        other => panic!("expected committed history, got {other:?}"),
    }
    assert!(refusal(fixture.commit()).contains("already committed"));
}
