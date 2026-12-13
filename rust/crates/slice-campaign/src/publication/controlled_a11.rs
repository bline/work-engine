//! Private Milestone A / A11 decision-package consumer.
//!
//! For one protected attempt this joins the campaign's checked single-parent
//! export, a complete owner-pinned Gate B verdict on that export, separately
//! observed D7 confinement evidence for the same attempt, and the committed
//! checked independent review of the same exported subject. It issues no gate,
//! review, D7 or publication state and advances no existing record; it checks
//! owner readbacks against owner pins and nothing else.
//!
//! The owner archive readers and committed review join are crate-private;
//! no producer, observer or dispatch is selected by default. Observations are typed
//! values returned by owning ports; none is deserialized from a request. A
//! package is the input to an explicit final owner decision, never acceptance,
//! publication eligibility, review issuance or credit. Missing, unresolved,
//! crossed, stale, failed or unpinned evidence is never a pass.

use crate::codec::campaign_digest;
use crate::contract::CampaignRevision;
use crate::subject_binding::CheckedControlledExport;
use crate::{CampaignError, InitialOutcomeKind, Result, require_sha, require_text};
use review_episode_core::implementation_review_v1::SubjectParts;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use slice_campaign_identity::ControlledAttemptKey as A11AttemptKey;

#[cfg(feature = "controlled-builder-admission")]
pub(super) mod gate_b_cases;
#[cfg(feature = "controlled-builder-admission")]
pub(super) mod owner_readers;
#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub(crate) use owner_readers::attributed_gate::{
    HostedGateBIntentJoin, check_independent_disposition, check_selected_principals,
    hosted_publication,
};
#[cfg(test)]
mod tests;

const PACKAGE_SCHEMA: &str = "controlled-a11-decision-package-v2";
const PINS_SCHEMA: &str = "controlled-a11-pins-v2";

/// Exact exported subject: commit, tree and canonical `task_patch_digest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ExportIdentity {
    pub commit: String,
    pub tree: String,
    pub task_patch_digest: String,
}

impl ExportIdentity {
    fn validate(&self) -> Result<()> {
        require_git_oid(&self.commit, "exported commit")?;
        require_git_oid(&self.tree, "exported tree")?;
        require_sha(&self.task_patch_digest, "task patch digest")
    }
    /// Review subject `S` exactly as the implementation-review episode spells it.
    fn subject_digest(&self) -> String {
        SubjectParts {
            commit: &self.commit,
            tree: &self.tree,
            patch_identity: &self.task_patch_digest,
        }
        .digest()
    }
}

/// Independently pinned A11 evaluator harness, cases and version for Gate B.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct A11HarnessPin {
    pub freeze_manifest_sha256: String,
    pub freeze_entries_sha256: String,
    pub freeze_entry_count: u32,
    pub harness_version: String,
    pub cases_sha256: String,
    pub case_count: u32,
}

impl A11HarnessPin {
    fn validate(&self) -> Result<()> {
        require_sha(&self.freeze_manifest_sha256, "harness freeze manifest")?;
        require_sha(&self.freeze_entries_sha256, "harness freeze entries")?;
        require_sha(&self.cases_sha256, "harness cases")?;
        require_text(&self.harness_version, "harness version")?;
        if self.freeze_entry_count == 0 || self.case_count == 0 {
            return Err(CampaignError::Contract(
                "harness entries and cases must be nonempty".into(),
            ));
        }
        Ok(())
    }
}

/// Owner expectations for one attempt. Trusted composition supplies these
/// independently of any request; they are deliberately not deserializable.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ControlledA11Pins {
    attempt: A11AttemptKey,
    harness: A11HarnessPin,
    gate_b_producer: String,
    d7_observer: String,
    d7_actor_sha256: String,
    d7_confinement_policy_sha256: String,
}

impl ControlledA11Pins {
    pub(crate) fn new(
        attempt: A11AttemptKey,
        harness: A11HarnessPin,
        gate_b_producer: String,
        d7_observer: String,
        d7_actor_sha256: String,
        d7_confinement_policy_sha256: String,
    ) -> Result<Self> {
        attempt.validate()?;
        harness.validate()?;
        require_text(&gate_b_producer, "Gate B producer")?;
        require_text(&d7_observer, "D7 observer")?;
        require_sha(&d7_actor_sha256, "expected D7 actor")?;
        require_sha(&d7_confinement_policy_sha256, "D7 confinement policy")?;
        if gate_b_producer == d7_observer {
            return Err(CampaignError::Contract(
                "D7 must be observed separately from the Gate B producer".into(),
            ));
        }
        Ok(Self {
            attempt,
            harness,
            gate_b_producer,
            d7_observer,
            d7_actor_sha256,
            d7_confinement_policy_sha256,
        })
    }
    fn digest(&self) -> Result<String> {
        campaign_digest(&json!({"schema": PINS_SCHEMA, "pins": to_value(self)?}))
    }
}

/// One owner readback. Absence and uncertainty are distinct, and neither passes.
#[derive(Clone, Debug)]
pub(crate) enum OwnerReadback<T> {
    Observed(T),
    Absent,
    Unresolved(String),
}

/// Raw export readback from the Gate A/export owner.
#[derive(Clone, Debug)]
pub(crate) struct ExportObservation {
    pub attempt: A11AttemptKey,
    pub parent_commit: String,
    pub export: ExportIdentity,
    pub gate_a_receipt_sha256: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GateBVerdict {
    Passed,
    Failed,
    Unknown,
}

/// Harness identity as observed by the Gate B producer for its execution.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ObservedHarness {
    pub freeze_manifest_sha256: String,
    pub freeze_entries_sha256: String,
    pub freeze_entry_count: u32,
    pub harness_version: String,
    pub cases_sha256: String,
}

/// Raw Gate B readback from the owner-pinned A11 acceptance producer.
#[derive(Clone, Debug)]
pub(crate) struct GateBObservation {
    pub attempt: A11AttemptKey,
    pub producer: String,
    pub export: ExportIdentity,
    pub gate_a_receipt_sha256: String,
    pub harness: ObservedHarness,
    pub cases_executed: u32,
    pub cases_passed: u32,
    pub verdict: GateBVerdict,
    pub result_sha256: String,
}

/// Whether the observer saw the confinement in effect or only configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum D7Enforcement {
    Effective,
    ConfiguredOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum D7Status {
    Confined,
    Violated,
    Unestablished,
}

/// Raw same-attempt actor/component confinement readback from the D7 observer.
#[derive(Clone, Debug)]
pub(crate) struct D7Observation {
    pub attempt: A11AttemptKey,
    pub observer: String,
    pub actor_sha256: String,
    pub confinement_policy_sha256: String,
    pub enforcement: D7Enforcement,
    pub status: D7Status,
    pub readback_sha256: String,
}

/// Raw committed review readback from the campaign review owner. It has no
/// Gate B input: review and Gate B are siblings on the same export.
#[derive(Clone, Debug)]
pub(crate) struct ReviewObservation {
    pub attempt: A11AttemptKey,
    pub subject_digest: String,
    pub outcome: InitialOutcomeKind,
    pub committed_revision: CampaignRevision,
    pub commit_receipt_sha256: String,
    pub review_operation_id: String,
    pub native_verdict: String,
}

/// Gate A/export owner port; it returns the checked export for the pinned attempt.
pub(crate) trait CheckedExportReader {
    fn read_export(&self, attempt: &A11AttemptKey) -> OwnerReadback<ExportObservation>;
}

/// Exact, lossless join from the Gate A/export verifier. No JSON decoding,
/// loose subject reconstruction, or re-reading a builder workspace. Leave
/// correspondence checking to the consumer so stale and crossed subjects
/// retain their distinct dispositions.
impl CheckedExportReader for CheckedControlledExport {
    fn read_export(&self, _: &A11AttemptKey) -> OwnerReadback<ExportObservation> {
        OwnerReadback::Observed(ExportObservation {
            attempt: self.attempt().clone(),
            parent_commit: self.parent().into(),
            export: ExportIdentity {
                commit: self.commit().into(),
                tree: self.tree().into(),
                task_patch_digest: self.task_patch_digest().into(),
            },
            gate_a_receipt_sha256: self.gate_a_digest().into(),
        })
    }
}
/// Gate B owner port; read only after the export is checked.
pub(crate) trait GateBReader {
    fn read_gate_b(
        &self,
        attempt: &A11AttemptKey,
        export: &ExportIdentity,
    ) -> OwnerReadback<GateBObservation>;
}
/// Separately administered D7 observer port.
pub(crate) trait D7Reader {
    fn read_d7(&self, attempt: &A11AttemptKey) -> OwnerReadback<D7Observation>;
}
/// Campaign review owner port; it receives only the attempt and subject `S`
/// and observes only a committed outcome registration, never a pending one.
pub(crate) trait CheckedReviewReader {
    fn read_review(
        &self,
        attempt: &A11AttemptKey,
        subject_digest: &str,
    ) -> OwnerReadback<ReviewObservation>;
}

/// The independently selected owner readers for one decision package.
pub(crate) struct A11Readers<'a> {
    pub export: &'a dyn CheckedExportReader,
    pub gate_b: &'a dyn GateBReader,
    pub d7: &'a dyn D7Reader,
    pub review: &'a dyn CheckedReviewReader,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum A11Component {
    Export,
    GateB,
    D7,
    Review,
    Package,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum A11RefusalKind {
    Missing,
    Unresolved,
    /// Bound to another attempt, root, objective, baseline, selection or task.
    Crossed,
    /// Same attempt, but a superseded revision, export or package.
    Stale,
    /// A definitive negative owner verdict.
    Failed,
    /// Producer, observer, harness, policy or baseline differs from the pin.
    PinMismatch,
    /// Observed but not complete, effective or committed.
    Incomplete,
    Malformed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComponentRefusal {
    pub component: A11Component,
    pub kind: A11RefusalKind,
    pub detail: String,
}

/// Every refused component of one verification. Components are checked
/// independently, so one component's refusal does not hide another's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct A11Refusal {
    pub refusals: Vec<ComponentRefusal>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckedA11Export {
    parent_commit: String,
    export: ExportIdentity,
    gate_a_receipt_sha256: String,
    subject_digest: String,
}
impl CheckedA11Export {
    pub(crate) fn export(&self) -> &ExportIdentity {
        &self.export
    }
    pub(crate) fn subject_digest(&self) -> &str {
        &self.subject_digest
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckedGateB {
    producer: String,
    cases_passed: u32,
    result_sha256: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckedD7 {
    observer: String,
    actor_sha256: String,
    confinement_policy_sha256: String,
    readback_sha256: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckedA11Review {
    subject_digest: String,
    committed_revision: CampaignRevision,
    commit_receipt_sha256: String,
    review_operation_id: String,
    native_verdict: String,
}
impl CheckedA11Review {
    pub(crate) fn native_verdict(&self) -> &str {
        &self.native_verdict
    }
}

/// Checked join for an explicit final owner decision. Only [`verify_decision_package`]
/// constructs it; holding one authorizes nothing.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct A11DecisionPackage {
    pins_sha256: String,
    attempt: A11AttemptKey,
    export: CheckedA11Export,
    gate_b: CheckedGateB,
    d7: CheckedD7,
    review: CheckedA11Review,
    package_sha256: String,
}
impl A11DecisionPackage {
    pub(crate) fn package_sha256(&self) -> &str {
        &self.package_sha256
    }
    pub(crate) fn export(&self) -> &CheckedA11Export {
        &self.export
    }
    pub(crate) fn review(&self) -> &CheckedA11Review {
        &self.review
    }
}

type Checked<T> = std::result::Result<T, ComponentRefusal>;

fn refusal(component: A11Component, kind: A11RefusalKind, detail: &str) -> ComponentRefusal {
    ComponentRefusal {
        component,
        kind,
        detail: detail.into(),
    }
}

fn require_git_oid(value: &str, name: &str) -> Result<()> {
    if ![40, 64].contains(&value.len())
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(CampaignError::Contract(format!(
            "{name} must be a full lowercase Git OID"
        )));
    }
    Ok(())
}

fn to_value<T: Serialize>(value: &T) -> Result<Value> {
    serde_json::to_value(value).map_err(|e| CampaignError::Integrity(e.to_string()))
}

fn observed<T>(component: A11Component, readback: OwnerReadback<T>) -> Checked<T> {
    match readback {
        OwnerReadback::Observed(value) => Ok(value),
        OwnerReadback::Absent => Err(refusal(
            component,
            A11RefusalKind::Missing,
            "owner readback absent",
        )),
        OwnerReadback::Unresolved(reason) => Err(refusal(
            component,
            A11RefusalKind::Unresolved,
            &format!("owner readback unresolved: {reason}"),
        )),
    }
}

/// Same attempt means the full pinned key, compared structurally. A differing
/// admission revision alone is stale; any other difference is crossed.
fn same_attempt(
    component: A11Component,
    pinned: &A11AttemptKey,
    seen: &A11AttemptKey,
) -> Checked<()> {
    if seen == pinned {
        return Ok(());
    }
    let mut revision_only = seen.clone();
    revision_only.revision = pinned.revision.clone();
    if revision_only == *pinned {
        return Err(refusal(
            component,
            A11RefusalKind::Stale,
            "admission revision differs from the pinned attempt",
        ));
    }
    Err(refusal(
        component,
        A11RefusalKind::Crossed,
        "readback belongs to another attempt",
    ))
}

fn well_formed(component: A11Component, check: Result<()>) -> Checked<()> {
    check.map_err(|e| refusal(component, A11RefusalKind::Malformed, &e.to_string()))
}

fn check_export(pins: &ControlledA11Pins, seen: ExportObservation) -> Checked<CheckedA11Export> {
    let c = A11Component::Export;
    same_attempt(c, &pins.attempt, &seen.attempt)?;
    well_formed(c, seen.export.validate())?;
    well_formed(c, require_git_oid(&seen.parent_commit, "export parent"))?;
    well_formed(
        c,
        require_sha(&seen.gate_a_receipt_sha256, "Gate A receipt"),
    )?;
    if seen.parent_commit != pins.attempt.baseline.accepted_commit {
        return Err(refusal(
            c,
            A11RefusalKind::PinMismatch,
            "export parent is not the admitted baseline",
        ));
    }
    let subject_digest = seen.export.subject_digest();
    Ok(CheckedA11Export {
        parent_commit: seen.parent_commit,
        export: seen.export,
        gate_a_receipt_sha256: seen.gate_a_receipt_sha256,
        subject_digest,
    })
}

fn check_gate_b(
    pins: &ControlledA11Pins,
    export: &CheckedA11Export,
    seen: GateBObservation,
) -> Checked<CheckedGateB> {
    let c = A11Component::GateB;
    same_attempt(c, &pins.attempt, &seen.attempt)?;
    well_formed(c, require_sha(&seen.result_sha256, "Gate B result"))?;
    if seen.producer != pins.gate_b_producer {
        return Err(refusal(
            c,
            A11RefusalKind::PinMismatch,
            "Gate B producer differs from the pin",
        ));
    }
    if seen.export != export.export || seen.gate_a_receipt_sha256 != export.gate_a_receipt_sha256 {
        return Err(refusal(
            c,
            A11RefusalKind::Stale,
            "Gate B is not bound to the checked export and Gate A",
        ));
    }
    let pin = &pins.harness;
    let harness = &seen.harness;
    if harness.freeze_manifest_sha256 != pin.freeze_manifest_sha256
        || harness.freeze_entries_sha256 != pin.freeze_entries_sha256
        || harness.freeze_entry_count != pin.freeze_entry_count
        || harness.harness_version != pin.harness_version
        || harness.cases_sha256 != pin.cases_sha256
    {
        return Err(refusal(
            c,
            A11RefusalKind::PinMismatch,
            "Gate B harness, cases or version differ from the pin",
        ));
    }
    match seen.verdict {
        GateBVerdict::Passed => {}
        GateBVerdict::Failed => {
            return Err(refusal(c, A11RefusalKind::Failed, "Gate B verdict failed"));
        }
        GateBVerdict::Unknown => {
            return Err(refusal(
                c,
                A11RefusalKind::Unresolved,
                "Gate B terminal verdict unknown",
            ));
        }
    }
    if seen.cases_executed != pin.case_count || seen.cases_passed != pin.case_count {
        return Err(refusal(
            c,
            A11RefusalKind::Incomplete,
            "Gate B did not execute and pass every pinned case",
        ));
    }
    Ok(CheckedGateB {
        producer: seen.producer,
        cases_passed: seen.cases_passed,
        result_sha256: seen.result_sha256,
    })
}

fn check_d7(pins: &ControlledA11Pins, seen: D7Observation) -> Checked<CheckedD7> {
    let c = A11Component::D7;
    same_attempt(c, &pins.attempt, &seen.attempt)?;
    well_formed(c, require_sha(&seen.actor_sha256, "D7 actor"))?;
    well_formed(c, require_sha(&seen.readback_sha256, "D7 readback"))?;
    if seen.observer != pins.d7_observer {
        return Err(refusal(
            c,
            A11RefusalKind::PinMismatch,
            "D7 observer differs from the separately pinned observer",
        ));
    }
    if seen.actor_sha256 != pins.d7_actor_sha256 {
        return Err(refusal(
            c,
            A11RefusalKind::PinMismatch,
            "D7 observed a different effective actor",
        ));
    }
    if seen.confinement_policy_sha256 != pins.d7_confinement_policy_sha256 {
        return Err(refusal(
            c,
            A11RefusalKind::PinMismatch,
            "D7 confinement policy differs from the pin",
        ));
    }
    match seen.status {
        D7Status::Confined => {}
        D7Status::Violated => {
            return Err(refusal(
                c,
                A11RefusalKind::Failed,
                "D7 confinement violated",
            ));
        }
        D7Status::Unestablished => {
            return Err(refusal(
                c,
                A11RefusalKind::Unresolved,
                "D7 confinement unestablished",
            ));
        }
    }
    if seen.enforcement != D7Enforcement::Effective {
        return Err(refusal(
            c,
            A11RefusalKind::Incomplete,
            "D7 confinement was not observed in effect",
        ));
    }
    Ok(CheckedD7 {
        observer: seen.observer,
        actor_sha256: seen.actor_sha256,
        confinement_policy_sha256: seen.confinement_policy_sha256,
        readback_sha256: seen.readback_sha256,
    })
}

fn check_review(
    pins: &ControlledA11Pins,
    export: &CheckedA11Export,
    seen: ReviewObservation,
) -> Checked<CheckedA11Review> {
    let c = A11Component::Review;
    same_attempt(c, &pins.attempt, &seen.attempt)?;
    well_formed(
        c,
        require_sha(&seen.commit_receipt_sha256, "review commit receipt"),
    )?;
    well_formed(
        c,
        require_text(&seen.review_operation_id, "review operation"),
    )?;
    well_formed(
        c,
        require_text(&seen.native_verdict, "review native verdict"),
    )?;
    if seen.subject_digest != export.subject_digest {
        return Err(refusal(
            c,
            A11RefusalKind::Stale,
            "review subject is not the checked export",
        ));
    }
    match seen.outcome {
        InitialOutcomeKind::Reported => {}
        InitialOutcomeKind::EvidenceUnestablished => {
            return Err(refusal(
                c,
                A11RefusalKind::Unresolved,
                "review evidence unestablished",
            ));
        }
        InitialOutcomeKind::AwaitingBuilder => {
            return Err(refusal(
                c,
                A11RefusalKind::Incomplete,
                "review outcome awaits builder",
            ));
        }
    }
    Ok(CheckedA11Review {
        subject_digest: seen.subject_digest,
        committed_revision: seen.committed_revision,
        commit_receipt_sha256: seen.commit_receipt_sha256,
        review_operation_id: seen.review_operation_id,
        native_verdict: seen.native_verdict,
    })
}

/// Read every owner port once and join the checked readbacks. The export is
/// checked first because Gate B and the review bind it; neither of those
/// siblings receives the other's result. D7 binds the attempt alone.
pub(crate) fn verify_decision_package(
    pins: &ControlledA11Pins,
    readers: &A11Readers<'_>,
) -> std::result::Result<A11DecisionPackage, A11Refusal> {
    let mut refusals = Vec::new();
    let attempt = &pins.attempt;
    let export = observed(A11Component::Export, readers.export.read_export(attempt))
        .and_then(|seen| check_export(pins, seen))
        .map_err(|r| refusals.push(r))
        .ok();
    let d7 = observed(A11Component::D7, readers.d7.read_d7(attempt))
        .and_then(|seen| check_d7(pins, seen))
        .map_err(|r| refusals.push(r))
        .ok();
    let (gate_b, review) = match &export {
        Some(export) => (
            observed(
                A11Component::GateB,
                readers.gate_b.read_gate_b(attempt, &export.export),
            )
            .and_then(|seen| check_gate_b(pins, export, seen))
            .map_err(|r| refusals.push(r))
            .ok(),
            observed(
                A11Component::Review,
                readers.review.read_review(attempt, &export.subject_digest),
            )
            .and_then(|seen| check_review(pins, export, seen))
            .map_err(|r| refusals.push(r))
            .ok(),
        ),
        None => (None, None),
    };
    let (Some(export), Some(gate_b), Some(d7), Some(review)) = (export, gate_b, d7, review) else {
        return Err(A11Refusal { refusals });
    };
    let package_error = |e: CampaignError| {
        refusal(
            A11Component::Package,
            A11RefusalKind::Malformed,
            &e.to_string(),
        )
    };
    let digests = (|| -> Result<(String, String)> {
        let pins_sha256 = pins.digest()?;
        let package_sha256 = campaign_digest(&json!({
            "schema": PACKAGE_SCHEMA,
            "pinsSha256": pins_sha256,
            "attempt": to_value(attempt)?,
            "export": to_value(&export)?,
            "gateB": to_value(&gate_b)?,
            "d7": to_value(&d7)?,
            "review": to_value(&review)?,
        }))?;
        Ok((pins_sha256, package_sha256))
    })();
    let (pins_sha256, package_sha256) = digests.map_err(|e| A11Refusal {
        refusals: vec![package_error(e)],
    })?;
    Ok(A11DecisionPackage {
        pins_sha256,
        attempt: attempt.clone(),
        export,
        gate_b,
        d7,
        review,
        package_sha256,
    })
}

/// Re-read every owner port at the decision boundary. The package stays usable
/// only while each readback, and therefore the package digest, is unchanged.
pub(crate) fn recheck_decision_package(
    pins: &ControlledA11Pins,
    readers: &A11Readers<'_>,
    package: &A11DecisionPackage,
) -> std::result::Result<(), A11Refusal> {
    let current = verify_decision_package(pins, readers)?;
    if current.package_sha256 != package.package_sha256 {
        return Err(A11Refusal {
            refusals: vec![refusal(
                A11Component::Package,
                A11RefusalKind::Stale,
                "owner readbacks changed since the package was checked",
            )],
        });
    }
    Ok(())
}
