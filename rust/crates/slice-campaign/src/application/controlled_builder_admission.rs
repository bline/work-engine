//! A11 controlled Builder admission at the Campaign owner.
//!
//! One owner-pinned approval admits at most one Builder attempt per Campaign
//! root until an independent retirement exists. [`open_protected_selected_owner`] starts the live
//! pre-build owner; [`Campaign::commit_controlled_builder`] decides under that
//! owner's gate against its current head, the current protected selection, the
//! owner clock sampled under the gate, revocation, consumption and root
//! exclusion, and must precede every Server or Host effect. A refusal decided
//! there reads and writes no storage. The result is a checked, non-copyable
//! capability; keys, history and receipts are data. The closed path is not
//! dispatched by the installed Server.
use serde::Deserialize;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs::File, path::Path};

use super::{Campaign, CampaignInner, prebuild};
use crate::codec::{campaign_digest, raw_sha256};
use crate::contract::{Baseline, CampaignIdentity, CampaignRef, CampaignRevision};
use crate::store::controlled_builder_admission::classify;
use crate::{CampaignError, Result, TrustedConfig, require_sha, require_text};

#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub mod direct_runc;
mod execution;
mod export;
#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub use export::{HostedGateAInput, HostedGateBDisposition, HostedGateBDispositionFor, HostedGateBHarness, HostedGateBPhase, HostedGateBRunCapture, HostedGateBRunMembers};
mod startup;
mod terminal;
pub use execution::{ExecutionError, ExecutionProgress, ScopedExecution, Stage, Step};
pub(super) use terminal::TerminalReader;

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

/// Legacy fixture injection for the storage/refusal tests only.
#[cfg(test)]
#[derive(Clone, Copy)]
struct OwnerPins<'a> {
    pub prebuild_selected_sha256: Option<&'a str>,
    pub prebuild_document: &'a [u8],
    pub approval_selected_sha256: Option<&'a str>,
    pub approval_document: &'a [u8],
}

pub use slice_campaign_identity::ControlledAttemptKey;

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
pub struct CommittedBuilderAttempt {
    owner: Arc<Mutex<CampaignInner>>,
    key: ControlledAttemptKey,
    key_digest: String,
    protected_selection: bool,
}

impl std::fmt::Debug for CommittedBuilderAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommittedBuilderAttempt")
            .field("attempt_id", &self.key.attempt_id)
            .finish_non_exhaustive()
    }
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

    /// A real Host must refuse an inert owner's committed attempt even when
    /// its public key matches. This provenance cannot be set from the key.
    pub fn has_protected_selection(&self) -> bool {
        self.protected_selection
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

/// Decode bounded protected selection bytes. Digest alone is never authority.
fn parse_approval(bytes: &[u8]) -> Result<(Approval, String)> {
    if bytes.len() > APPROVAL_LIMIT {
        return Err(CampaignError::Contract(
            "approval document exceeds bound".into(),
        ));
    }
    let digest = raw_sha256(bytes);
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
    Ok((approval, digest))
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
    key.validate()?;
    let digest = attempt_digest(&key)?;
    Ok((key, digest))
}

pub(crate) fn attempt_digest(key: &ControlledAttemptKey) -> Result<String> {
    let value = serde_json::to_value(key).map_err(|e| CampaignError::Integrity(e.to_string()))?;
    campaign_digest(&value)
}

/// The live owner's pre-build selection must still be the current protected
/// selection: the pinned document is the one this writer was started with.
#[cfg(test)]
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
#[cfg(test)]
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
#[cfg(test)]
fn open_owner(
    prebuild_selected_sha256: Option<&str>,
    prebuild_document: &[u8],
) -> Result<Campaign> {
    let config = prebuild::config(prebuild_selected_sha256, prebuild_document)?;
    start_owner(config)
}

fn start_owner(config: TrustedConfig) -> Result<Campaign> {
    let campaign = Campaign::open(config)?;
    {
        let mut owner = campaign.owner()?;
        let identity = owner.config.identity.clone();
        owner.store.hydrate_controlled_builder(&identity)?;
    }
    Ok(campaign)
}

pub(super) struct Selection {
    approval: Approval,
    digest: String,
}

/// The protected composition's administration handle. Entry dispatch borrows
/// only the Campaign; it cannot replace, resolve, or revoke its selection.
pub struct ControlledSelectionOwner {
    inner: Arc<Mutex<CampaignInner>>,
    export_source: Option<export::Source>,
    #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
    direct_export: Option<direct_runc::ExportAuthority>,
}

impl ControlledSelectionOwner {
    pub(crate) fn owns(&self, campaign: &Campaign) -> bool {
        Arc::ptr_eq(&self.inner, &campaign.inner)
    }
}

/// Inert composition only. Commit results from this owner can exercise the
/// ledger and fake Host but are rejected by the real Pi Host.
#[cfg(any(test, feature = "offline-qualification-fixture"))]
pub fn open_selected_owner(
    prebuild_selected_sha256: &str,
    prebuild_document: &[u8],
    protected_approval: Option<&[u8]>,
) -> Result<(Campaign, ControlledSelectionOwner)> {
    open_selected(
        prebuild_selected_sha256,
        prebuild_document,
        protected_approval,
        false,
    )
}

/// Start the existing exclusive writer from the currently retained protected
/// service config. The digest is an assertion of the Server's startup read,
/// not an approval or authority to choose a different document. Changing the
/// selection requires handing over the writer; revocation uses its live gate.
pub fn open_protected_selected_owner(
    config_path: &Path,
    retained_config: &File,
    startup_sha256: &str,
) -> Result<(Campaign, ControlledSelectionOwner)> {
    let selected = startup::read(config_path, retained_config, startup_sha256)?;
    let export_source = selected
        .export_source
        .map(export::Source::open)
        .transpose()?;
    let (campaign, mut owner) = open_selected(
        &selected.prebuild_sha256,
        selected.prebuild_document.as_bytes(),
        selected.current_approval.as_deref().map(str::as_bytes),
        true,
    )?;
    owner.export_source = export_source;
    Ok((campaign, owner))
}

fn open_selected(
    prebuild_selected_sha256: &str,
    prebuild_document: &[u8],
    protected_approval: Option<&[u8]>,
    reconcile: bool,
) -> Result<(Campaign, ControlledSelectionOwner)> {
    let config = prebuild::config(Some(prebuild_selected_sha256), prebuild_document)?;
    let selected = protected_approval
        .map(|bytes| {
            let (approval, digest) = parse_approval(bytes)?;
            crossed(&approval, &config)?;
            Ok::<_, CampaignError>(Selection { approval, digest })
        })
        .transpose()?;
    let reader = match (&selected, reconcile) {
        (Some(s), true) => Some(TerminalReader::open(&s.approval.host_selection_sha256)?),
        _ => None,
    };
    let campaign = start_owner(config)?;
    {
        let mut owner = campaign.owner()?;
        if selected
            .as_ref()
            .is_some_and(|s| s.approval.root_id != owner.store.root_id)
        {
            return Err(CampaignError::Conflict(
                "selected approval root differs".into(),
            ));
        }
        owner.controlled_selection = selected;
        owner.controlled_terminal = reader;
    }
    let selection_owner = ControlledSelectionOwner {
        inner: Arc::clone(&campaign.inner),
        export_source: None,
        #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
        direct_export: None,
    };
    Ok((campaign, selection_owner))
}

fn selection(owner: &CampaignInner) -> Result<&Selection> {
    owner.controlled_selection.as_ref().ok_or_else(|| {
        CampaignError::Unsupported("controlled Builder admission is not configured".into())
    })
}

impl ControlledSelectionOwner {
    /// Revocation and consumption use the same live owner gate. After a
    /// confirmed commit, revocation does not undo covered execution.
    pub fn revoke_current(&self) -> Result<AttemptHistory> {
        let mut owner = self
            .inner
            .lock()
            .map_err(|_| CampaignError::Integrity("campaign owner gate poisoned".into()))?;
        let selected = selection(&owner)?;
        let (id, digest) = (
            selected.approval.approval_id.clone(),
            selected.digest.clone(),
        );
        let now = owner_now_ms()?;
        owner.store.revoke_controlled_builder(&id, &digest, now)?;
        let selected = selection(&owner)?;
        history(&owner, &selected.approval, &selected.digest)
    }

    /// Read independent durable history; never supplies an execution handle.
    pub fn reconcile_current(&self) -> Result<AttemptHistory> {
        let owner = self
            .inner
            .lock()
            .map_err(|_| CampaignError::Integrity("campaign owner gate poisoned".into()))?;
        let selected = selection(&owner)?;
        history(&owner, &selected.approval, &selected.digest)
    }

    /// Read back the ordered execution evidence for the exact current approval.
    /// A persisted mark with a lost acknowledgement is visible here but never
    /// supplies a new writer or permission to issue the marked effect.
    pub fn reconcile_current_execution(&self) -> Result<Option<ExecutionProgress>> {
        let owner = self
            .inner
            .lock()
            .map_err(|_| CampaignError::Integrity("campaign owner gate poisoned".into()))?;
        let selected = selection(&owner)?;
        let key = match history(&owner, &selected.approval, &selected.digest)? {
            AttemptHistory::Committed(key) | AttemptHistory::CommittedThenRevoked(key) => key,
            AttemptHistory::Absent | AttemptHistory::Revoked => return Ok(None),
        };
        let key_digest = attempt_digest(&key)?;
        let stages = owner.store.controlled_builder_steps(&key, &key_digest)?;
        Ok(Some(ExecutionProgress { key, stages }))
    }
}

fn commit_checked(
    live: &Arc<Mutex<CampaignInner>>,
    owner: &mut CampaignInner,
    key: ControlledAttemptKey,
    key_digest: String,
    verify_preflight: impl FnOnce(&ControlledAttemptKey) -> Result<()>,
) -> std::result::Result<CommittedBuilderAttempt, AdmissionError> {
    owner
        .store
        .controlled_builder
        .decide(&key, owner_now_ms()?)?;
    // This is a veto, not a selector. It must be a bounded in-memory
    // comparison and must not call back into the Campaign owner.
    verify_preflight(&key)?;
    let now = owner_now_ms()?;
    owner.store.controlled_builder.decide(&key, now)?;
    let outcome = owner
        .store
        .commit_controlled_builder(&key, &key_digest, now, acknowledge())?;
    match outcome {
        CommitOutcome::Confirmed => Ok(CommittedBuilderAttempt {
            owner: Arc::clone(live),
            key,
            key_digest,
            protected_selection: owner.controlled_terminal.is_some(),
        }),
        CommitOutcome::Unknown(reason) => Err(AdmissionError::OutcomeUnknown {
            attempt_id: key.attempt_id,
            reason,
        }),
    }
}

impl Campaign {
    /// Select and consume exclusively from the protected current owner state.
    /// The entry may assert an expected head; it cannot supply approval, job,
    /// Host or task identity. Typed Host preflight can only veto this key.
    pub fn commit_controlled_builder(
        &self,
        expected: &CampaignRef,
        verify_preflight: impl FnOnce(&ControlledAttemptKey) -> Result<()>,
    ) -> std::result::Result<CommittedBuilderAttempt, AdmissionError> {
        #[cfg(test)]
        tests::before_owner_gate();
        let mut owner = self.owner()?;
        let selected = selection(&owner)?;
        if expected.root_id != selected.approval.root_id
            || expected.identity != selected.approval.identity
        {
            return Err(CampaignError::Conflict(
                "expected campaign is outside the owner approval".into(),
            )
            .into());
        }
        let (key, digest) = key_for(
            &selected.approval,
            &selected.digest,
            expected.revision.clone(),
        )?;
        commit_checked(&self.inner, &mut owner, key, digest, verify_preflight)
    }
}

#[cfg(test)]
fn approval(pins: &OwnerPins<'_>) -> Result<(Approval, String)> {
    let selected = pins.approval_selected_sha256.ok_or_else(|| {
        CampaignError::Unsupported("controlled Builder admission is not configured".into())
    })?;
    if pins.approval_document.len() > APPROVAL_LIMIT
        || raw_sha256(pins.approval_document) != selected
    {
        return Err(CampaignError::Contract(
            "approval document differs from the current owner approval".into(),
        ));
    }
    parse_approval(pins.approval_document)
}

#[cfg(test)]
impl Campaign {
    /// Durably commit the one attempt this approval admits at this live owner.
    /// The owner gate serializes the decision with every Campaign write. Under
    /// it the owner clock is sampled and the live view decides currentness,
    /// expiry, revocation, consumption and root exclusion; a refusal there
    /// touches no storage. Only a confirmed exact readback mints the attempt.
    /// `expected` must equal the owner's current head; it is not authority.
    fn fixture_commit(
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
        owned_approval(&owner, &pins, &approval)?;
        let (key, digest) = key_for(&approval, &approval_sha256, expected.revision.clone())?;
        commit_checked(&self.inner, &mut owner, key, digest, |_| Ok(()))
    }

    /// Record the owner's revocation of this approval at this live owner and
    /// report the resulting durable history. A revocation after commit leaves
    /// the committed attempt and its exclusion in force.
    fn fixture_revoke(&self, pins: OwnerPins<'_>) -> Result<AttemptHistory> {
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
    fn fixture_reconcile(&self, pins: OwnerPins<'_>) -> Result<AttemptHistory> {
        let (approval, approval_sha256) = approval(&pins)?;
        let owner = self.owner()?;
        owned_approval(&owner, &pins, &approval)?;
        history(&owner, &approval, &approval_sha256)
    }
}

#[cfg(test)]
mod tests;
