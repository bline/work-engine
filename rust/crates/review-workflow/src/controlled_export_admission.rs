//! Default-off preparation of a native admission request from the Campaign's
//! one durable controlled export. Does not use the historical gate slots,
//! publish a job admission, or acquire any provider/episode authority.

use std::path::{Path, PathBuf};

use review_execution_evidence::claude::{CandidateBoundary, TrustedRp0Profile};
use serde_json::Value;
use slice_campaign::{
    contract::validate_selection,
    controlled_builder_admission::ControlledSelectionOwner,
    job_admission::{JobReviewPolicy, JobReviewPolicyDocument, JobReviewRequest},
    subject_binding::{ControlledReviewSubject, verify_controlled_review_subject},
};

use crate::{Result, refuse};

pub struct PreparedControlledReviewAdmission {
    request: JobReviewRequest,
    subject: ControlledReviewSubject,
    selection: Value,
    policy_projection_sha256: String,
    candidate_path: PathBuf,
    boundary_root: PathBuf,
    boundary_manifest_sha256: String,
}

impl PreparedControlledReviewAdmission {
    pub fn request(&self) -> &JobReviewRequest {
        &self.request
    }
    pub fn subject(&self) -> &ControlledReviewSubject {
        &self.subject
    }
    pub fn selection(&self) -> &Value {
        &self.selection
    }
    /// Identifies the complete typed proposal, not the raw installed policy
    /// digest or an admission authority.
    pub fn policy_projection_sha256(&self) -> &str {
        &self.policy_projection_sha256
    }
    pub fn boundary(&self) -> (&Path, &str) {
        (&self.boundary_root, &self.boundary_manifest_sha256)
    }
}

/// Validate proposed native admission against the actual selected export and
/// realized RP0/CBM boundary. A policy proposal is data, not a grant. An
/// installed startup consumer for this distinct input profile must re-derive
/// the same binding before admission can issue; do not feed these artifacts
/// into the historical qualified-startup input slots.
pub fn prepare_selected_export_admission(
    selection_owner: &ControlledSelectionOwner,
    policy: &JobReviewPolicyDocument,
    candidate: &Path,
    boundary_root: &Path,
    rp0: TrustedRp0Profile,
    project: &str,
    session_id: &str,
) -> Result<PreparedControlledReviewAdmission> {
    policy.validate_proposal()?;
    if policy.repository != candidate
        || session_id.trim().is_empty()
        || session_id.len() > 256
        || boundary_root.exists()
        || !boundary_root.is_absolute()
        || boundary_root.starts_with(candidate)
    {
        return Err(refuse(
            "startup",
            "controlled native review input paths or session differ",
        ));
    }
    let export = selection_owner
        .read_current_export_for_review()?
        .ok_or_else(|| {
            refuse(
                "scope",
                "no unrevoked controlled export for review preparation",
            )
        })?;
    let subject = verify_controlled_review_subject(candidate, &export)?;
    // Same native RP0/index producer used by the qualified review entry.
    let (boundary, boundary_manifest_sha256) =
        CandidateBoundary::prepare_selected(rp0, candidate, boundary_root, project, export.tree())
            .and_then(CandidateBoundary::publish_manifest)
            .map_err(|e| refuse("startup", &e.to_string()))?;
    boundary
        .verify_frozen()
        .map_err(|e| refuse("startup", &e.to_string()))?;
    let current = selection_owner
        .read_current_export_for_review()?
        .ok_or_else(|| refuse("scope", "controlled export no longer reviewable"))?;
    let selected_again = verify_controlled_review_subject(candidate, &current)?;
    if selected_again.candidate() != subject.candidate() {
        return Err(refuse(
            "scope",
            "controlled export or physical source changed during native admission preparation",
        ));
    }
    let request = request_for(
        current.attempt().identity.clone(),
        &subject,
        &boundary,
        session_id,
    );
    let selection = policy.proposed_review_selection(&request)?;
    validate_selection(&selection, &request.identity, &request.candidate)?;
    Ok(PreparedControlledReviewAdmission {
        request,
        subject,
        selection,
        policy_projection_sha256: policy.proposal_sha256()?,
        candidate_path: candidate.into(),
        boundary_root: boundary_root.into(),
        boundary_manifest_sha256,
    })
}

fn request_for(
    identity: slice_campaign::CampaignIdentity,
    subject: &ControlledReviewSubject,
    boundary: &CandidateBoundary,
    session_id: &str,
) -> JobReviewRequest {
    JobReviewRequest {
        identity,
        candidate: subject.candidate().clone(),
        physical_profile_digest: subject.profile_digest().into(),
        cbm_store_sha256: boundary.index().store_sha256().into(),
        session_id: session_id.into(),
    }
}

/// Consumer-side recheck against the live selection, exact owner-selected
/// current policy and sealed native boundary. No reindex, provider call, or
/// admission effect. This read-only recheck is not the issuance linearization
/// point; a future startup owner must bind those current facts at issuance.
pub fn recheck_selected_export_admission(
    prepared: &PreparedControlledReviewAdmission,
    selection_owner: &ControlledSelectionOwner,
    policy: &JobReviewPolicy,
    rp0: TrustedRp0Profile,
) -> Result<()> {
    let boundary = CandidateBoundary::open_frozen(
        rp0,
        &prepared.candidate_path,
        &prepared.boundary_root,
        &prepared.boundary_manifest_sha256,
    )
    .map_err(|e| refuse("startup", e.to_string()))?;
    let export = selection_owner
        .read_current_export_for_review()?
        .ok_or_else(|| refuse("scope", "controlled export no longer reviewable"))?;
    let observed = verify_controlled_review_subject(&prepared.candidate_path, &export)?;
    let request = request_for(
        export.attempt().identity.clone(),
        &observed,
        &boundary,
        &prepared.request.session_id,
    );
    if request != prepared.request
        || policy.recheck_proposed_review_selection(&request, &prepared.policy_projection_sha256)?
            != prepared.selection
    {
        return Err(refuse(
            "scope",
            "selected export, native boundary or review selection differs from preparation",
        ));
    }
    Ok(())
}

/// Offline exercise of the existing job-admission publication path, after the
/// exact RP0 boundary readback. The originating Campaign rechecks again under
/// the same owner gate as revocation and holds it until publication/readback.
/// A fixture admission is NOT a startup/dispatch permit or a provider issue.
#[cfg(feature = "test-support")]
pub fn admit_selected_export_fixture(
    prepared: &PreparedControlledReviewAdmission,
    selection_owner: &ControlledSelectionOwner,
    policy: &JobReviewPolicy,
    rp0: TrustedRp0Profile,
) -> Result<slice_campaign::job_admission::JobAdmissionEffect> {
    recheck_selected_export_admission(prepared, selection_owner, policy, rp0)?;
    Ok(selection_owner.admit_current_export_review_fixture(
        &prepared.candidate_path,
        policy,
        &prepared.policy_projection_sha256,
        &prepared.request,
        &prepared.selection,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use slice_campaign::job_admission::JobStartupAuthority;

    #[test]
    fn projection_fences_execution_and_startup_terms_not_in_the_claim_selection() {
        // Exercise equality over typed proposal terms, not policy installation.
        let original = JobReviewPolicyDocument {
            schema_version: 1,
            policy_id: "fixture".into(),
            revision: "fixed".into(),
            active: true,
            expires_at_millis: u64::MAX,
            admitted_uid: 42,
            repository: "/fixture/export".into(),
            jobs_root: "/fixture/jobs".into(),
            execution_template: serde_json::json!({"requestedModel":"test-only"}),
            review_selection_template: serde_json::json!({"fixed": true}),
            startup_authority: JobStartupAuthority {
                claims_source_sha256: "1".repeat(64),
                claims_configuration_sha256: "2".repeat(64),
                completion_consumer: "fixture-reader".into(),
            },
        };
        let pin = original.proposal_sha256().unwrap();
        assert_eq!(original.clone().proposal_sha256().unwrap(), pin);
        let mut replaced_model = original.clone();
        replaced_model.execution_template["requestedModel"] = "other".into();
        let mut replaced_claims_source = original.clone();
        replaced_claims_source
            .startup_authority
            .claims_source_sha256 = "3".repeat(64);
        let mut replaced_jobs_root = original.clone();
        replaced_jobs_root.jobs_root = "/fixture/other-jobs".into();
        for changed in [replaced_model, replaced_claims_source, replaced_jobs_root] {
            assert_eq!(
                changed.review_selection_template,
                original.review_selection_template
            );
            assert_ne!(pin, changed.proposal_sha256().unwrap());
        }
    }
}
