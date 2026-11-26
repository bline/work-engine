//! A11 controlled Builder admission at the Campaign owner.
//!
//! One owner-pinned approval admits at most one Builder attempt per Campaign
//! root until an independent retirement exists. [`open_owner`] starts the live
//! pre-build owner; [`Campaign::commit_controlled_builder`] decides under that
//! owner's gate against its current head, the current protected selection, the
//! owner clock sampled under the gate, revocation, consumption and root
//! exclusion, and must precede every Server or Host effect. A refusal decided
//! there reads and writes no storage. The result is a checked, non-copyable
//! capability; keys, history and receipts are data. There is no installed
//! approval source or runtime caller in this cut.
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{Campaign, CampaignInner, prebuild};
use crate::codec::{campaign_digest, raw_sha256};
use crate::contract::{Baseline, CampaignIdentity, CampaignRef, CampaignRevision};
use crate::store::controlled_builder_admission::classify;
use crate::{CampaignError, Result, TrustedConfig, require_sha, require_text};

const APPROVAL_SCHEMA: u32 = 1;
const APPROVAL_LIMIT: usize = 16 * 1024;
const ATTEMPT_DOMAIN: &str = "a11-controlled-builder-attempt-v1";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Approval {
    schema_version: u32,
    approval_id: String,
    root_id: String,
    identity: CampaignIdentity,
    objective_sha256: String,
    baseline: Baseline,
    server_job_sha256: String,
    host_selection_sha256: String,
    task_sha256: String,
    task_byte_bound: u64,
    expires_at_unix_ms: i64,
}

/// Owner-pinned inputs. Both digests come from separately protected current
/// owner configuration, never from the submitter of either document.
#[derive(Clone, Copy)]
pub struct OwnerPins<'a> {
    pub prebuild_selected_sha256: Option<&'a str>,
    pub prebuild_document: &'a [u8],
    pub approval_selected_sha256: Option<&'a str>,
    pub approval_document: &'a [u8],
}

/// Exact pins of one admitted attempt: Campaign identity and revision current
/// at admission, root, authorized objective, admitted baseline, attempt and
/// Server operation, Server job, typed Host selection, and the opaque task
/// digest and byte bound. It never carries a task locator or task bytes.
/// Holding or serializing a key grants nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlledAttemptKey {
    pub root_id: String,
    pub identity: CampaignIdentity,
    pub revision: CampaignRevision,
    pub objective_sha256: String,
    pub baseline: Baseline,
    pub approval_id: String,
    pub approval_sha256: String,
    pub attempt_id: String,
    pub operation_id: String,
    pub server_job_sha256: String,
    pub host_selection_sha256: String,
    pub task_sha256: String,
    pub task_byte_bound: u64,
    pub expires_at_unix_ms: i64,
}

/// The confirmed result of this owner's one-shot commit. It is the only value
/// that can enter the closed Server/Host Builder entry, and moving it there
/// spends it. It has no public constructor:
///
/// ```compile_fail,E0451
/// use slice_campaign::controlled_builder_admission::{
///     CommittedBuilderAttempt, ControlledAttemptKey,
/// };
/// fn mint(key: ControlledAttemptKey) -> CommittedBuilderAttempt {
///     CommittedBuilderAttempt { key }
/// }
/// ```
///
/// It cannot be duplicated:
///
/// ```compile_fail,E0599
/// fn twice(a: slice_campaign::controlled_builder_admission::CommittedBuilderAttempt) {
///     let _ = a.clone();
/// }
/// ```
///
/// It is not a deserializable document:
///
/// ```compile_fail,E0277
/// let _ = serde_json::from_str::<
///     slice_campaign::controlled_builder_admission::CommittedBuilderAttempt,
/// >("{}");
/// ```
#[derive(Debug)]
pub struct CommittedBuilderAttempt {
    key: ControlledAttemptKey,
}

impl CommittedBuilderAttempt {
    /// The pins are readable data:
    ///
    /// ```
    /// use slice_campaign::controlled_builder_admission::CommittedBuilderAttempt;
    /// fn attempt(a: &CommittedBuilderAttempt) -> String {
    ///     a.key().attempt_id.clone()
    /// }
    /// ```
    pub fn key(&self) -> &ControlledAttemptKey {
        &self.key
    }
}

/// Store-level commit observation; only `Confirmed` yields a capability.
pub(crate) enum CommitOutcome {
    Confirmed,
    Unknown(String),
}

/// Durable history for one approval. Observation only, never a capability.
#[derive(Debug, PartialEq, Eq)]
pub enum AttemptHistory {
    Absent,
    Revoked,
    Committed(ControlledAttemptKey),
    /// Revocation recorded after commit. The committed attempt is not undone
    /// and still needs an independent terminal or abort.
    CommittedThenRevoked(ControlledAttemptKey),
}

#[derive(Debug, thiserror::Error)]
pub enum AdmissionError {
    /// Refused before commit. Refusals decided from the pinned documents, the
    /// owner clock and the live owner's view touch no Campaign storage.
    #[error(transparent)]
    Refused(#[from] CampaignError),
    /// The commit may be durable. Reconcile this attempt; never recommit it.
    #[error("controlled Builder commit outcome unknown for attempt {attempt_id}: {reason}")]
    OutcomeUnknown { attempt_id: String, reason: String },
}

fn owner_now_ms() -> Result<i64> {
    #[cfg(test)]
    if let Some(now) = tests::fixture_now() {
        return Ok(now);
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|t| i64::try_from(t.as_millis()).ok())
        .ok_or_else(|| CampaignError::Unsupported("owner clock unavailable".into()))
}

fn acknowledge() -> bool {
    #[cfg(test)]
    if tests::lose_commit_acknowledgment() {
        return false;
    }
    true
}

/// Parse the pinned approval. A missing pin refuses before any read.
fn approval(pins: &OwnerPins<'_>) -> Result<(Approval, String)> {
    let digest = pins.approval_selected_sha256.ok_or_else(|| {
        CampaignError::Unsupported("controlled Builder admission is not configured".into())
    })?;
    require_sha(digest, "independent owner approval digest")?;
    let bytes = pins.approval_document;
    if bytes.len() > APPROVAL_LIMIT || raw_sha256(bytes) != digest {
        return Err(CampaignError::Contract(
            "approval document differs from the current owner approval".into(),
        ));
    }
    let approval: Approval = serde_json::from_slice(bytes)
        .map_err(|error| CampaignError::Contract(error.to_string()))?;
    if approval.schema_version != APPROVAL_SCHEMA {
        return Err(CampaignError::Unsupported(
            "approval schema version is unsupported".into(),
        ));
    }
    require_text(&approval.approval_id, "approval id")?;
    require_text(&approval.root_id, "approval root id")?;
    approval.identity.validate()?;
    for (value, name) in [
        (&approval.objective_sha256, "approved objective digest"),
        (&approval.server_job_sha256, "Server job digest"),
        (&approval.host_selection_sha256, "Host selection digest"),
        (&approval.task_sha256, "task digest"),
    ] {
        require_sha(value, name)?;
    }
    if approval.task_byte_bound == 0 {
        return Err(CampaignError::Contract(
            "task byte bound must be positive".into(),
        ));
    }
    Ok((approval, digest.into()))
}

/// Cross-check the approval against the pinned pre-build selection.
fn crossed(approval: &Approval, config: &TrustedConfig) -> Result<()> {
    if approval.identity != config.identity
        || approval.objective_sha256 != config.accepted_boundary.sha256
        || approval.baseline != config.baseline
    {
        return Err(CampaignError::Conflict(
            "approval identity, objective or baseline differs from the pre-build selection".into(),
        ));
    }
    Ok(())
}

fn attempt_ids(root_id: &str, approval_id: &str) -> Result<(String, String)> {
    let attempt = campaign_digest(&json!([ATTEMPT_DOMAIN, root_id, approval_id]))?;
    let operation = campaign_digest(&json!([ATTEMPT_DOMAIN, "server-operation", attempt]))?;
    Ok((attempt, operation))
}

fn key_for(
    approval: &Approval,
    approval_sha256: &str,
    revision: CampaignRevision,
) -> Result<(ControlledAttemptKey, String)> {
    let (attempt_id, operation_id) = attempt_ids(&approval.root_id, &approval.approval_id)?;
    let key = ControlledAttemptKey {
        root_id: approval.root_id.clone(),
        identity: approval.identity.clone(),
        revision,
        objective_sha256: approval.objective_sha256.clone(),
        baseline: approval.baseline.clone(),
        approval_id: approval.approval_id.clone(),
        approval_sha256: approval_sha256.into(),
        attempt_id,
        operation_id,
        server_job_sha256: approval.server_job_sha256.clone(),
        host_selection_sha256: approval.host_selection_sha256.clone(),
        task_sha256: approval.task_sha256.clone(),
        task_byte_bound: approval.task_byte_bound,
        expires_at_unix_ms: approval.expires_at_unix_ms,
    };
    let value = serde_json::to_value(&key).map_err(|e| CampaignError::Integrity(e.to_string()))?;
    let digest = campaign_digest(&value)?;
    Ok((key, digest))
}

/// The live owner's pre-build selection must still be the current protected
/// selection: the pinned document is the one this writer was started with.
fn current_selection(pins: &OwnerPins<'_>, config: &TrustedConfig) -> Result<()> {
    let selected = pins.prebuild_selected_sha256.ok_or_else(|| {
        CampaignError::Unsupported("controlled pre-build selection is not configured".into())
    })?;
    if config.profile != prebuild::PROFILE
        || selected != config.digest
        || raw_sha256(pins.prebuild_document) != config.digest
    {
        return Err(CampaignError::Conflict(
            "pre-build selection differs from the live owner".into(),
        ));
    }
    Ok(())
}

/// In-memory checks shared by every operation on one approval at the live
/// owner. Reads neither files nor SQL.
fn owned_approval(owner: &CampaignInner, pins: &OwnerPins<'_>, approval: &Approval) -> Result<()> {
    current_selection(pins, &owner.config)?;
    crossed(approval, &owner.config)?;
    if owner.store.root_id != approval.root_id {
        return Err(CampaignError::Conflict("campaign root differs".into()));
    }
    Ok(())
}

fn history(
    owner: &CampaignInner,
    approval: &Approval,
    approval_sha256: &str,
) -> Result<AttemptHistory> {
    let (revoked, committed) = owner
        .store
        .controlled_builder_history(&approval.approval_id)?;
    classify(revoked, committed, |revision| {
        key_for(
            approval,
            approval_sha256,
            CampaignRevision::new(revision.into())?,
        )
    })
}

/// Start the live pre-build owner for controlled Builder admission under the
/// current protected selection. This is the authorized startup: it takes the
/// exclusive writer and hydrates its admission view from durable state once.
/// It grants nothing; every admission still needs current approval pins. The
/// returned owner must stay alive; admission never opens the store itself.
pub fn open_owner(
    prebuild_selected_sha256: Option<&str>,
    prebuild_document: &[u8],
) -> Result<Campaign> {
    let config = prebuild::config(prebuild_selected_sha256, prebuild_document)?;
    let campaign = Campaign::open(config)?;
    {
        let mut owner = campaign.owner()?;
        let identity = owner.config.identity.clone();
        owner.store.hydrate_controlled_builder(&identity)?;
    }
    Ok(campaign)
}

impl Campaign {
    /// Durably commit the one attempt this approval admits at this live owner.
    /// The owner gate serializes the decision with every Campaign write. Under
    /// it the owner clock is sampled and the live view decides currentness,
    /// expiry, revocation, consumption and root exclusion; a refusal there
    /// touches no storage. Only a confirmed exact readback mints the attempt.
    /// `expected` must equal the owner's current head; it is not authority.
    pub fn commit_controlled_builder(
        &self,
        pins: OwnerPins<'_>,
        expected: &CampaignRef,
    ) -> std::result::Result<CommittedBuilderAttempt, AdmissionError> {
        let (approval, approval_sha256) = approval(&pins)?;
        if expected.root_id != approval.root_id || expected.identity != approval.identity {
            return Err(CampaignError::Conflict(
                "expected campaign is outside the owner approval".into(),
            )
            .into());
        }
        #[cfg(test)]
        tests::before_owner_gate();
        let mut owner = self.owner()?;
        let now = owner_now_ms()?;
        owned_approval(&owner, &pins, &approval)?;
        let (key, key_digest) = key_for(&approval, &approval_sha256, expected.revision.clone())?;
        owner.store.controlled_builder.decide(&key, now)?;
        let outcome =
            owner
                .store
                .commit_controlled_builder(&key, &key_digest, now, acknowledge())?;
        match outcome {
            CommitOutcome::Confirmed => Ok(CommittedBuilderAttempt { key }),
            CommitOutcome::Unknown(reason) => Err(AdmissionError::OutcomeUnknown {
                attempt_id: key.attempt_id,
                reason,
            }),
        }
    }

    /// Record the owner's revocation of this approval at this live owner and
    /// report the resulting durable history. A revocation after commit leaves
    /// the committed attempt and its exclusion in force.
    pub fn revoke_controlled_builder(&self, pins: OwnerPins<'_>) -> Result<AttemptHistory> {
        let (approval, approval_sha256) = approval(&pins)?;
        let mut owner = self.owner()?;
        let now = owner_now_ms()?;
        owned_approval(&owner, &pins, &approval)?;
        owner
            .store
            .revoke_controlled_builder(&approval.approval_id, &approval_sha256, now)?;
        history(&owner, &approval, &approval_sha256)
    }

    /// Read this approval's durable history at this live owner. Never returns
    /// a capability and never repairs the live view.
    pub fn reconcile_controlled_builder(&self, pins: OwnerPins<'_>) -> Result<AttemptHistory> {
        let (approval, approval_sha256) = approval(&pins)?;
        let owner = self.owner()?;
        owned_approval(&owner, &pins, &approval)?;
        history(&owner, &approval, &approval_sha256)
    }
}

#[cfg(test)]
mod tests;
