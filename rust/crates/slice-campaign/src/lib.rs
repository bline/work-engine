//! New private-root campaign owner for one initial native implementation review.
//! References are descriptive data. Only [`Campaign`] owns a writer and can issue
//! a live admission handle. Provider entry and owner evidence stay external;
//! campaign state records their checked consequences.

mod admission;
mod application;
pub mod codec;
mod completion;
pub mod contract;
#[cfg(test)]
mod controlled_staging_fixture;
mod installed_authority;
pub mod job_admission;
pub mod publication;
mod publication_ingress;
mod publication_store;
mod recovery;
mod store;
pub mod subject_binding;

#[cfg(test)]
extern crate self as slice_campaign;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

pub use admission::{AdmissionHandle, Preparation, PreparedInitial};
#[cfg(feature = "offline-qualification-fixture")]
pub use application::offline_qualification;
pub use application::prebuild;
#[cfg(feature = "controlled-builder-admission")]
pub use application::controlled_builder_admission;
pub use application::{
    AdmitRequest, BuilderEvaluationDecision, BuilderEvaluationLocator, BuilderEvaluationPrepared,
    BuilderEvaluationProgress, BuilderEvaluationState, BuilderEvaluationView,
    CE3CampaignClaimsAdmission, Campaign, CampaignClaimsAdmission, CompletionSelection,
    DispatchedRemediation, InitialClaimsOwner, InitialCompletionLocator, InitialCompletionOwners,
    InitialCompletionPrepared, InitialCompletionProgress, InitialEpisodeReadRegistered,
    InitialJoinSelection, InitialOutcomeKind, InitialOutcomeLocator, InitialOutcomeProgress,
    InitialOutcomeState, InitialOutcomeView, InitialProgressState,
    RemediationBuilderEvaluationPrepared, RemediationCompletionPrepared,
    RemediationDispatchCommand, RemediationDispatchEffect, RemediationDispatchPermit,
    RemediationEvaluationRecord, RemediationPreparation, RemediationPrepared, RemediationProgress,
    RemediationRecovery, RemediationRequestRef, RemediationRound, RemediationSelection,
    RemediationSelectionParts, RemediationSessionRef, RemediationStageOutcome,
    RemediationSubjectRead, TrustedConfig,
};
pub use completion::{
    AppliedInitialDispatchProjection, CampaignProgress, DispatchCommand, DispatchEffect,
    DispatchPermit, DispatchRecord, DispatchedRequest, RecoveredRequest, StageIntent, StageKind,
    StageProgress,
};
pub use contract::{
    AcceptedBoundary, AdvancePhase, Baseline, CampaignRef, CampaignRevision, CandidateRef,
    Consequence, NativeReviewRequestRef, SelectionRef, Snapshot,
};
pub use installed_authority::{
    AcceptedExecutionSelection, FreshInitialEntry, HostDeploymentPin, InitialEntryBinding,
    InstalledAcceptancePin, InstalledProfileAuthority,
};
#[cfg(feature = "test-support")]
pub use installed_authority::{OfflineAcceptancePin, OfflineInitialEntry, OfflineProfileAuthority};
pub use recovery::{Effect, OperationReceipt, Reconcile, RecoveryLocator};
pub use review_episode_core::identity::Identity as ReviewEpisodeIdentity;
pub use slice_campaign_identity::{
    CampaignIdentity, ConsumptionMappingError, ExpectedAdmission, IdentityError, OutsideScope,
    ProblemScopeTerms, ScopeTerm, episode_id, episode_within_scope, expected_admission,
    expected_consumer,
};
pub use subject_binding::{
    VerifiedCandidate, VerifiedGate, verify_candidate_snapshot, verify_existing_subject,
    verify_existing_subject_dynamic,
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CampaignError {
    #[error("invalid campaign contract: {0}")]
    Contract(String),
    #[error("unsupported campaign profile: {0}")]
    Unsupported(String),
    #[error("campaign root or writer is unsafe: {0}")]
    Root(String),
    #[error("campaign revision or operation conflict: {0}")]
    Conflict(String),
    #[error("campaign subject verification failed: {0}")]
    Subject(String),
    #[error("campaign state is corrupt: {0}")]
    Integrity(String),
    #[error("campaign I/O failed before an effect: {0}")]
    Io(String),
}

pub type Result<T> = std::result::Result<T, CampaignError>;

/// A campaign identity rule's refusal is a campaign contract refusal with the same text.
impl From<slice_campaign_identity::IdentityError> for CampaignError {
    fn from(error: slice_campaign_identity::IdentityError) -> Self {
        Self::Contract(error.0)
    }
}

#[cfg(feature = "test-faults")]
pub(crate) fn fault_cut(name: &str) {
    use std::path::Path;
    use std::time::Duration;
    if std::env::var("SLICE_CAMPAIGN_FAULT_CUT").ok().as_deref() != Some(name) {
        return;
    }
    let Ok(directory) = std::env::var("SLICE_CAMPAIGN_FAULT_DIR") else {
        return;
    };
    let directory = Path::new(&directory);
    std::fs::write(directory.join(format!("{name}.ready")), b"ready\n")
        .expect("fault ready signal");
    let release = directory.join(format!("{name}.release"));
    while !release.exists() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(not(feature = "test-faults"))]
#[inline]
pub(crate) fn fault_cut(_: &str) {}

pub(crate) fn require_text(value: &str, name: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(CampaignError::Contract(format!("{name} must be nonempty")));
    }
    Ok(())
}

pub(crate) fn require_sha(value: &str, name: &str) -> Result<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(CampaignError::Contract(format!(
            "{name} must be lowercase SHA-256"
        )));
    }
    Ok(())
}
