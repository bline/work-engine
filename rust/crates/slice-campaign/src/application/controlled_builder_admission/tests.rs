use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
use std::sync::mpsc;

use serde_json::{Value, json};

use super::*;
use crate::contract::{Consequence, Snapshot};
use crate::recovery::Effect;
use crate::store::controlled_builder_admission::{LOSE_WRITE_ACKNOWLEDGMENT, take_binding_checks};
use crate::test_support::setup;

const NOW: i64 = 1_800_000_000_000;
const EXPIRES: i64 = NOW + 60_000;

thread_local! {
    static CLOCK: RefCell<Option<Arc<AtomicI64>>> = const { RefCell::new(None) };
    static LOSE_COMMIT_ACKNOWLEDGMENT: Cell<bool> = const { Cell::new(false) };
    static BEFORE_OWNER_GATE: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

/// The owner clock on this thread; another thread may move it.
pub(super) fn fixture_now() -> Option<i64> {
    CLOCK.with_borrow(|clock| clock.as_ref().map(|now| now.load(SeqCst)))
}

pub(super) fn lose_commit_acknowledgment() -> bool {
    LOSE_COMMIT_ACKNOWLEDGMENT.get()
}

/// Runs on the committing thread after its pre-gate checks, before the gate.
pub(super) fn before_owner_gate() {
    if let Some(hook) = BEFORE_OWNER_GATE.take() {
        hook();
    }
}

fn install_clock(clock: Arc<AtomicI64>) {
    CLOCK.set(Some(clock));
}

/// A controlled pre-build root at `Implementing`, its live admission owner and
/// one owner approval.
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    prebuild: Vec<u8>,
    prebuild_sha256: String,
    expected: CampaignRef,
    approval: Value,
    owner: Option<Campaign>,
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
            "expiresAtUnixMs": EXPIRES,
        });
        install_clock(Arc::new(AtomicI64::new(NOW)));
        let owner = open_owner(Some(&prebuild_sha256), &prebuild).unwrap();
        Self {
            _temp: temp,
            root,
            prebuild,
            prebuild_sha256,
            expected,
            approval,
            owner: Some(owner),
        }
    }

    fn live(&self) -> &Campaign {
        self.owner.as_ref().unwrap()
    }

    /// Close this owner and start a new one: the only route that rehydrates.
    fn restart(&mut self) {
        self.owner = None;
        self.owner = Some(open_owner(Some(&self.prebuild_sha256), &self.prebuild).unwrap());
    }

    fn approval_numbered(&self, id: &str) -> Value {
        let mut approval = self.approval.clone();
        approval["approvalId"] = json!(id);
        approval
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

    fn commit_at(
        &self,
        approval: &Value,
        expected: &CampaignRef,
    ) -> std::result::Result<CommittedBuilderAttempt, AdmissionError> {
        self.with_approval(approval, |pins| self.live().fixture_commit(pins, expected))
    }

    fn commit(&self) -> std::result::Result<CommittedBuilderAttempt, AdmissionError> {
        self.commit_at(&self.approval, &self.expected)
    }

    fn revoke(&self) -> AttemptHistory {
        self.with(|pins| self.live().fixture_revoke(pins)).unwrap()
    }

    fn reconcile(&self) -> AttemptHistory {
        self.with(|pins| self.live().fixture_reconcile(pins))
            .unwrap()
    }

    /// Change the Campaign head through the owner's only write funnel.
    fn change_head(&self, operation_id: &str, phase: &str) -> (CampaignRef, Effect<Snapshot>) {
        let mut owner = self.live().owner().unwrap();
        let mut state = owner.store.read(&self.expected.identity).unwrap().unwrap();
        let prior = state.revision.clone();
        state.phase = phase.into();
        state.latest_consequence = Some(Consequence {
            owner: "slice-supervisor".into(),
            reference: format!("fixture head change {operation_id}"),
            sha256: raw_sha256(operation_id.as_bytes()),
        });
        state.revision = crate::store::state_revision(&state).unwrap();
        let next = CampaignRef {
            root_id: self.expected.root_id.clone(),
            identity: self.expected.identity.clone(),
            revision: state.revision.clone(),
        };
        let digest = raw_sha256(format!("request {operation_id}").as_bytes());
        let effect = owner.put(
            state,
            Some(prior),
            operation_id,
            "advance",
            digest,
            false,
            None,
        );
        (next, effect)
    }

    /// Run an admission attempt that must be refused from the live owner's
    /// view alone: no store operation is entered and the database, WAL, SHM,
    /// writer lock and marker keep their exact bytes and metadata.
    fn untouched(
        &self,
        attempt: impl FnOnce() -> std::result::Result<CommittedBuilderAttempt, AdmissionError>,
    ) -> String {
        let before = physical(&self.root);
        take_binding_checks();
        let result = attempt();
        let entries = take_binding_checks();
        let error = refusal(result);
        assert_eq!(entries, 0, "refusal entered the store: {error}");
        assert_eq!(
            physical(&self.root),
            before,
            "refusal touched storage: {error}"
        );
        error
    }
}

type FileState = (u64, u64, i64, i64, i64, i64, String);

/// Every file of the Campaign root while the live owner holds it: size,
/// inode, modification and change times, and content digest. The live owner
/// keeps the WAL, SHM and writer lock present, so all are covered.
fn physical(root: &Path) -> BTreeMap<String, FileState> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        out.insert(
            path.file_name().unwrap().to_string_lossy().into_owned(),
            (
                meta.len(),
                meta.ino(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
                raw_sha256(&std::fs::read(&path).unwrap()),
            ),
        );
    }
    for name in [
        "slice-campaign.sqlite",
        "slice-campaign.sqlite-wal",
        "slice-campaign.sqlite-shm",
        ".writer.lock",
        ".campaign-controlled-prebuild-v4",
    ] {
        assert!(out.contains_key(name), "live owner lacks {name}");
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
fn protected_current_selection_reads_no_store_on_default_off_veto_expiry_or_revocation() {
    let mut fixture = Fixture::new();
    drop(fixture.owner.take());
    let open = |approval: Option<&[u8]>| {
        open_selected_owner(&fixture.prebuild_sha256, &fixture.prebuild, approval).unwrap()
    };
    let (disabled, control) = open(None);
    let err = fixture.untouched(|| {
        disabled.commit_controlled_builder(&fixture.expected, |_| {
            panic!("default-off must not consult Host")
        })
    });
    assert!(err.contains("not configured"), "{err}");
    drop((disabled, control));

    let bytes = serde_json::to_vec(&fixture.approval).unwrap();
    let (active, control) = open(Some(&bytes));
    let err = fixture.untouched(|| {
        active.commit_controlled_builder(&fixture.expected, |key| {
            assert_eq!(key.approval_sha256, raw_sha256(&bytes));
            assert_eq!(key.server_job_sha256, raw_sha256(b"server job"));
            assert_eq!(
                key.host_selection_sha256,
                raw_sha256(b"typed host selection")
            );
            Err(CampaignError::Conflict("Host selection veto".into()))
        })
    });
    assert!(err.contains("Host selection veto"), "{err}");

    let clock = Arc::new(AtomicI64::new(NOW));
    install_clock(Arc::clone(&clock));
    let err = fixture.untouched(|| {
        active.commit_controlled_builder(&fixture.expected, |_| {
            clock.store(EXPIRES, SeqCst);
            Ok(())
        })
    });
    assert!(err.contains("expired"), "{err}");

    clock.store(NOW, SeqCst);
    assert_eq!(control.revoke_current().unwrap(), AttemptHistory::Revoked);
    let err = fixture.untouched(|| {
        active.commit_controlled_builder(&fixture.expected, |_| {
            panic!("revocation must be decided before Host preflight")
        })
    });
    assert!(err.contains("revoked"), "{err}");
}

#[test]
fn deterministic_refusals_touch_no_storage() {
    let fixture = Fixture::new();
    let owner = fixture.live();
    let unconfigured = OwnerPins {
        prebuild_selected_sha256: Some(&fixture.prebuild_sha256),
        prebuild_document: &fixture.prebuild,
        approval_selected_sha256: None,
        approval_document: b"not json",
    };
    let error = fixture.untouched(|| owner.fixture_commit(unconfigured, &fixture.expected));
    assert!(error.contains("not configured"), "{error}");

    let bytes = serde_json::to_vec(&fixture.approval).unwrap();
    let changed_approval = OwnerPins {
        prebuild_selected_sha256: Some(&fixture.prebuild_sha256),
        prebuild_document: &fixture.prebuild,
        approval_selected_sha256: Some(&raw_sha256(b"another approval")),
        approval_document: &bytes,
    };
    let error = fixture.untouched(|| owner.fixture_commit(changed_approval, &fixture.expected));
    assert!(
        error.contains("differs from the current owner approval"),
        "{error}"
    );

    let changed_selection = raw_sha256(b"another pre-build selection");
    let error = fixture.untouched(|| {
        fixture.with(|pins| {
            let pins = OwnerPins {
                prebuild_selected_sha256: Some(&changed_selection),
                ..pins
            };
            owner.fixture_commit(pins, &fixture.expected)
        })
    });
    assert!(error.contains("differs from the live owner"), "{error}");

    let mut crossed = fixture.approval.clone();
    crossed["objectiveSha256"] = json!(raw_sha256(b"another objective"));
    let error = fixture.untouched(|| fixture.commit_at(&crossed, &fixture.expected));
    assert!(
        error.contains("differs from the pre-build selection"),
        "{error}"
    );

    let mut stale = fixture.expected.clone();
    stale.revision = CampaignRevision::new(raw_sha256(b"stale head")).unwrap();
    let error = fixture.untouched(|| fixture.commit_at(&fixture.approval, &stale));
    assert!(error.contains("current implementing revision"), "{error}");

    let mut other_run = fixture.expected.clone();
    other_run.identity.run_id = "other-run".into();
    let error = fixture.untouched(|| fixture.commit_at(&fixture.approval, &other_run));
    assert!(error.contains("outside the owner approval"), "{error}");

    CLOCK.with_borrow(|clock| clock.as_ref().unwrap().store(EXPIRES, SeqCst));
    let error = fixture.untouched(|| fixture.commit());
    assert!(error.contains("approval expired"), "{error}");

    CLOCK.with_borrow(|clock| clock.as_ref().unwrap().store(NOW, SeqCst));
    assert_eq!(fixture.reconcile(), AttemptHistory::Absent);
    fixture.commit().unwrap();
}

#[test]
fn a_public_opening_without_admission_startup_grants_nothing() {
    let mut fixture = Fixture::new();
    fixture.owner = None;
    let plain = Campaign::open(
        prebuild::config(Some(&fixture.prebuild_sha256), &fixture.prebuild).unwrap(),
    )
    .unwrap();
    fixture.owner = Some(plain);
    let error = fixture.untouched(|| fixture.commit());
    assert!(error.contains("was not started"), "{error}");
}

#[test]
fn the_live_owner_holds_the_exclusive_writer() {
    let fixture = Fixture::new();
    let second = open_owner(Some(&fixture.prebuild_sha256), &fixture.prebuild);
    assert!(
        second
            .err()
            .is_some_and(|error| error.to_string().contains("another campaign writer"))
    );
}

#[test]
fn expiry_while_waiting_for_the_owner_gate_is_decided_after_the_wait() {
    // If the clock were read before the gate, both runs would see NOW.
    for (released_at, admitted) in [(EXPIRES, false), (EXPIRES - 1, true)] {
        let fixture = Fixture::new();
        let clock = Arc::new(AtomicI64::new(NOW));
        let before = physical(&fixture.root);
        let (reached, at_gate) = mpsc::channel();
        let gate = fixture.live().owner().unwrap();
        let (fixture_ref, clock_ref) = (&fixture, &clock);
        let (result, entries) = std::thread::scope(|scope| {
            let waiting = scope.spawn(move || {
                install_clock(Arc::clone(clock_ref));
                BEFORE_OWNER_GATE.set(Some(Box::new(move || reached.send(()).unwrap())));
                take_binding_checks();
                let result = fixture_ref.commit();
                (result, take_binding_checks())
            });
            at_gate.recv().unwrap();
            clock.store(released_at, SeqCst);
            drop(gate);
            waiting.join().unwrap()
        });
        if admitted {
            assert_eq!(result.unwrap().key().revision, fixture.expected.revision);
            continue;
        }
        let error = refusal(result);
        assert!(error.contains("approval expired"), "{error}");
        assert_eq!(entries, 0);
        assert_eq!(physical(&fixture.root), before);
        assert_eq!(fixture.reconcile(), AttemptHistory::Absent);
    }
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
        key.operation_id,
        attempt_ids(&key.root_id, &key.approval_id).unwrap().1
    );
    assert_eq!(key.task_byte_bound, 4096);
    let serialized = serde_json::to_string(&key).unwrap();
    assert!(!serialized.contains("opaque task") && !serialized.contains("locator"));
    assert_eq!(fixture.reconcile(), AttemptHistory::Committed(key));
    let duplicate = fixture.untouched(|| fixture.commit());
    assert!(duplicate.contains("already committed"), "{duplicate}");
}

#[test]
fn campaign_advancement_moves_the_live_head_through_the_write_funnel() {
    let fixture = Fixture::new();
    let (next, effect) = fixture.change_head("head-change-1", "implementing");
    assert!(matches!(effect, Effect::Applied { .. }));
    let error = fixture.untouched(|| fixture.commit());
    assert!(error.contains("current implementing revision"), "{error}");
    let committed = fixture.commit_at(&fixture.approval, &next).unwrap();
    assert_eq!(committed.key().revision, next.revision);

    let fixture = Fixture::new();
    let (next, effect) = fixture.change_head("head-change-1", "gate_ready");
    assert!(matches!(effect, Effect::Applied { .. }));
    let error = fixture.untouched(|| fixture.commit_at(&fixture.approval, &next));
    assert!(error.contains("current implementing revision"), "{error}");
}

#[test]
fn a_committed_attempt_excludes_new_approvals_across_head_changes_and_owners() {
    let mut fixture = Fixture::new();
    fixture.commit().unwrap();
    let (next, effect) = fixture.change_head("head-change-1", "implementing");
    assert!(matches!(effect, Effect::Applied { .. }));
    let second = fixture.approval_numbered("owner-approval-2");
    let error = fixture.untouched(|| fixture.commit_at(&second, &next));
    assert!(
        error.contains("unretired controlled Builder attempt"),
        "{error}"
    );
    fixture.restart();
    let error = fixture.untouched(|| fixture.commit_at(&second, &next));
    assert!(
        error.contains("unretired controlled Builder attempt"),
        "{error}"
    );
}

#[test]
fn revocation_before_commit_refuses_and_after_commit_keeps_attempt_and_exclusion() {
    let fixture = Fixture::new();
    assert_eq!(fixture.revoke(), AttemptHistory::Revoked);
    let error = fixture.untouched(|| fixture.commit());
    assert!(error.contains("revoked"), "{error}");
    assert_eq!(fixture.reconcile(), AttemptHistory::Revoked);

    let mut later = Fixture::new();
    let key = later.commit().unwrap().key().clone();
    assert_eq!(
        later.revoke(),
        AttemptHistory::CommittedThenRevoked(key.clone())
    );
    let error = later.untouched(|| later.commit());
    assert!(error.contains("revoked"), "{error}");
    let second = later.approval_numbered("owner-approval-2");
    let error = later.untouched(|| later.commit_at(&second, &later.expected));
    assert!(
        error.contains("unretired controlled Builder attempt"),
        "{error}"
    );
    later.restart();
    assert_eq!(later.reconcile(), AttemptHistory::CommittedThenRevoked(key));
    let error = later.untouched(|| later.commit());
    assert!(error.contains("revoked"), "{error}");
}

#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub(super) fn direct_runc_fixture_key() -> ControlledAttemptKey {
    let (fixture, _) = selected_fixture();
    fixture
        .live()
        .commit_controlled_builder(&fixture.expected, |_| Ok(()))
        .unwrap()
        .key()
        .clone()
}

#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub(super) fn with_direct_runc_retirement_fixture(
    select: impl FnOnce(&str) -> Value,
    run: impl FnOnce(&mut ScopedExecution, &Value, &[u8]),
) {
    let fixture = Fixture::new();
    let mut approval = fixture.approval.clone();
    let (id, _) = attempt_ids(&fixture.expected.root_id, approval["approvalId"].as_str().unwrap()).unwrap();
    let selected = select(&id);
    let raw = serde_json::to_vec(&selected).unwrap();
    approval["hostSelectionSha256"] = json!(raw_sha256(&raw));
    approval["taskSha256"] = json!(raw_sha256(b"fixed test task"));
    fixture
        .commit_at(&approval, &fixture.expected)
        .unwrap()
        .with_execution(|execution| run(execution, &selected, &raw));
}

fn selected_fixture() -> (Fixture, ControlledSelectionOwner) {
    let mut fixture = Fixture::new();
    fixture.owner = None;
    let bytes = serde_json::to_vec(&fixture.approval).unwrap();
    let (owner, admin) =
        open_selected_owner(&fixture.prebuild_sha256, &fixture.prebuild, Some(&bytes)).unwrap();
    fixture.owner = Some(owner);
    (fixture, admin)
}

#[test]
fn scope_confirms_only_ordered_steps_for_original_committed_attempt() {
    let (fixture, admin) = selected_fixture();
    let attempt = fixture
        .live()
        .commit_controlled_builder(&fixture.expected, |_| Ok(()))
        .unwrap();
    assert!(!attempt.has_protected_selection());
    let key = attempt.key().clone();
    let (_, changed) = fixture.change_head("unrelated-head-advance", "implementing");
    assert!(matches!(changed, Effect::Applied { .. }));
    assert_eq!(
        admin.revoke_current().unwrap(),
        AttemptHistory::CommittedThenRevoked(key.clone())
    );

    attempt.with_execution(|scope| {
        let _ = take_binding_checks();
        assert!(matches!(
            scope.mark_create(&raw_sha256(b"create")),
            Err(ExecutionError::Order)
        ));
        assert_eq!(take_binding_checks(), 0);
        assert_eq!(scope.key(), &key);
        scope.spend().unwrap();
        assert!(matches!(scope.spend(), Err(ExecutionError::Order)));
        scope.mark_create(&raw_sha256(b"create")).unwrap();
        scope
            .confirm_created(&raw_sha256(b"created inspect"))
            .unwrap();
        scope.mark_start(&raw_sha256(b"start")).unwrap();
        scope
            .confirm_running(&raw_sha256(b"original running"))
            .unwrap();
        scope.confirm_held(&raw_sha256(b"checked held")).unwrap();
    });

    let observed = admin.reconcile_current_execution().unwrap().unwrap();
    assert_eq!(observed.key, key);
    assert_eq!(
        observed.stages.iter().map(|s| s.stage).collect::<Vec<_>>(),
        [
            Stage::Spent,
            Stage::CreateMarked,
            Stage::Created,
            Stage::StartMarked,
            Stage::Running,
            Stage::Held
        ]
    );
    assert_eq!(observed.stages[0].witness_sha256, key.host_selection_sha256);
    for pair in observed.stages.windows(2) {
        assert_eq!(pair[0].sha256, pair[1].previous_sha256);
    }
}

#[test]
fn lost_phase_acknowledgment_fences_scope_even_when_durable_readback_later_agrees() {
    let (fixture, admin) = selected_fixture();
    let attempt = fixture
        .live()
        .commit_controlled_builder(&fixture.expected, |_| Ok(()))
        .unwrap();
    let key = attempt.key().clone();
    attempt.with_execution(|scope| {
        scope.spend().unwrap();
        LOSE_COMMIT_ACKNOWLEDGMENT.set(true);
        let create = raw_sha256(b"create intent");
        let outcome = scope.mark_create(&create);
        LOSE_COMMIT_ACKNOWLEDGMENT.set(false);
        assert!(matches!(outcome, Err(ExecutionError::Unconfirmed { ref attempt_id, stage: "create_marked", .. })
            if attempt_id == &key.attempt_id));
        let actual = admin.reconcile_current_execution().unwrap().unwrap();
        assert_eq!(actual.key, key);
        assert_eq!(actual.stages.len(), 2);
        assert_eq!(actual.stages[1].witness_sha256, create);
        let _ = take_binding_checks();
        assert!(matches!(scope.mark_create(&create), Err(ExecutionError::Order)));
        assert!(matches!(scope.confirm_created(&raw_sha256(b"no readback")), Err(ExecutionError::Order)));
        assert_eq!(take_binding_checks(), 0);
    });
    let refusal = fixture.untouched(|| {
        fixture
            .live()
            .commit_controlled_builder(&fixture.expected, |_| Ok(()))
    });
    assert!(refusal.contains("uncertain"), "{refusal}");
}

#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
#[test]
fn direct_runc_dispatch_runs_only_inside_current_acknowledged_effect_cuts() {
    for case in [
        "confirmed",
        "expired",
        "revoked",
        "new-head",
        "lost-ack",
        "crossed-before-prepare",
        "prepare-error",
        "expired-during-prepare",
        "crossed-before-write",
        "dispatch-error",
    ] {
        let (fixture, admin) = selected_fixture();
        let attempt = fixture
            .live()
            .commit_controlled_builder(&fixture.expected, |_| Ok(()))
            .unwrap();
        let mut calls = vec![];
        let readback = raw_sha256(b"applied observer fixture");
        let intent = raw_sha256(b"fixed effect fixture");
        attempt.with_execution(|scope| {
            let mut direct = direct_runc::fixture(scope);
            assert!(matches!(
                direct.start(&intent, |_| -> std::io::Result<()> {
                    panic!("skipped Start")
                }),
                Err(ExecutionError::Order)
            ));
            direct.spend().unwrap();
            let (create_mark, ok) = direct
                .create(&intent, |mark| {
                    calls.push(mark.to_owned());
                    Ok(())
                })
                .unwrap();
            assert!(ok.is_ok());
            assert_eq!(&calls[0], &create_mark);
            direct.created(&readback).unwrap();
            direct
                .start(&intent, |mark| {
                    calls.push(mark.to_owned());
                    Ok(())
                })
                .unwrap()
                .1
                .unwrap();
            direct.running(&readback).unwrap();
            match case {
                "expired" => CLOCK.with_borrow(|c| c.as_ref().unwrap().store(EXPIRES, SeqCst)),
                "revoked" => {
                    admin.revoke_current().unwrap();
                }
                "new-head" => {
                    assert!(matches!(
                        fixture.change_head("other-head", "implementing").1,
                        Effect::Applied { .. }
                    ));
                }
                "lost-ack" => LOSE_COMMIT_ACKNOWLEDGMENT.set(true),
                _ => (),
            }
            let receiver_checks = std::cell::Cell::new(0);
            let release_calls = std::cell::RefCell::new(Vec::new());
            let release = direct.first_frame(
                &intent,
                || {
                    let n = receiver_checks.get() + 1;
                    receiver_checks.set(n);
                    if (n == 1 && case == "crossed-before-prepare")
                        || (n == 2 && case == "crossed-before-write")
                    {
                        return Err(std::io::Error::other("receiver binding changed"));
                    }
                    Ok(())
                },
                |mark| {
                    release_calls.borrow_mut().push(format!("prepare:{mark}"));
                    if case == "prepare-error" {
                        return Err(std::io::Error::other("source unavailable"));
                    }
                    if case == "expired-during-prepare" {
                        CLOCK.with_borrow(|c| c.as_ref().unwrap().store(EXPIRES, SeqCst));
                    }
                    Ok(mark.to_owned())
                },
                |mark| {
                    release_calls.borrow_mut().push(format!("send:{mark}"));
                    if case == "dispatch-error" {
                        Err(std::io::Error::other("ambiguous write"))
                    } else {
                        Ok(())
                    }
                },
            );
            LOSE_COMMIT_ACKNOWLEDGMENT.set(false);
            calls.extend(release_calls.into_inner());
            assert_eq!(
                receiver_checks.get(),
                match case {
                    "confirmed" | "crossed-before-write" | "dispatch-error" | "expired-during-prepare" => 2,
                    "crossed-before-prepare" | "prepare-error" => 1,
                    _ => 0,
                },
                "{case}"
            );
            match case {
                "confirmed" => {
                    let (sha, result) = release.unwrap();
                    assert!(result.is_ok());
                    assert_eq!(calls[2], format!("prepare:{sha}"));
                    assert_eq!(calls[3], format!("send:{sha}"));
                }
                "crossed-before-prepare"
                | "prepare-error"
                | "expired-during-prepare"
                | "crossed-before-write"
                | "dispatch-error" => {
                    assert!(release.unwrap().1.is_err());
                }
                "lost-ack" => assert!(matches!(release, Err(ExecutionError::Unconfirmed { .. }))),
                _ => assert!(
                    matches!(release, Err(ExecutionError::Invalid(_))),
                    "{case}: {release:?}"
                ),
            }
            assert!(matches!(
                direct.first_frame(
                    &intent,
                    || panic!("replayed receiver check"),
                    |_| -> std::io::Result<()> { panic!("replay") },
                    |_| -> std::io::Result<()> { panic!("replayed write") }
                ),
                Err(ExecutionError::Order)
            ));
        });
        assert_eq!(
            calls.len(),
            match case {
                "confirmed" | "dispatch-error" => 4,
                "prepare-error" | "expired-during-prepare" | "crossed-before-write" => 3,
                _ => 2,
            },
            "{case}"
        );
        let final_stage = admin
            .reconcile_current_execution()
            .unwrap()
            .unwrap()
            .stages
            .pop()
            .unwrap();
        assert_eq!(
            final_stage.stage,
            if [
                "confirmed",
                "crossed-before-prepare",
                "dispatch-error",
                "lost-ack",
                "prepare-error",
                "expired-during-prepare",
                "crossed-before-write"
            ]
            .contains(&case)
            {
                Stage::Held
            } else {
                Stage::Running
            },
            "{case}"
        );
    }
}

#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
#[test]
fn direct_runc_retained_successor_refuses_partial_or_consumed_campaign_history() {
    for case in ["orphan", "revocation", "commit"] {
        let (fixture, admin) = selected_fixture();
        fixture
            .live()
            .owner()
            .unwrap()
            .store
            .require_empty_controlled_builder_history()
            .unwrap();
        match case {
            "orphan" => {
                // Simulate forensic corruption outside the writer protocol in a
                // disposable store: progress that approval history can't see.
                let owner = fixture.live().owner().unwrap();
                owner
                    .store
                    .conn
                    .execute_batch(
                        "CREATE TABLE IF NOT EXISTS controlled_builder_execution_v1 (
                        attempt_id TEXT, stage INTEGER, previous_sha256 TEXT,
                        witness_sha256 TEXT, sha256 TEXT);
                     PRAGMA foreign_keys=OFF;
                     INSERT INTO controlled_builder_execution_v1 VALUES ('orphan',1,'p','w','s');",
                    )
                    .unwrap();
            }
            "revocation" => {
                admin.revoke_current().unwrap();
            }
            "commit" => {
                let _ = fixture
                    .live()
                    .commit_controlled_builder(&fixture.expected, |_| Ok(()))
                    .unwrap();
            }
            _ => unreachable!(),
        }
        if case == "orphan" {
            assert_eq!(admin.reconcile_current().unwrap(), AttemptHistory::Absent);
        }
        assert!(
            fixture
                .live()
                .owner()
                .unwrap()
                .store
                .require_empty_controlled_builder_history()
                .is_err(),
            "{case}"
        );
    }
}

#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
#[test]
fn direct_runc_disposable_store_commit_and_reconciliation_timing() {
    use std::time::Instant;
    for i in 0..7 {
        let mut f = Fixture::new();
        f.owner = None;
        let selected = serde_json::to_vec(&f.approval).unwrap();
        let opening = Instant::now();
        let (campaign, admin) =
            open_selected_owner(&f.prebuild_sha256, &f.prebuild, Some(&selected)).unwrap();
        let open_us = opening.elapsed().as_micros();
        let beginning = Instant::now();
        assert!(matches!(
            admin.reconcile_current().unwrap(),
            AttemptHistory::Absent
        ));
        assert!(admin.reconcile_current_execution().unwrap().is_none());
        let absent_us = beginning.elapsed().as_micros();
        let admission = Instant::now();
        let committed = campaign
            .commit_controlled_builder(&f.expected, |_| Ok(()))
            .unwrap();
        let commit_us = admission.elapsed().as_micros();
        let intent = raw_sha256(b"timing fixture excludes runtime");
        let started = Instant::now();
        committed.with_execution(|scope| {
            let mut direct = direct_runc::fixture(scope);
            direct.spend().unwrap();
            direct.create(&intent, |_| Ok(())).unwrap().1.unwrap();
            direct.created(&intent).unwrap();
            direct.start(&intent, |_| Ok(())).unwrap().1.unwrap();
            direct.running(&intent).unwrap();
            direct
                .first_frame(&intent, || Ok(()), |_| Ok(()), |()| Ok(()))
                .unwrap()
                .1
                .unwrap();
        });
        let ledger_us = started.elapsed().as_micros();
        drop(admin);
        drop(campaign);

        let opening = Instant::now();
        let (_owner, admin) =
            open_selected_owner(&f.prebuild_sha256, &f.prebuild, Some(&selected)).unwrap();
        assert!(matches!(
            admin.reconcile_current().unwrap(),
            AttemptHistory::Committed(_)
        ));
        let progress = admin.reconcile_current_execution().unwrap().unwrap();
        assert_eq!(progress.stages.last().unwrap().stage, Stage::Held);
        let readback_us = opening.elapsed().as_micros();
        println!(
            "timing fixture={i} open_us={open_us} absent_us={absent_us} commit_us={commit_us} ledger_us={ledger_us} readback_us={readback_us}"
        );
    }
}

/// Test-only protected-observer stand-in; use the real ordered Campaign
/// writer and real descriptor-relative reader. No runtime/qualification.
fn terminal_archive(
    scope: &mut ScopedExecution,
    archive: &Path,
    serving: &Value,
    commissioning: &str,
    fault: &str,
) -> String {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let key = scope.key().clone();
    let digest = scope.key_sha256().to_owned();
    let path = archive.join(&key.attempt_id);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .unwrap();
    let mut last: Option<String> = None;
    let mut index = 0;
    let mut emit = |kind: Value, data: Value| {
        index += 1;
        let raw =
            serde_json::to_vec(&json!({"position":index,"previous":last,"kind":kind,"data":data}))
                .unwrap();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path.join(format!("{index:03}.json")))
            .unwrap();
        std::io::Write::write_all(&mut file, &raw).unwrap();
        let next = raw_sha256(&raw);
        last = Some(next.clone());
        next
    };
    let create_request = raw_sha256(b"inert exact Create wire");
    let start_wire = b"inert exact Start wire";
    let start_request = raw_sha256(start_wire);
    let find = |bytes: &[u8]| raw_sha256(bytes);
    let spend = scope.spend().unwrap();
    let create = scope.mark_create(&create_request).unwrap();
    scope.confirm_created(&find(b"checked Create")).unwrap();
    let start = scope.mark_start(&start_request).unwrap();
    scope
        .confirm_running(&find(b"checked running original"))
        .unwrap();
    let links = json!({"selection":digest,"create_request":create_request,"create_mark":create,
                       "start_request":start_request,"start_mark":start});
    let mut claimed_key = key.clone();
    if fault == "crossed_key" {
        claimed_key.task_byte_bound += 1;
    }
    let id = find(b"original runtime object");
    let rpc = json!({"serving":serving,"full_id":id,"links":links});
    let task = json!({"serving":serving,"container":id,"task_id":id,"exec_generation":find(b"exec generation"),
        "subtree_capture":find(b"subtree capture"),"subtree_mount_id":337,"subtree_inode":9_007_199_254_740_993u64});
    let scope_sha = find(commissioning.as_bytes());
    emit(
        json!("Selection"),
        json!({"schema":"work-engine.a11.controlled-builder-capture.v1",
        "key":claimed_key,"key_sha256":digest,"serving":serving}),
    );
    emit(
        json!("NaturalAuthority"),
        json!({"selection":digest,"sha256":scope_sha,"raw_operator_readout":commissioning}),
    );
    emit(json!("Spent"), json!({"campaign_step":spend}));
    emit(json!({"Armed":"Create"}), json!({"mark":create}));
    emit(
        json!("CreateChecked"),
        json!({"campaign_request":create_request}),
    );
    emit(
        json!({"Intended":"Start"}),
        json!({"request":start_wire.to_vec()}),
    );
    emit(json!("NaturalStartRoute"), json!({"start":rpc}));
    emit(json!("SubtreeRetirementArm"), json!({"source":"inert"}));
    emit(json!({"Armed":"Start"}), json!({"rpc":rpc}));
    emit(json!({"Written":"Start"}), Value::Null);
    emit(
        json!({"Reply":"Start"}),
        json!({"response":{"status":204,"body":[]}}),
    );
    emit(json!("Running"), json!({"start":rpc,"task":task}));
    let cgroup = json!({"capture":task["subtree_capture"],"mount_id":task["subtree_mount_id"],"inode":task["subtree_inode"]});
    let lifetime = find(b"original lifetime");
    let live = json!({"running":{"task_id":id,"start_request_digest":start_request,"lifetime":lifetime,
                       "exec_generation":task["exec_generation"]},"capture_position":13,"runtime_namespace":"moby","cgroup":cgroup});
    emit(json!("LiveSubtree"), live.clone());
    let execution = json!({"selection":digest,"create_request":create_request,"create_mark":create,"start_mark":start,"live":live});
    emit(json!("NaturalWaitArm"), execution.clone());
    let prefix = emit(json!("HeldCapture"), json!({"at_ns":17}));
    let held_digest =
        campaign_digest(&json!(["b-init-only-held-capture-v1", links, task, 17])).unwrap();
    let held = find(
        &serde_json::to_vec(&(
            "work-engine.a11.checked-held.v1",
            &digest,
            &held_digest,
            &prefix,
        ))
        .unwrap(),
    );
    scope
        .confirm_held(if fault == "wrong_held" {
            &create_request
        } else {
            &held
        })
        .unwrap();
    emit(json!("Verdict"), json!({"held":"checked"}));
    let wait_wire = b"inert original shim reply";
    let wire_sha = find(wait_wire);
    emit(
        json!("NaturalWaitReply"),
        json!({"execution":execution,"exit":{"status":0,"wire":wait_wire.to_vec()}}),
    );
    let retired = emit(
        json!("SubtreeRetirementCapture"),
        json!({"arm":8,"task":task,
        "original_exited": fault != "not_exited", "sample":{"trace":"inert original rmdir","stats":[[0,"inert"]]}}),
    );
    emit(json!("Serving"), serving.clone());
    let cut = json!({"start":{"checked_create":5,"registration":7,"arm":9,"written":10,"accepted":11},
        "scope":2,"retirement_arm":8,"live":13,"wait_arm":14,"held":16,
        "wait_reply":if fault == "early_wait" { 14 } else { 17 },"retirement_read":18,"final_position":20});
    let closure = json!({"cut":cut,"start":rpc,"task":task,"execution":execution,"scope_sha256":scope_sha,
        "final_docker":{},"final_containerd":{},"original_pidfd_exited":true,
        "retirement_archive_sha256":retired,"original_wait_wire_sha256":wire_sha});
    let closure_sha = find(&serde_json::to_vec(&closure).unwrap());
    emit(json!("NaturalClosure"), closure);
    let end = emit(
        json!("Settlement"),
        json!({"execution":execution,"retirement_arm":8,"start_arm":9,
        "wait_arm":14,"held_position":16,"wait_reply":17,"retirement_read":18,"closure_read":20,
        "exit":{"lifetime":lifetime,"status":0,"runtime_wire_sha256":wire_sha},
        "retirement":{"cgroup":cgroup,"original_pidfd_exited":true,"retirement_archive_sha256":retired},
        "closure":{"no_intervention":fault != "intervention","evidence_sha256":closure_sha}}),
    );
    match fault {
        "missing" => std::fs::remove_file(path.join("021.json")).unwrap(),
        "broken_chain" => std::fs::write(path.join("017.json"), b"{}").unwrap(),
        "link" => {
            let from = path.join("018.json");
            let to = archive.join("elsewhere");
            std::fs::rename(&from, &to).unwrap();
            std::os::unix::fs::symlink(to, from).unwrap();
        }
        "later_disposition" => {
            emit(json!("Verdict"), json!({"natural_exit":"unresolved"}));
        }
        _ => {}
    }
    end
}

#[test]
fn original_natural_end_does_not_retire_an_armed_successor() {
    for lost_ack in [false, true] {
        let (fixture, admin) = selected_fixture();
        let attempt = fixture
            .live()
            .commit_controlled_builder(&fixture.expected, |_| Ok(()))
            .unwrap();
        let archive = fixture._temp.path().join("terminal-archive");
        std::fs::create_dir(&archive).unwrap();
        let serving = json!({"fixture":"original serving generation"});
        let commissioning = "test-only protected optical readout";
        fixture.live().owner().unwrap().controlled_terminal = Some(TerminalReader::fixture(
            &archive,
            &attempt.key().host_selection_sha256,
            &serving,
            commissioning,
        ));
        attempt.with_execution(|scope| {
            let intent = raw_sha256(b"inert successor effect");
            assert!(matches!(
                scope.arm_successor(&intent),
                Err(ExecutionError::Order)
            ));
            terminal_archive(scope, &archive, &serving, commissioning, "none");
            LOSE_COMMIT_ACKNOWLEDGMENT.set(lost_ack);
            let result = scope.arm_successor(&intent);
            LOSE_COMMIT_ACKNOWLEDGMENT.set(false);
            assert_eq!(result.is_err(), lost_ack);
            if !lost_ack {
                assert!(matches!(
                    scope.reconcile_natural_end(),
                    Err(ExecutionError::Invalid(_))
                ));
            }
            assert!(scope.arm_successor(&intent).is_err());
            assert!(scope.reconcile_natural_end().is_err());
        });
        assert_eq!(
            admin
                .reconcile_current_execution()
                .unwrap()
                .unwrap()
                .stages
                .last()
                .unwrap()
                .stage,
            Stage::Held
        );
    }
}

#[test]
fn campaign_retires_only_exact_natural_end_and_never_reuses_the_approval() {
    let serving = json!({"fixture":"original serving generation"});
    let commissioning = "test-only protected optical readout";
    for fault in [
        "missing",
        "crossed_key",
        "wrong_held",
        "not_exited",
        "early_wait",
        "intervention",
        "broken_chain",
        "link",
        "later_disposition",
        "ack_lost",
        "none",
    ] {
        let (mut fixture, admin) = selected_fixture();
        let attempt = fixture
            .live()
            .commit_controlled_builder(&fixture.expected, |_| Ok(()))
            .unwrap();
        let archive = fixture._temp.path().join("terminal-archive");
        std::fs::create_dir(&archive).unwrap();
        fixture.live().owner().unwrap().controlled_terminal = Some(TerminalReader::fixture(
            &archive,
            &attempt.key().host_selection_sha256,
            &serving,
            commissioning,
        ));
        let should_retire = fault == "none" || fault == "ack_lost";
        attempt.with_execution(|scope| {
            assert!(matches!(
                scope.reconcile_natural_end(),
                Err(ExecutionError::Order)
            ));
            let witness = terminal_archive(scope, &archive, &serving, commissioning, fault);
            LOSE_COMMIT_ACKNOWLEDGMENT.set(fault == "ack_lost");
            let actual = scope.reconcile_natural_end();
            LOSE_COMMIT_ACKNOWLEDGMENT.set(false);
            if fault == "none" {
                assert_eq!(
                    actual.unwrap(),
                    admin.reconcile_current_execution().unwrap().unwrap().stages[6].sha256
                );
            } else if fault == "ack_lost" {
                assert!(matches!(
                    actual,
                    Err(ExecutionError::Unconfirmed {
                        stage: "retired",
                        ..
                    })
                ));
                assert!(matches!(
                    scope.reconcile_natural_end(),
                    Err(ExecutionError::Order)
                ));
            } else {
                assert!(
                    matches!(actual, Err(ExecutionError::Invalid(_))),
                    "{fault}: {actual:?}"
                );
            }
            let observed = admin.reconcile_current_execution().unwrap().unwrap();
            if should_retire {
                let last = observed.stages.last().unwrap();
                assert_eq!(last.stage, Stage::Retired);
                assert_eq!(last.witness_sha256, witness);
            } else {
                assert_eq!(
                    observed.stages.last().unwrap().stage,
                    Stage::Held,
                    "{fault}"
                );
            }
        });
        let second = fixture.approval_numbered("owner-approval-2");
        if fault == "ack_lost" {
            let denied = fixture.untouched(|| fixture.commit_at(&second, &fixture.expected));
            assert!(denied.contains("uncertain"));
        }
        if !should_retire {
            let denied = fixture.untouched(|| fixture.commit_at(&second, &fixture.expected));
            assert!(denied.contains("unretired"));
        }
        drop(admin);
        fixture.restart();
        assert!(
            fixture
                .untouched(|| fixture.commit())
                .contains("already committed")
        );
        if should_retire {
            fixture.commit_at(&second, &fixture.expected).unwrap();
        } else {
            assert!(
                fixture
                    .untouched(|| fixture.commit_at(&second, &fixture.expected))
                    .contains("unretired")
            );
        }
    }
}

#[test]
fn lost_commit_acknowledgment_reconciles_the_same_attempt_and_never_remints() {
    let mut fixture = Fixture::new();
    LOSE_COMMIT_ACKNOWLEDGMENT.set(true);
    let attempt_id = match fixture.commit() {
        Err(AdmissionError::OutcomeUnknown { attempt_id, .. }) => attempt_id,
        other => panic!("expected unknown outcome, got {other:?}"),
    };
    LOSE_COMMIT_ACKNOWLEDGMENT.set(false);
    let error = fixture.untouched(|| fixture.commit());
    assert!(error.contains("uncertain"), "{error}");
    let second = fixture.approval_numbered("owner-approval-2");
    let error = fixture.untouched(|| fixture.commit_at(&second, &fixture.expected));
    assert!(error.contains("uncertain"), "{error}");
    match fixture.reconcile() {
        AttemptHistory::Committed(key) => assert_eq!(key.attempt_id, attempt_id),
        other => panic!("expected the same committed attempt, got {other:?}"),
    }
    fixture.restart();
    let error = fixture.untouched(|| fixture.commit());
    assert!(error.contains("already committed"), "{error}");
    match fixture.reconcile() {
        AttemptHistory::Committed(key) => assert_eq!(key.attempt_id, attempt_id),
        other => panic!("expected the same committed attempt, got {other:?}"),
    }
}

#[test]
fn uncertain_campaign_write_disables_admission_until_a_new_owner_hydrates() {
    let mut fixture = Fixture::new();
    LOSE_WRITE_ACKNOWLEDGMENT.set(true);
    let (next, effect) = fixture.change_head("head-change-1", "implementing");
    LOSE_WRITE_ACKNOWLEDGMENT.set(false);
    assert!(matches!(effect, Effect::OutcomeUnknown(_)));
    for expected in [&fixture.expected, &next] {
        let error = fixture.untouched(|| fixture.commit_at(&fixture.approval, expected));
        assert!(error.contains("uncertain"), "{error}");
    }
    fixture.restart();
    let error = fixture.untouched(|| fixture.commit());
    assert!(error.contains("current implementing revision"), "{error}");
    let committed = fixture.commit_at(&fixture.approval, &next).unwrap();
    assert_eq!(committed.key().revision, next.revision);
}

#[test]
fn canonical_export_selection_is_single_and_reconciles_a_lost_acknowledgment() {
    use crate::subject_binding::inert_gate_a_record;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let (fixture, mut selected) = selected_fixture();
    let attempt = fixture
        .live()
        .commit_controlled_builder(&fixture.expected, |_| Ok(()))
        .unwrap();
    let key = attempt.key().clone();
    // /tmp is commonly writable by unrelated users, so place this fixture
    // under the test runner's private home rather than weakening custody.
    let base = tempfile::tempdir_in(PathBuf::from(std::env::var_os("HOME").unwrap())).unwrap();
    fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let root = base.path().join("controlled-exports");
    let target = root.join(&key.attempt_id);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&target)
        .unwrap();
    let objects = target.join("objects.git");
    fs::DirBuilder::new().mode(0o700).create(&objects).unwrap();
    let git = |args: &[&str], input: Option<&[u8]>| {
        crate::subject_binding::controlled_export_test_git(&objects, args, input)
    };
    git(&["init", "-q", "--bare", "--template="], None);
    let prebuild: Value = serde_json::from_slice(&fixture.prebuild).unwrap();
    git(
        &[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            prebuild["repository"].as_str().unwrap(),
            &key.baseline.accepted_commit,
        ],
        None,
    );
    let lock = git(
        &["hash-object", "-w", "--stdin"],
        Some(b"# locked\nversion = 4\n"),
    );
    let file = git(
        &["hash-object", "-w", "--stdin"],
        Some(b"a private inert fixture\n"),
    );
    let tree = git(
        &["mktree"],
        Some(format!("100644 blob {lock}\tCargo.lock\n100644 blob {file}\tinert.txt\n").as_bytes()),
    );
    let record = inert_gate_a_record(&objects, &tree, &key);
    let pinned = fs::metadata(&root).unwrap();
    selected.export_source = Some(
        export::Source::open(
            serde_json::from_value(json!({
                "root": root, "root_device": pinned.dev(), "root_inode": pinned.ino(),
                "cargo_policy_sha256": record["policy_sha256"],
            }))
            .unwrap(),
        )
        .unwrap(),
    );
    let bytes = serde_json::to_vec(&record).unwrap();
    let write = |name: &str, bytes: &[u8]| {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .mode(0o600)
            .create_new(true)
            .write(true)
            .open(target.join(name))
            .unwrap()
            .write_all(bytes)
            .unwrap();
    };
    write(
        "gate-a-intent.json",
        &serde_json::to_vec(&json!({
            "attempt": key, "tree": tree, "policy_sha256": record["policy_sha256"],
        }))
        .unwrap(),
    );
    write("gate-a-result.json", &bytes);
    write("gate-a-stdout", b"out");
    write("gate-a-stderr", b"");
    write("gate-a-terminal.json", &serde_json::to_vec(&json!({
        "terminal": record["execution"]["terminal"], "checked_gate_a_sha256": raw_sha256(&bytes),
        "stdout_sha256": raw_sha256(b"out"), "stderr_sha256": raw_sha256(b""),
    })).unwrap());
    let consumer = base.path().join("candidate");
    assert!(selected.read_current_export().unwrap().is_none());
    assert!(selected.stage_current_export(&consumer).is_err());
    assert!(!consumer.exists());
    assert!(
        selected
            .select_current_export()
            .unwrap_err()
            .to_string()
            .contains("Held")
    );
    assert_eq!(
        crate::subject_binding::read_export_ref(&objects).unwrap(),
        None
    );
    attempt.with_execution(|scope| {
        scope.spend().unwrap();
        scope.mark_create(&raw_sha256(b"create")).unwrap();
        scope.confirm_created(&raw_sha256(b"created")).unwrap();
        scope.mark_start(&raw_sha256(b"start")).unwrap();
        scope
            .confirm_running(&raw_sha256(b"original running"))
            .unwrap();
        scope.confirm_held(&raw_sha256(b"checked held")).unwrap();
    });
    LOSE_COMMIT_ACKNOWLEDGMENT.set(true);
    let result = selected.select_current_export();
    LOSE_COMMIT_ACKNOWLEDGMENT.set(false);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("acknowledgment lost")
    );
    let checked = selected.read_current_export().unwrap().unwrap();
    assert_eq!(checked.attempt(), &key);
    assert_eq!(checked.parent(), key.baseline.accepted_commit);
    assert_eq!(checked.tree(), tree);
    assert_eq!(checked.gate_a_digest(), raw_sha256(&bytes));
    let staged = selected.stage_current_export(&consumer).unwrap();
    assert_eq!(staged.commit(), checked.commit());
    assert_eq!(staged.task_patch_digest(), checked.task_patch_digest());
    assert_eq!(
        fs::read(consumer.join("inert.txt")).unwrap(),
        b"a private inert fixture\n"
    );
    assert_eq!(
        fs::read(consumer.join("Cargo.lock")).unwrap(),
        b"# locked\nversion = 4\n"
    );
    assert!(!consumer.join(".git").exists());
    #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
    {
        let verify = || crate::subject_binding::verify_checked_export_stage(&objects, &checked, &consumer);
        assert!(verify().is_ok());
        let source = consumer.join("inert.txt");
        fs::write(&source, b"same path, other bytes\n").unwrap();
        assert!(verify().is_err());
        fs::write(&source, b"a private inert fixture\n").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(verify().is_err());
        fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(consumer.join("untracked"), b"not in export").unwrap();
        assert!(verify().is_err());
        fs::remove_file(consumer.join("untracked")).unwrap();
        assert!(verify().is_ok());
    }
    let review_dir = consumer.parent().unwrap().join("native-review-candidate");
    let review_export = selected.stage_current_review_checkout(&review_dir).unwrap();
    let verify = crate::subject_binding::verify_controlled_review_subject;
    let subject = verify(&review_dir, &review_export).unwrap();
    assert_eq!(subject.candidate().commit, checked.commit());
    assert_eq!(subject.candidate().tree, checked.tree());
    assert_eq!(
        subject.candidate().patch_identity,
        checked.task_patch_digest()
    );
    assert_eq!(
        subject.profile()["profile_digest"],
        subject.profile_digest()
    );
    assert_eq!(
        subject.export_receipt()["gateASha256"],
        checked.gate_a_digest()
    );
    assert_eq!(
        subject.export_receipt()["schema"],
        "work-engine.controlled-native-review.export.v1"
    );
    // A byte-identical checkout with an altered HEAD is not the selected export.
    let set_head = |oid| {
        crate::subject_binding::controlled_export_test_git(
            &review_dir,
            &["update-ref", "--no-deref", "HEAD", oid],
            None,
        );
    };
    set_head(checked.parent());
    assert!(verify(&review_dir, &review_export).is_err());
    set_head(checked.commit());
    fs::write(
        review_dir.join("inert.txt"),
        b"crossed physical candidate\n",
    )
    .unwrap();
    assert!(verify(&review_dir, &review_export).is_err());
    assert!(selected.stage_current_export(&consumer).is_err());
    assert!(
        selected
            .stage_current_export(&target.join("not-consumer"))
            .is_err()
    );
    // Restore just the deliberate crossed-checkout fixture byte before
    // testing the signed-owner-shaped admission cut.
    #[cfg(feature = "test-support")]
    let review_fixture = {
        use crate::job_admission::{JobAdmissionEffect, JobReviewPolicy};
        let (temp, mut doc, _, mut request) = crate::job_admission::tests::fixture();
        let pristine = consumer
            .parent()
            .unwrap()
            .join("exact-native-review-candidate");
        selected.stage_current_review_checkout(&pristine).unwrap();
        doc.repository = pristine.clone();
        request.identity = key.identity.clone();
        request.candidate = subject.candidate().clone();
        request.physical_profile_digest = subject.profile_digest().into();
        // This is a proposal/admission fixture, not an installed RP0
        // boundary. A controlled proposal still needs the typed manifest pin.
        request.controlled_rp0_manifest_sha256 = Some("c".repeat(64));
        doc.execution_template["identity"] = serde_json::json!(&request.identity);
        doc.execution_template["attemptId"] = serde_json::json!(&request.identity.attempt_id);
        doc.review_selection_template = doc.proposed_review_selection(&request).unwrap();
        fs::write(
            temp.path().join("policy.json"),
            serde_json::to_vec(&doc).unwrap(),
        )
        .unwrap();
        let policy = JobReviewPolicy::open_fixture(&temp.path().join("policy.json")).unwrap();
        let hash = doc.proposal_sha256().unwrap();
        let job = temp.path().join(request.directory_name().unwrap());
        fs::create_dir(&job).unwrap();
        fs::set_permissions(&job, fs::Permissions::from_mode(0o700)).unwrap();
        let projection = policy.review_selection(&request).unwrap();
        let admit = |pin: &str| {
            selected.admit_current_export_review_fixture(
                &pristine,
                &policy,
                pin,
                &request,
                &projection,
                || Ok(()),
            )
        };
        let withheld = selected.admit_current_export_review_fixture(
            &pristine, &policy, &hash, &request, &projection, || {
                assert!(matches!(selected.inner.try_lock(), Err(std::sync::TryLockError::WouldBlock)));
                Err(CampaignError::Conflict("frozen RP0 readback refused".into()))
            },
        );
        assert!(withheld.err().unwrap().to_string().contains("frozen RP0 readback refused"));
        assert!(!job.join("review-admission.json").exists());
        assert!(!job.join("review-admission.pending").exists());
        let crossed_checkout = selected.admit_current_export_review_fixture(
            &pristine, &policy, &hash, &request, &projection, || {
                fs::write(pristine.join("inert.txt"), b"crossed during RP0 readback\n").unwrap();
                Ok(())
            },
        );
        assert!(crossed_checkout.is_err());
        assert!(!job.join("review-admission.json").exists());
        fs::write(pristine.join("inert.txt"), b"a private inert fixture\n").unwrap();
        assert!(admit(&"e".repeat(64)).is_err());
        assert!(!job.join("review-admission.json").exists());
        let JobAdmissionEffect::Committed(first) = admit(&hash).unwrap() else {
            panic!("expected one fixture publication")
        };
        let mut crossed = request.clone();
        crossed.controlled_rp0_manifest_sha256 = Some("d".repeat(64));
        // The policy template need not name the concrete RP0 instance.
        // Once bound, the same attempt cannot adopt a different instance.
        assert_eq!(crossed.directory_name().unwrap(), request.directory_name().unwrap());
        assert!(policy.reopen(&crossed).is_err());
        assert!(selected.admit_current_export_review_fixture(
            &pristine, &policy, &hash, &crossed, &projection, || Ok(()),
        ).is_err());
        let JobAdmissionEffect::Replayed(second) = admit(&hash).unwrap() else {
            panic!("readback, not a second job publication")
        };
        assert_eq!(first.digest(), second.digest());
        (temp, pristine, policy, hash, request, projection, job)
    };
    let before = physical(&fixture.root);
    assert!(
        selected
            .select_current_export()
            .unwrap_err()
            .to_string()
            .contains("already selected")
    );
    assert_eq!(
        selected.read_current_export().unwrap().unwrap().commit(),
        checked.commit()
    );
    assert_eq!(physical(&fixture.root), before);
    assert_eq!(
        selected
            .read_current_export_for_review()
            .unwrap()
            .unwrap()
            .commit(),
        checked.commit()
    );
    assert_eq!(
        selected.revoke_current().unwrap(),
        AttemptHistory::CommittedThenRevoked(key)
    );
    assert!(selected.read_current_export_for_review().unwrap().is_none());
    #[cfg(feature = "test-support")]
    {
        let (_temp, candidate, policy, hash, request, projection, job) = review_fixture;
        let final_path = job.join("review-admission.json");
        let retained = fs::read(&final_path).unwrap();
        let refusal = selected
            .admit_current_export_review_fixture(&candidate, &policy, &hash, &request, &projection, || Ok(()))
            .err()
            .expect("revoked before issue/readmit must refuse");
        assert!(refusal.to_string().contains("not current"));
        assert_eq!(fs::read(final_path).unwrap(), retained);
    }
    assert_eq!(
        selected.read_current_export().unwrap().unwrap().commit(),
        checked.commit()
    );
    fs::write(target.join("gate-a-stdout"), b"changed").unwrap();
    let blocked = base.path().join("unverified");
    assert!(selected.stage_current_export(&blocked).is_err());
    assert!(!blocked.exists());
    assert!(selected.read_current_export().is_err());
    assert!(selected.select_current_export().is_err());
}
