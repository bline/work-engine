//! Inert tests. Every reader below is an authentic-in-test owner port; no
//! production reader exists, so these verdicts never leave the crate.
use super::*;
use crate::{Baseline, CampaignIdentity};
use std::cell::RefCell;

const PRODUCER: &str = "test-gate-b-producer";
const OBSERVER: &str = "test-d7-observer";

fn sha(byte: char) -> String {
    byte.to_string().repeat(64)
}
fn oid(byte: char) -> String {
    byte.to_string().repeat(40)
}

pub(super) fn attempt() -> A11AttemptKey {
    A11AttemptKey {
        root_id: "test-campaign-root".into(),
        identity: CampaignIdentity {
            run_id: "test-run".into(),
            slice_number: 1,
            attempt_id: "test-campaign-attempt".into(),
            plan_version: "test-plan".into(),
        },
        revision: CampaignRevision::new(sha('1')).unwrap(),
        objective_sha256: sha('2'),
        baseline: Baseline {
            accepted_commit: oid('3'),
            accepted_tree: oid('4'),
            inter_slice_commit: oid('3'),
        },
        approval_id: "test-owner-approval".into(),
        approval_sha256: sha('9'),
        server_job_sha256: sha('e'),
        expires_at_unix_ms: 2_000_000_000_000,
        attempt_id: sha('a'),
        operation_id: sha('b'),
        host_selection_sha256: sha('5'),
        task_sha256: sha('6'),
        task_byte_bound: 4096,
    }
}

/// Exact #6579 frozen evaluator manifest pins; version and cases are test values.
fn harness() -> A11HarnessPin {
    A11HarnessPin {
        freeze_manifest_sha256: "5bcc9ad2d422fcdca77542822323bbbde8e16925008bee0b5edb6d24155186d2"
            .into(),
        freeze_entries_sha256: "317424da2d2254e30af608449bb44b84d486d0e2d65b7f00d537aa8ad8b8e82c"
            .into(),
        freeze_entry_count: 8,
        harness_version: "test-harness-version".into(),
        cases_sha256: sha('7'),
        case_count: 3,
    }
}

pub(super) fn pins() -> ControlledA11Pins {
    ControlledA11Pins::new(
        attempt(),
        harness(),
        PRODUCER.into(),
        OBSERVER.into(),
        sha('f'),
        sha('8'),
    )
    .unwrap()
}

pub(super) fn export_identity() -> ExportIdentity {
    ExportIdentity {
        commit: oid('a'),
        tree: oid('b'),
        task_patch_digest: sha('c'),
    }
}

fn subject() -> String {
    SubjectParts {
        commit: &oid('a'),
        tree: &oid('b'),
        patch_identity: &sha('c'),
    }
    .digest()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Read {
    Export,
    GateB,
    D7,
    Review,
}

struct Owners {
    export: OwnerReadback<ExportObservation>,
    gate_b: OwnerReadback<GateBObservation>,
    d7: OwnerReadback<D7Observation>,
    review: OwnerReadback<ReviewObservation>,
    reads: RefCell<Vec<Read>>,
    review_inputs: RefCell<Vec<(A11AttemptKey, String)>>,
}

impl Owners {
    fn authentic() -> Self {
        Self {
            export: OwnerReadback::Observed(ExportObservation {
                attempt: attempt(),
                parent_commit: oid('3'),
                export: export_identity(),
                gate_a_receipt_sha256: sha('d'),
            }),
            gate_b: OwnerReadback::Observed(GateBObservation {
                attempt: attempt(),
                producer: PRODUCER.into(),
                export: export_identity(),
                gate_a_receipt_sha256: sha('d'),
                harness: ObservedHarness {
                    freeze_manifest_sha256: harness().freeze_manifest_sha256,
                    freeze_entries_sha256: harness().freeze_entries_sha256,
                    freeze_entry_count: 8,
                    harness_version: "test-harness-version".into(),
                    cases_sha256: sha('7'),
                },
                cases_executed: 3,
                cases_passed: 3,
                verdict: GateBVerdict::Passed,
                result_sha256: sha('e'),
            }),
            d7: OwnerReadback::Observed(D7Observation {
                attempt: attempt(),
                observer: OBSERVER.into(),
                actor_sha256: sha('f'),
                confinement_policy_sha256: sha('8'),
                enforcement: D7Enforcement::Effective,
                status: D7Status::Confined,
                readback_sha256: sha('9'),
            }),
            review: OwnerReadback::Observed(ReviewObservation {
                attempt: attempt(),
                subject_digest: subject(),
                outcome: InitialOutcomeKind::Reported,
                committed_revision: CampaignRevision::new(sha('0')).unwrap(),
                commit_receipt_sha256: sha('a'),
                review_operation_id: "test-review-operation".into(),
                native_verdict: "test-native-verdict".into(),
            }),
            reads: RefCell::default(),
            review_inputs: RefCell::default(),
        }
    }
    fn export_mut(&mut self) -> &mut ExportObservation {
        match &mut self.export {
            OwnerReadback::Observed(value) => value,
            _ => unreachable!(),
        }
    }
    fn gate_b_mut(&mut self) -> &mut GateBObservation {
        match &mut self.gate_b {
            OwnerReadback::Observed(value) => value,
            _ => unreachable!(),
        }
    }
    fn d7_mut(&mut self) -> &mut D7Observation {
        match &mut self.d7 {
            OwnerReadback::Observed(value) => value,
            _ => unreachable!(),
        }
    }
    fn review_mut(&mut self) -> &mut ReviewObservation {
        match &mut self.review {
            OwnerReadback::Observed(value) => value,
            _ => unreachable!(),
        }
    }
    fn attempt_mut(&mut self, component: A11Component) -> &mut A11AttemptKey {
        match component {
            A11Component::Export => &mut self.export_mut().attempt,
            A11Component::GateB => &mut self.gate_b_mut().attempt,
            A11Component::D7 => &mut self.d7_mut().attempt,
            A11Component::Review => &mut self.review_mut().attempt,
            A11Component::Package => unreachable!(),
        }
    }
    fn set_absent(&mut self, component: A11Component, reason: Option<&str>) {
        let unresolved = reason.map(String::from);
        match component {
            A11Component::Export => {
                self.export = unresolved.map_or(OwnerReadback::Absent, OwnerReadback::Unresolved)
            }
            A11Component::GateB => {
                self.gate_b = unresolved.map_or(OwnerReadback::Absent, OwnerReadback::Unresolved)
            }
            A11Component::D7 => {
                self.d7 = unresolved.map_or(OwnerReadback::Absent, OwnerReadback::Unresolved)
            }
            A11Component::Review => {
                self.review = unresolved.map_or(OwnerReadback::Absent, OwnerReadback::Unresolved)
            }
            A11Component::Package => unreachable!(),
        }
    }
    fn readers(&self) -> A11Readers<'_> {
        A11Readers {
            export: self,
            gate_b: self,
            d7: self,
            review: self,
        }
    }
    fn verify(&self) -> std::result::Result<A11DecisionPackage, A11Refusal> {
        verify_decision_package(&pins(), &self.readers())
    }
    fn refused(&self) -> Vec<(A11Component, A11RefusalKind)> {
        let refusal = self.verify().expect_err("package must be refused");
        refusal
            .refusals
            .iter()
            .map(|r| (r.component, r.kind))
            .collect()
    }
}

impl CheckedExportReader for Owners {
    fn read_export(&self, _: &A11AttemptKey) -> OwnerReadback<ExportObservation> {
        self.reads.borrow_mut().push(Read::Export);
        self.export.clone()
    }
}
impl GateBReader for Owners {
    fn read_gate_b(
        &self,
        _: &A11AttemptKey,
        _: &ExportIdentity,
    ) -> OwnerReadback<GateBObservation> {
        self.reads.borrow_mut().push(Read::GateB);
        self.gate_b.clone()
    }
}
impl D7Reader for Owners {
    fn read_d7(&self, _: &A11AttemptKey) -> OwnerReadback<D7Observation> {
        self.reads.borrow_mut().push(Read::D7);
        self.d7.clone()
    }
}
impl CheckedReviewReader for Owners {
    fn read_review(
        &self,
        attempt: &A11AttemptKey,
        subject: &str,
    ) -> OwnerReadback<ReviewObservation> {
        self.reads.borrow_mut().push(Read::Review);
        self.review_inputs
            .borrow_mut()
            .push((attempt.clone(), subject.into()));
        self.review.clone()
    }
}

const COMPONENTS: [A11Component; 4] = [
    A11Component::Export,
    A11Component::GateB,
    A11Component::D7,
    A11Component::Review,
];

#[test]
fn authentic_in_test_owner_ports_join_one_package() {
    let owners = Owners::authentic();
    let package = owners.verify().unwrap();
    require_sha(package.package_sha256(), "package").unwrap();
    assert_eq!(package.export().export(), &export_identity());
    assert_eq!(package.export().subject_digest(), subject());
    assert_eq!(package.review().native_verdict(), "test-native-verdict");
    assert_eq!(
        *owners.reads.borrow(),
        [Read::Export, Read::D7, Read::GateB, Read::Review]
    );
    assert_eq!(*owners.review_inputs.borrow(), [(attempt(), subject())]);
    recheck_decision_package(&pins(), &owners.readers(), &package).unwrap();
    assert_eq!(
        owners.verify().unwrap().package_sha256(),
        package.package_sha256(),
        "same readbacks produce the same package"
    );
}

#[test]
fn missing_export_refuses_before_gate_b_or_review_is_read() {
    for reason in [None, Some("export owner unavailable")] {
        let mut owners = Owners::authentic();
        owners.set_absent(A11Component::Export, reason);
        let kind = if reason.is_some() {
            A11RefusalKind::Unresolved
        } else {
            A11RefusalKind::Missing
        };
        assert_eq!(owners.refused(), [(A11Component::Export, kind)]);
        assert_eq!(*owners.reads.borrow(), [Read::Export, Read::D7]);
    }
    let mut owners = Owners::authentic();
    owners.export_mut().parent_commit = oid('5');
    assert_eq!(
        owners.refused(),
        [(A11Component::Export, A11RefusalKind::PinMismatch)]
    );
    assert_eq!(*owners.reads.borrow(), [Read::Export, Read::D7]);
}

#[test]
fn each_missing_or_unresolved_component_refuses_only_itself() {
    for component in COMPONENTS {
        for (reason, kind) in [
            (None, A11RefusalKind::Missing),
            (Some("owner outcome uncertain"), A11RefusalKind::Unresolved),
        ] {
            let mut owners = Owners::authentic();
            owners.set_absent(component, reason);
            assert_eq!(owners.refused(), [(component, kind)], "{component:?}");
        }
    }
}

#[test]
fn crossed_and_stale_attempts_refuse_each_component() {
    type Change = fn(&mut A11AttemptKey);
    let crossed: [Change; 11] = [
        |a| a.root_id = "other-root".into(),
        |a| a.identity.attempt_id = "other-campaign-attempt".into(),
        |a| a.objective_sha256 = sha('9'),
        |a| a.baseline.accepted_tree = oid('9'),
        |a| a.attempt_id = "other-admitted-attempt".into(),
        |a| a.operation_id = "other-admitted-operation".into(),
        |a| a.host_selection_sha256 = sha('9'),
        |a| a.task_byte_bound = 4097,
        |a| a.task_sha256 = sha('9'),
        |a| a.server_job_sha256 = sha('a'),
        |a| a.approval_sha256 = sha('b'),
    ];
    for component in COMPONENTS {
        for change in crossed {
            let mut owners = Owners::authentic();
            change(owners.attempt_mut(component));
            assert_eq!(
                owners.refused(),
                [(component, A11RefusalKind::Crossed)],
                "{component:?}"
            );
        }
        let mut owners = Owners::authentic();
        owners.attempt_mut(component).revision = CampaignRevision::new(sha('9')).unwrap();
        assert_eq!(
            owners.refused(),
            [(component, A11RefusalKind::Stale)],
            "{component:?}"
        );
    }
}

#[test]
fn gate_b_must_be_complete_passed_pinned_and_on_the_checked_export() {
    type Change = fn(&mut GateBObservation);
    let cases: [(Change, A11RefusalKind); 13] = [
        (|g| g.verdict = GateBVerdict::Failed, A11RefusalKind::Failed),
        (
            |g| g.verdict = GateBVerdict::Unknown,
            A11RefusalKind::Unresolved,
        ),
        (|g| g.cases_executed = 2, A11RefusalKind::Incomplete),
        (|g| g.cases_passed = 2, A11RefusalKind::Incomplete),
        (
            |g| g.harness.freeze_manifest_sha256 = sha('9'),
            A11RefusalKind::PinMismatch,
        ),
        (
            |g| g.harness.freeze_entries_sha256 = sha('9'),
            A11RefusalKind::PinMismatch,
        ),
        (
            |g| g.harness.freeze_entry_count = 7,
            A11RefusalKind::PinMismatch,
        ),
        (
            |g| g.harness.harness_version = "other-version".into(),
            A11RefusalKind::PinMismatch,
        ),
        (
            |g| g.harness.cases_sha256 = sha('9'),
            A11RefusalKind::PinMismatch,
        ),
        (
            |g| g.producer = OBSERVER.into(),
            A11RefusalKind::PinMismatch,
        ),
        (|g| g.export.tree = oid('9'), A11RefusalKind::Stale),
        (
            |g| g.gate_a_receipt_sha256 = sha('9'),
            A11RefusalKind::Stale,
        ),
        (
            |g| g.result_sha256 = "not-a-digest".into(),
            A11RefusalKind::Malformed,
        ),
    ];
    for (change, kind) in cases {
        let mut owners = Owners::authentic();
        change(owners.gate_b_mut());
        assert_eq!(owners.refused(), [(A11Component::GateB, kind)]);
    }
}

#[test]
fn d7_must_be_effective_confined_and_separately_observed() {
    type Change = fn(&mut D7Observation);
    let cases: [(Change, A11RefusalKind); 8] = [
        (
            |d| d.enforcement = D7Enforcement::ConfiguredOnly,
            A11RefusalKind::Incomplete,
        ),
        (|d| d.status = D7Status::Violated, A11RefusalKind::Failed),
        (
            |d| d.status = D7Status::Unestablished,
            A11RefusalKind::Unresolved,
        ),
        (
            |d| d.confinement_policy_sha256 = sha('9'),
            A11RefusalKind::PinMismatch,
        ),
        (
            |d| d.observer = PRODUCER.into(),
            A11RefusalKind::PinMismatch,
        ),
        (
            |d| d.readback_sha256 = String::new(),
            A11RefusalKind::Malformed,
        ),
        (|d| d.actor_sha256 = sha('F'), A11RefusalKind::Malformed),
        (|d| d.actor_sha256 = sha('0'), A11RefusalKind::PinMismatch),
    ];
    for (change, kind) in cases {
        let mut owners = Owners::authentic();
        change(owners.d7_mut());
        assert_eq!(owners.refused(), [(A11Component::D7, kind)]);
    }
    let same_observer = ControlledA11Pins::new(
        attempt(),
        harness(),
        PRODUCER.into(),
        PRODUCER.into(),
        sha('f'),
        sha('8'),
    );
    assert!(
        same_observer.is_err(),
        "D7 observer must not be the Gate B producer"
    );
}

#[test]
fn review_must_be_committed_reported_on_the_exact_subject() {
    type Change = fn(&mut ReviewObservation);
    let cases: [(Change, A11RefusalKind); 5] = [
        (|r| r.subject_digest = sha('9'), A11RefusalKind::Stale),
        (
            |r| r.outcome = InitialOutcomeKind::EvidenceUnestablished,
            A11RefusalKind::Unresolved,
        ),
        (
            |r| r.outcome = InitialOutcomeKind::AwaitingBuilder,
            A11RefusalKind::Incomplete,
        ),
        (
            |r| r.commit_receipt_sha256 = oid('a'),
            A11RefusalKind::Malformed,
        ),
        (
            |r| r.review_operation_id = " ".into(),
            A11RefusalKind::Malformed,
        ),
    ];
    for (change, kind) in cases {
        let mut owners = Owners::authentic();
        change(owners.review_mut());
        assert_eq!(owners.refused(), [(A11Component::Review, kind)]);
    }
}

#[test]
fn review_is_checked_independently_of_gate_b() {
    let mut absent = Owners::authentic();
    absent.set_absent(A11Component::GateB, None);
    let mut failed = Owners::authentic();
    failed.gate_b_mut().verdict = GateBVerdict::Failed;
    assert_eq!(
        absent.refused(),
        [(A11Component::GateB, A11RefusalKind::Missing)]
    );
    assert_eq!(
        failed.refused(),
        [(A11Component::GateB, A11RefusalKind::Failed)]
    );
    let passed = Owners::authentic();
    passed.verify().unwrap();
    for owners in [&absent, &failed, &passed] {
        assert_eq!(
            *owners.review_inputs.borrow(),
            [(attempt(), subject())],
            "review readback input is the attempt and subject only"
        );
    }

    let mut review_refused = Owners::authentic();
    review_refused.set_absent(A11Component::Review, None);
    assert_eq!(
        review_refused.refused(),
        [(A11Component::Review, A11RefusalKind::Missing)],
        "a passed Gate B does not substitute for the committed review"
    );
}

#[test]
fn export_must_be_well_formed_on_the_admitted_baseline() {
    type Change = fn(&mut ExportObservation);
    let cases: [(Change, A11RefusalKind); 5] = [
        (|e| e.parent_commit = oid('4'), A11RefusalKind::PinMismatch),
        (
            |e| e.parent_commit = "3".repeat(39),
            A11RefusalKind::Malformed,
        ),
        (
            |e| e.export.tree = "B".repeat(40),
            A11RefusalKind::Malformed,
        ),
        (
            |e| e.export.task_patch_digest = oid('c'),
            A11RefusalKind::Malformed,
        ),
        (
            |e| e.gate_a_receipt_sha256 = String::new(),
            A11RefusalKind::Malformed,
        ),
    ];
    for (change, kind) in cases {
        let mut owners = Owners::authentic();
        change(owners.export_mut());
        assert_eq!(owners.refused(), [(A11Component::Export, kind)]);
    }
}

#[test]
fn recheck_refuses_changed_or_lost_readbacks() {
    let package = Owners::authentic().verify().unwrap();

    let mut changed = Owners::authentic();
    changed.gate_b_mut().result_sha256 = sha('9');
    let refusal = recheck_decision_package(&pins(), &changed.readers(), &package).unwrap_err();
    assert_eq!(
        refusal.refusals,
        [ComponentRefusal {
            component: A11Component::Package,
            kind: A11RefusalKind::Stale,
            detail: "owner readbacks changed since the package was checked".into(),
        }]
    );

    let mut lost = Owners::authentic();
    lost.set_absent(A11Component::D7, Some("observer restarted"));
    let refusal = recheck_decision_package(&pins(), &lost.readers(), &package).unwrap_err();
    assert_eq!(refusal.refusals.len(), 1);
    assert_eq!(refusal.refusals[0].component, A11Component::D7);
    assert_eq!(refusal.refusals[0].kind, A11RefusalKind::Unresolved);
}

#[test]
fn pins_refuse_malformed_owner_expectations() {
    type AttemptChange = fn(&mut A11AttemptKey);
    let attempt_changes: [AttemptChange; 5] = [
        |a| a.objective_sha256 = "2".repeat(63),
        |a| a.baseline.accepted_commit = "3".repeat(12),
        |a| a.task_byte_bound = 0,
        |a| a.operation_id = String::new(),
        |a| a.identity.run_id = " ".into(),
    ];
    for change in attempt_changes {
        let mut key = attempt();
        change(&mut key);
        assert!(
            ControlledA11Pins::new(
                key,
                harness(),
                PRODUCER.into(),
                OBSERVER.into(),
                sha('f'),
                sha('8')
            )
            .is_err()
        );
    }
    type HarnessChange = fn(&mut A11HarnessPin);
    let harness_changes: [HarnessChange; 4] = [
        |h| h.freeze_manifest_sha256 = String::new(),
        |h| h.case_count = 0,
        |h| h.freeze_entry_count = 0,
        |h| h.harness_version = String::new(),
    ];
    for change in harness_changes {
        let mut pin = harness();
        change(&mut pin);
        assert!(
            ControlledA11Pins::new(
                attempt(),
                pin,
                PRODUCER.into(),
                OBSERVER.into(),
                sha('f'),
                sha('8')
            )
            .is_err()
        );
    }
    assert!(
        ControlledA11Pins::new(
            attempt(),
            harness(),
            String::new(),
            OBSERVER.into(),
            sha('f'),
            sha('8')
        )
        .is_err()
    );
    assert!(
        ControlledA11Pins::new(
            attempt(),
            harness(),
            PRODUCER.into(),
            OBSERVER.into(),
            sha('f'),
            oid('8')
        )
        .is_err()
    );
}
