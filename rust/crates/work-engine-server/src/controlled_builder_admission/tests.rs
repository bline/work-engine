use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use slice_campaign::codec::raw_sha256;
use slice_campaign::controlled_builder_admission::{AttemptHistory, CommittedBuilderAttempt};
use slice_campaign::prebuild;
use work_engine_manual_host::pi_docker::controlled_builder::PiInitOnlyHost;

use super::*;

const BASELINE_BUNDLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../slice-campaign/tests/fixtures/vectors/",
    "4a4b1ad328857904b2aa50ecc7a3206d3d0e5962f88b69f3d12b703c33b99d45.bundle"
);

/// The Campaign's accepted baseline repository fixture, fetched into `temp`.
fn baseline_repository(temp: &Path) -> (PathBuf, PathBuf) {
    let repository = temp.join("repo");
    let workspace = temp.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let git = |args: &[&std::ffi::OsStr]| {
        assert!(
            std::process::Command::new("/usr/bin/git")
                .args(args)
                .status()
                .unwrap()
                .success()
        )
    };
    git(&[
        "init".as_ref(),
        "--bare".as_ref(),
        "-q".as_ref(),
        repository.as_os_str(),
    ]);
    git(&[
        "-C".as_ref(),
        repository.as_os_str(),
        "fetch".as_ref(),
        "-q".as_ref(),
        BASELINE_BUNDLE.as_ref(),
        "refs/*:refs/*".as_ref(),
    ]);
    (repository, workspace)
}

/// Fresh pre-build root at `Implementing`, one owner approval, and a private
/// Server operations root, all under one disposable directory.
struct Fixture {
    // Close the live owner before removing its disposable root.
    owner: StartedOwner,
    temp: tempfile::TempDir,
    expected: CampaignRef,
    operations: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let (repository, workspace) = baseline_repository(temp.path());
        let identity = json!({
            "runId": "isolated-controlled", "sliceNumber": 1,
            "attemptId": "first-build", "planVersion": "sc0-controlled-v1",
        });
        let baseline = json!({
            "acceptedCommit": "a8e074d765d94a7e816b7ab49db428fd4a760a9f",
            "acceptedTree": "17868afbf46ea53715981fce83171001c632b957",
            "interSliceCommit": "a8e074d765d94a7e816b7ab49db428fd4a760a9f",
        });
        let root = temp.path().join("prebuild-campaign");
        let objective = raw_sha256(b"fixture approved objective");
        let prebuild = serde_json::to_vec(&json!({
            "schemaVersion": 1, "root": root, "repository": repository, "workspace": workspace,
            "identity": identity,
            "acceptedBoundary": {"reference": "fixture approved objective", "sha256": objective},
            "baseline": baseline, "writerIdentity": "isolated-writer",
        }))
        .unwrap();
        let prebuild_sha256 = raw_sha256(&prebuild);
        let expected = prebuild::start(Some(&prebuild_sha256), &prebuild)
            .unwrap()
            .reference()
            .clone();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let approval = serde_json::to_vec(&json!({
            "schemaVersion": 1, "approvalId": "owner-approval-1", "rootId": expected.root_id,
            "identity": identity, "objectiveSha256": objective, "baseline": baseline,
            "serverJobSha256": raw_sha256(b"server job"),
            "hostSelectionSha256": raw_sha256(b"typed host selection"),
            "taskSha256": raw_sha256(b"opaque task"), "taskByteBound": 4096,
            "expiresAtUnixMs": now + 3_600_000,
        }))
        .unwrap();
        let operations = temp.path().join("server-operations");
        std::fs::create_dir(&operations).unwrap();
        std::fs::set_permissions(
            &operations,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let owner = StartupSelection {
            prebuild_sha256,
            prebuild_document: String::from_utf8(prebuild).unwrap(),
            current_approval: Some(String::from_utf8(approval).unwrap()),
            operations_root: None,
            dispatch: false,
            _export_source: None,
        }
        .start()
        .unwrap();
        Self {
            owner,
            temp,
            expected,
            operations,
        }
    }

    fn enter<H: ControlledBuilderHost>(
        &self,
        host: &H,
    ) -> Result<Entered<H::Joined>, EntryError<H::Joined>> {
        enter(host, &self.owner.campaign, &self.expected, &self.operations)
    }

    fn history(&self) -> AttemptHistory {
        self.owner.selection.reconcile_current().unwrap()
    }

    fn operation_entries(&self) -> usize {
        std::fs::read_dir(&self.operations).unwrap().count()
    }
}

/// Inert test Host: records what the Server bound before the single entry.
/// Its joined value is a test observation, not a Held result.
#[derive(Default)]
struct InertHost {
    calls: Cell<u32>,
    fail: Option<fn() -> HostEntryFailure>,
    block_result_record: bool,
    join_drops: Rc<Cell<u32>>,
    seen: RefCell<Option<(String, Value, Value)>>,
}

#[derive(Debug)]
struct InertJoined {
    attempt_id: String,
    drops: Rc<Cell<u32>>,
}

impl Drop for InertJoined {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
    }
}

impl ControlledBuilderHost for InertHost {
    type Joined = InertJoined;

    fn held_continuation(&self) -> Result<(), MissingHeldEdge> {
        Ok(())
    }

    fn verify_selection(&self, key: &ControlledAttemptKey) -> Result<(), String> {
        if key.host_selection_sha256 == raw_sha256(b"typed host selection")
            && key.server_job_sha256 == raw_sha256(b"server job")
        {
            return Ok(());
        }
        Err("inert Host and job selection differs".into())
    }

    fn enter(
        &self,
        attempt: CommittedBuilderAttempt,
        operation_dir: &Path,
    ) -> Result<InertJoined, HostEntryFailure> {
        self.calls.set(self.calls.get() + 1);
        let read = |name: &str| -> Value {
            serde_json::from_slice(&std::fs::read(operation_dir.join(name)).unwrap()).unwrap()
        };
        assert!(!operation_dir.join("entry-result.json").exists());
        *self.seen.borrow_mut() = Some((
            attempt.key().operation_id.clone(),
            read("binding.json"),
            read("entry-attempt.json"),
        ));
        if let Some(fail) = self.fail {
            return Err(fail());
        }
        if self.block_result_record {
            std::fs::create_dir(operation_dir.join("entry-result.json")).unwrap();
        }
        Ok(InertJoined {
            attempt_id: attempt.key().attempt_id.clone(),
            drops: Rc::clone(&self.join_drops),
        })
    }
}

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

#[test]
fn actual_host_without_held_continuation_refuses_before_any_read_or_commit() {
    let fixture = Fixture::new();
    let before = listing(fixture.temp.path());
    let missing = fixture.temp.path().join("absent-operations-root");
    match enter(
        &PiInitOnlyHost::default(),
        &fixture.owner.campaign,
        &fixture.expected,
        &missing,
    ) {
        Err(EntryError::Disabled(edge)) => {
            assert!(edge.to_string().contains("Held continuation"))
        }
        other => panic!("expected disabled entry, got {other:?}"),
    }
    assert_eq!(listing(fixture.temp.path()), before);
    assert_eq!(fixture.history(), AttemptHistory::Absent);
}

#[test]
fn protected_dispatch_defaults_off_and_opt_in_has_no_partial_entry() {
    let base = json!({"prebuild_sha256":"not loaded","prebuild_document":"not loaded"});
    let startup: StartupSelection = serde_json::from_value(base.clone()).unwrap();
    assert!(!startup.dispatch);
    assert!(
        require_dispatch(startup.dispatch)
            .unwrap_err()
            .contains("disabled")
    );
    let mut opt_in = base;
    opt_in["dispatch"] = json!(true);
    let startup: StartupSelection = serde_json::from_value(opt_in).unwrap();
    let decoy = tempfile::NamedTempFile::new().unwrap();
    assert!(
        matches!(startup.start_protected(Path::new("/unopened"), decoy.as_file(), "unused"),
        Err(reason) if reason.contains("no exclusive Held successor receiver"))
    );
}

#[test]
fn inert_positive_dispatch_commits_binds_then_enters_once() {
    let fixture = Fixture::new();
    let host = InertHost::default();
    let entered = fixture.enter(&host).unwrap();
    assert_eq!(host.calls.get(), 1);
    assert_eq!(entered.joined.attempt_id, entered.key.attempt_id);
    assert_eq!(
        entered.operation_dir,
        fixture.operations.join(&entered.key.operation_id)
    );
    assert_eq!(
        fixture.history(),
        AttemptHistory::Committed(entered.key.clone())
    );

    let (operation, binding, attempt) = host.seen.borrow_mut().take().unwrap();
    assert_eq!(operation, entered.key.operation_id);
    assert_eq!(binding["key"], serde_json::to_value(&entered.key).unwrap());
    assert_eq!(attempt["state"], "uncertain");
    let bound = std::fs::read(entered.operation_dir.join("binding.json")).unwrap();
    assert!(!String::from_utf8(bound).unwrap().contains("opaque task"));
    let result: Value = serde_json::from_slice(
        &std::fs::read(entered.operation_dir.join("entry-result.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(result["state"], "joined");
    // The closed entry is not a generic coding job operation.
    assert!(!crate::job::operation("controlled_builder_entry"));

    match fixture.enter(&host) {
        Err(EntryError::BeforeCommit(reason)) => assert!(reason.contains("already committed")),
        other => panic!("expected duplicate refusal, got {other:?}"),
    }
    assert_eq!(host.calls.get(), 1);
    assert_eq!(fixture.operation_entries(), 1);
}

#[test]
fn stale_head_refuses_before_commit_and_before_any_server_or_host_effect() {
    let fixture = Fixture::new();
    let host = InertHost::default();
    let stale = CampaignRef {
        revision: slice_campaign::CampaignRevision::new(raw_sha256(b"other head")).unwrap(),
        ..fixture.expected.clone()
    };
    match enter(&host, &fixture.owner.campaign, &stale, &fixture.operations) {
        Err(EntryError::BeforeCommit(reason)) => assert!(reason.contains("implementing revision")),
        other => panic!("expected refusal before commit, got {other:?}"),
    }
    assert_eq!(host.calls.get(), 0);
    assert_eq!(fixture.operation_entries(), 0);
    assert_eq!(fixture.history(), AttemptHistory::Absent);
}

#[test]
fn host_failure_after_commit_stays_committed_unresolved_and_is_not_retried() {
    for (fail, stage, state) in [
        (
            (|| HostEntryFailure::BeforeEffect("inert refusal".into())) as fn() -> HostEntryFailure,
            "host_refused_before_effect",
            "host_refused_before_effect",
        ),
        (
            || HostEntryFailure::Unknown("inert loss".into()),
            "host_outcome_unknown",
            "uncertain",
        ),
    ] {
        let fixture = Fixture::new();
        let host = InertHost {
            fail: Some(fail),
            ..InertHost::default()
        };
        let key = match fixture.enter(&host) {
            Err(EntryError::AfterCommit {
                key,
                stage: seen,
                reason,
            }) => {
                assert_eq!(seen, stage);
                assert!(reason.starts_with("inert "), "{reason}");
                *key
            }
            other => panic!("expected failure after commit, got {other:?}"),
        };
        assert_eq!(host.calls.get(), 1);
        assert_eq!(fixture.history(), AttemptHistory::Committed(key.clone()));
        let result: Value = serde_json::from_slice(
            &std::fs::read(
                fixture
                    .operations
                    .join(&key.operation_id)
                    .join("entry-result.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(result["state"], state);
        assert!(matches!(
            fixture.enter(&host),
            Err(EntryError::BeforeCommit(_))
        ));
        assert_eq!(host.calls.get(), 1);
    }
}

#[test]
fn unrecorded_join_returns_ownership_of_the_same_attempt_without_retry() {
    let fixture = Fixture::new();
    let host = InertHost {
        block_result_record: true,
        ..InertHost::default()
    };
    let entry = match fixture.enter(&host) {
        Err(EntryError::JoinUnrecorded { entry, reason }) => {
            assert!(!reason.is_empty());
            entry
        }
        other => panic!("expected unrecorded join, got {other:?}"),
    };
    assert_eq!(entry.joined.attempt_id, entry.key.attempt_id);
    assert_eq!(host.join_drops.get(), 0);
    assert_eq!(
        fixture.history(),
        AttemptHistory::Committed(entry.key.clone())
    );
    let attempt: Value = serde_json::from_slice(
        &std::fs::read(entry.operation_dir.join("entry-attempt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(attempt["state"], "uncertain");
    assert!(entry.operation_dir.join("entry-result.json").is_dir());
    assert!(matches!(
        fixture.enter(&host),
        Err(EntryError::BeforeCommit(_))
    ));
    assert_eq!(host.calls.get(), 1);
    assert_eq!(host.join_drops.get(), 0);
    drop(entry); // Inert observation only; no production retirement is implied.
    assert_eq!(host.join_drops.get(), 1);
}

#[test]
fn unsafe_operations_root_refuses_before_commit() {
    let fixture = Fixture::new();
    std::fs::set_permissions(
        &fixture.operations,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let host = InertHost::default();
    assert!(matches!(
        fixture.enter(&host),
        Err(EntryError::BeforeCommit(_))
    ));
    assert_eq!(host.calls.get(), 0);
    assert_eq!(fixture.history(), AttemptHistory::Absent);
}
