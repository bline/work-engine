//! Default-off preparation and per-job admission from the Campaign's one
//! durable controlled export. Does not use the historical gate slots or
//! acquire any provider/episode authority.

use std::{path::{Path, PathBuf}, sync::Arc};

use review_execution_evidence::claude::{CandidateBoundary, TrustedRp0Profile};
use serde_json::Value;
use slice_campaign::{
    contract::validate_selection,
    controlled_builder_admission::ControlledSelectionOwner,
    job_admission::{A11H_REVIEW_ROOT, JobReviewPolicy, JobReviewPolicyDocument, JobReviewRequest},
    subject_binding::{ControlledReviewSubject, verify_controlled_review_subject},
};

use crate::{Result, refuse};

#[derive(Clone)]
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

pub(crate) fn check_selected_export_paths(
    owner: &ControlledSelectionOwner,
    candidate: &Path,
    boundary: &Path,
) -> slice_campaign::Result<()> {
    check_scoped_inputs(owner.is_a11h_direct_origin(), candidate, boundary)
}

fn check_scoped_inputs(a11h: bool, candidate: &Path, boundary: &Path) -> slice_campaign::Result<()> {
    let root = Path::new(A11H_REVIEW_ROOT);
    if a11h
        && (candidate.as_os_str() != root.join("candidate").as_os_str()
            || boundary.as_os_str() != root.join("boundary").as_os_str())
    {
        return Err(slice_campaign::CampaignError::Conflict(
            "A11h review candidate or boundary crosses deployment custody".into(),
        ));
    }
    Ok(())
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
    check_selected_export_paths(selection_owner, candidate, boundary_root)?;
    if selection_owner.is_a11h_direct_origin() {
        policy.check_a11h_paths()?;
    }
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
        &boundary_manifest_sha256,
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

/// Reconstruct preparation from an independently pinned startup and an
/// already frozen RP0. Never re-index or try to adopt a different export.
/// Readback alone cannot create a job or a dispatch permit.
pub(crate) fn reopen_frozen_export_admission(
    owner: &ControlledSelectionOwner,
    policy: &JobReviewPolicy,
    candidate: &Path,
    boundary_root: &Path,
    boundary_manifest_sha256: &str,
    rp0: TrustedRp0Profile,
    session_id: &str,
) -> Result<PreparedControlledReviewAdmission> {
    check_selected_export_paths(owner, candidate, boundary_root)?;
    let export = owner.read_current_export_for_review()?.ok_or_else(|| {
        refuse("scope", "no unrevoked controlled export for retained startup")
    })?;
    let subject = verify_controlled_review_subject(candidate, &export)?;
    let boundary = CandidateBoundary::open_frozen(
        rp0, candidate, boundary_root, boundary_manifest_sha256,
    ).map_err(|e| refuse("startup", e.to_string()))?;
    let request = request_for(
        export.attempt().identity.clone(), &subject, &boundary, boundary_manifest_sha256, session_id,
    );
    let policy_projection_sha256 = policy.controlled_proposal_sha256(owner)?;
    let selection = policy.recheck_proposed_review_selection(&request, &policy_projection_sha256)?;
    validate_selection(&selection, &request.identity, &request.candidate)?;
    Ok(PreparedControlledReviewAdmission {
        request, subject, selection, policy_projection_sha256,
        candidate_path: candidate.into(), boundary_root: boundary_root.into(),
        boundary_manifest_sha256: boundary_manifest_sha256.into(),
    })
}

fn request_for(
    identity: slice_campaign::CampaignIdentity,
    subject: &ControlledReviewSubject,
    boundary: &CandidateBoundary,
    boundary_manifest_sha256: &str,
    session_id: &str,
) -> JobReviewRequest {
    JobReviewRequest {
        identity,
        candidate: subject.candidate().clone(),
        physical_profile_digest: subject.profile_digest().into(),
        cbm_store_sha256: boundary.index().store_sha256().into(),
        controlled_rp0_manifest_sha256: Some(boundary_manifest_sha256.into()),
        session_id: session_id.into(),
    }
}

fn check_frozen_rp0(
    prepared: &PreparedControlledReviewAdmission,
    owner: &ControlledSelectionOwner,
    rp0: TrustedRp0Profile,
) -> slice_campaign::Result<()> {
    check_selected_export_paths(owner, &prepared.candidate_path, &prepared.boundary_root)?;
    let boundary = CandidateBoundary::open_frozen(
        rp0,
        &prepared.candidate_path,
        &prepared.boundary_root,
        &prepared.boundary_manifest_sha256,
    )
    .map_err(|e| slice_campaign::CampaignError::Conflict(e.to_string()))?;
    if boundary.index().store_sha256() != prepared.request.cbm_store_sha256
        || prepared.request.controlled_rp0_manifest_sha256.as_deref()
            != Some(prepared.boundary_manifest_sha256.as_str())
    {
        return Err(slice_campaign::CampaignError::Conflict(
            "controlled frozen RP0 identity differs from the prepared request".into(),
        ));
    }
    Ok(())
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
    check_selected_export_paths(selection_owner, &prepared.candidate_path, &prepared.boundary_root)?;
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
        &prepared.boundary_manifest_sha256,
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

/// Publish or reconcile the existing per-job admission, after exact RP0
/// readback. Campaign rederives the export and policy under both owners' cuts.
/// This effect is not an initial dispatch permit, and it cannot be consumed
/// as a qualified startup through the historical input slots.
pub fn admit_selected_export(
    prepared: &PreparedControlledReviewAdmission,
    selection_owner: &ControlledSelectionOwner,
    policy: &JobReviewPolicy,
    rp0: TrustedRp0Profile,
) -> Result<slice_campaign::job_admission::JobAdmissionEffect> {
    check_selected_export_paths(selection_owner, &prepared.candidate_path, &prepared.boundary_root)?;
    Ok(selection_owner.admit_current_export_review(
        &prepared.candidate_path,
        policy,
        &prepared.policy_projection_sha256,
        &prepared.request,
        &prepared.selection,
        || check_frozen_rp0(prepared, selection_owner, rp0),
    )?)
}

/// A selected controlled startup stays tied to the originating owner for
/// issuance. The descriptor/wire cannot manufacture this scope.
#[derive(Clone)]
pub(crate) struct ControlledStartupScope {
    pub(crate) prepared: PreparedControlledReviewAdmission,
    selection_owner: Arc<ControlledSelectionOwner>,
    policy: JobReviewPolicy,
    rp0: TrustedRp0Profile,
}

impl ControlledStartupScope {
    pub(crate) fn checked(
        prepared: PreparedControlledReviewAdmission,
        selection_owner: Arc<ControlledSelectionOwner>,
        policy: JobReviewPolicy,
        rp0: TrustedRp0Profile,
    ) -> Result<Self> {
        let scope = Self { prepared, selection_owner, policy, rp0 };
        scope.reopen()?;
        Ok(scope)
    }

    pub(crate) fn reopen(&self) -> Result<slice_campaign::InstalledAcceptancePin> {
        recheck_selected_export_admission(&self.prepared, &self.selection_owner, &self.policy, self.rp0.clone())?;
        Ok(self.policy.reopen(&self.prepared.request)?)
    }

    pub(crate) fn authorize_dispatch(
        &self,
        campaign: &slice_campaign::Campaign,
        handle: slice_campaign::AdmissionHandle,
        operation_id: &str,
        command: slice_campaign::DispatchCommand,
    ) -> Result<slice_campaign::DispatchEffect> {
        let p = &self.prepared;
        check_selected_export_paths(&self.selection_owner, &p.candidate_path, &p.boundary_root)?;
        Ok(self.selection_owner.authorize_current_export_review_dispatch(
            campaign, &p.candidate_path, &self.policy, &p.policy_projection_sha256,
            &p.request, &p.selection, handle, operation_id, command,
            // No Campaign or policy lock re-entry inside the commit cut.
            || check_frozen_rp0(p, &self.selection_owner, self.rp0.clone()),
        )?)
    }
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
    check_selected_export_paths(selection_owner, &prepared.candidate_path, &prepared.boundary_root)?;
    Ok(selection_owner.admit_current_export_review_fixture(
        &prepared.candidate_path,
        policy,
        &prepared.policy_projection_sha256,
        &prepared.request,
        &prepared.selection,
        || check_frozen_rp0(prepared, selection_owner, rp0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use slice_campaign::job_admission::JobStartupAuthority;

    #[test]
    fn a11h_inputs_require_exact_candidate_and_boundary_before_rp0_access() {
        let root = Path::new(A11H_REVIEW_ROOT);
        let candidate = root.join("candidate");
        let boundary = root.join("boundary");
        check_scoped_inputs(true, &candidate, &boundary).unwrap();
        let foreign = tempfile::tempdir().unwrap();
        for (repo, rp0) in [
            (candidate.clone(), foreign.path().join("absent")),
            (foreign.path().join("absent"), boundary.clone()),
            (candidate.clone(), root.join("./boundary")),
            (root.join("./candidate"), boundary.clone()),
        ] {
            assert!(matches!(
                check_scoped_inputs(true, &repo, &rp0),
                Err(slice_campaign::CampaignError::Conflict(why)) if why.contains("crosses deployment custody")
            ));
            check_scoped_inputs(false, &repo, &rp0).unwrap();
        }
    }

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
