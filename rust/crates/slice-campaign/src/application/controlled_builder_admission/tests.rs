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
        self.with_approval(approval, |pins| {
            self.live().commit_controlled_builder(pins, expected)
        })
    }

    fn commit(&self) -> std::result::Result<CommittedBuilderAttempt, AdmissionError> {
        self.commit_at(&self.approval, &self.expected)
    }

    fn revoke(&self) -> AttemptHistory {
        self.with(|pins| self.live().revoke_controlled_builder(pins))
            .unwrap()
    }

    fn reconcile(&self) -> AttemptHistory {
        self.with(|pins| self.live().reconcile_controlled_builder(pins))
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
fn deterministic_refusals_touch_no_storage() {
    let fixture = Fixture::new();
    let owner = fixture.live();
    let unconfigured = OwnerPins {
        prebuild_selected_sha256: Some(&fixture.prebuild_sha256),
        prebuild_document: &fixture.prebuild,
        approval_selected_sha256: None,
        approval_document: b"not json",
    };
    let error =
        fixture.untouched(|| owner.commit_controlled_builder(unconfigured, &fixture.expected));
    assert!(error.contains("not configured"), "{error}");

    let bytes = serde_json::to_vec(&fixture.approval).unwrap();
    let changed_approval = OwnerPins {
        prebuild_selected_sha256: Some(&fixture.prebuild_sha256),
        prebuild_document: &fixture.prebuild,
        approval_selected_sha256: Some(&raw_sha256(b"another approval")),
        approval_document: &bytes,
    };
    let error =
        fixture.untouched(|| owner.commit_controlled_builder(changed_approval, &fixture.expected));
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
            owner.commit_controlled_builder(pins, &fixture.expected)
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
