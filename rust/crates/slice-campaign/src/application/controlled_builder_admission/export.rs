//! The Campaign owner, not the builder or request, selects one export. The
//! private artifact store is selected at protected startup. A detached Git
//! object alone never counts as a selected subject.
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags, open, openat};
use serde::Deserialize;
use serde_json::Value;

use super::{
    AttemptHistory, ControlledAttemptKey, ControlledSelectionOwner, Stage, acknowledge,
    attempt_digest, history, selection,
};
use crate::codec::raw_sha256;
use crate::subject_binding::{
    CheckedControlledExport, ControlledExportPins, GateACustody, GateACustodyRead, check_gate_a,
    materialize_controlled_export, read_export_ref, retain_export, stage_checked_export,
    stage_review_checkout, verify_controlled_export,
};
use crate::{CampaignError, Result, require_sha};

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::DIRECTORY);
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);
const RESULT_LIMIT: u64 = 16 * 1024 * 1024;
const LOG_LIMIT: u64 = 8 * 1024 * 1024;

#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
mod gate_b;
#[cfg(test)]
mod replay_tests;
#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub use gate_b::{HostedGateBDisposition, HostedGateBDispositionFor, HostedGateBHarness, HostedGateBPhase, HostedGateBRunCapture, HostedGateBRunMembers};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    root: PathBuf,
    root_device: u64,
    root_inode: u64,
    cargo_policy_sha256: String,
    // Opaque Host plan, covered by the same exact protected config bytes.
    hosted_gate_a: Option<String>,
    hosted_gate_b: Option<String>,
}

#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
impl Selection {
    pub(super) fn check_direct_scope(&self, scope: super::direct_runc::DeploymentScope) -> Result<()> {
        if scope == super::direct_runc::DeploymentScope::A11h
            && self.root.as_os_str() != "/var/lib/work-engine/a11h-export"
        {
            return Err(invalid("export root crosses A11h deployment scope"));
        }
        Ok(())
    }
}

pub(super) struct Source {
    selected: Selection,
    dir: File,
    uid: u32,
}

fn invalid(reason: impl std::fmt::Display) -> CampaignError {
    CampaignError::Subject(format!("controlled export custody: {reason}"))
}

impl Source {
    pub(super) fn open(selected: Selection) -> Result<Self> {
        require_sha(&selected.cargo_policy_sha256, "protected Cargo policy")?;
        for (gate, document) in [
            ("A", &selected.hosted_gate_a),
            ("B", &selected.hosted_gate_b),
        ] {
            if document
                .as_ref()
                .is_some_and(|doc| !(1..=64 * 1024).contains(&doc.len()))
            {
                return Err(invalid(format!(
                    "hosted Gate {gate} document is empty or oversized"
                )));
            }
        }
        let uid = rustix::process::geteuid().as_raw();
        let dir = open_anchored(&selected.root, uid)?;
        let result = Self { selected, dir, uid };
        result.check_root()?;
        Ok(result)
    }

    fn check_root(&self) -> Result<()> {
        let pinned = (self.selected.root_device, self.selected.root_inode);
        for dir in [&self.dir, &open_anchored(&self.selected.root, self.uid)?] {
            let m = dir.metadata().map_err(invalid)?;
            if (m.dev(), m.ino()) != pinned {
                return Err(invalid("selected artifact root changed"));
            }
        }
        Ok(())
    }

    fn attempt(&self, key: &ControlledAttemptKey) -> Result<(ControlledExportPins, AttemptFiles)> {
        key.validate()?;
        self.check_root()?;
        let path = self.selected.root.join(&key.attempt_id);
        let dir = File::from(
            openat(&self.dir, key.attempt_id.as_str(), DIR, Mode::empty()).map_err(invalid)?,
        );
        let meta = dir.metadata().map_err(invalid)?;
        let visible = fs::symlink_metadata(&path).map_err(invalid)?;
        if meta.uid() != self.uid
            || meta.mode() & 0o7077 != 0
            || !visible.is_dir()
            || (visible.dev(), visible.ino()) != (meta.dev(), meta.ino())
        {
            return Err(invalid("attempt directory not private and anchored"));
        }
        let repository = path.join("objects.git");
        check_bare(&repository, self.uid, meta.dev())?;
        Ok((
            ControlledExportPins {
                repository,
                attempt: key.clone(),
                cargo_policy_sha256: self.selected.cargo_policy_sha256.clone(),
            },
            AttemptFiles {
                dir,
                uid: self.uid,
                key: key.clone(),
            },
        ))
    }
}

fn open_anchored(path: &Path, uid: u32) -> Result<File> {
    let cur = open_protected_ancestry(path, uid)?;
    let m = cur.metadata().map_err(invalid)?;
    if m.uid() != uid || m.mode() & 0o7077 != 0 {
        return Err(invalid("artifact root is not private"));
    }
    Ok(cur)
}

fn open_protected_ancestry(path: &Path, uid: u32) -> Result<File> {
    if !path.is_absolute()
        || path.components().collect::<PathBuf>() != path
        || path == Path::new("/")
    {
        return Err(invalid(
            "artifact root is not a canonical absolute directory",
        ));
    }
    let mut cur = File::from(open("/", DIR, Mode::empty()).map_err(invalid)?);
    for component in path.components().skip(1) {
        cur = File::from(openat(&cur, component.as_os_str(), DIR, Mode::empty()).map_err(invalid)?);
        let m = cur.metadata().map_err(invalid)?;
        if (m.uid() != uid && m.uid() != 0) || m.mode() & 0o7022 != 0 {
            return Err(invalid("artifact ancestry is not protected"));
        }
    }
    Ok(cur)
}

fn check_bare(root: &Path, uid: u32, device: u64) -> Result<()> {
    let mut dirs = vec![root.to_path_buf()];
    let mut count = 0_usize;
    while let Some(dir) = dirs.pop() {
        let m = fs::symlink_metadata(&dir).map_err(invalid)?;
        if !m.is_dir() || m.uid() != uid || m.mode() & 0o7022 != 0 || m.dev() != device {
            return Err(invalid("Git directory is not in private owner custody"));
        }
        for e in fs::read_dir(dir).map_err(invalid)? {
            let path = e.map_err(invalid)?.path();
            let m = fs::symlink_metadata(&path).map_err(invalid)?;
            count += 1;
            if count > 100_000 || m.uid() != uid || m.mode() & 0o7022 != 0 || m.dev() != device {
                return Err(invalid("Git object custody topology differs"));
            }
            if m.is_dir() {
                dirs.push(path);
            } else if !m.is_file() || m.nlink() != 1 {
                return Err(invalid("Git custody has external file or link"));
            }
        }
    }
    for bad in [
        ".git",
        "commondir",
        "objects/info/alternates",
        "objects/info/http-alternates",
        "shallow",
        "info/grafts",
        "config.worktree",
    ] {
        match fs::symlink_metadata(root.join(bad)) {
            Ok(_) => return Err(invalid("Git custody may delegate to another object store")),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(invalid(e)),
        }
    }
    Ok(())
}

/// Single-use Host input reserved after a checked hosted retirement.
#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub struct HostedGateAInput {
    attempt: ControlledAttemptKey,
    frozen: File,
    projection: String,
    output: PathBuf,
}

#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
impl HostedGateAInput {
    pub fn into_parts(self) -> (ControlledAttemptKey, File, String, PathBuf) {
        (self.attempt, self.frozen, self.projection, self.output)
    }
}

struct AttemptFiles {
    dir: File,
    uid: u32,
    key: ControlledAttemptKey,
}

impl AttemptFiles {
    fn read(&self, name: &str, limit: u64) -> Result<Vec<u8>> {
        let file = File::from(openat(&self.dir, name, READ, Mode::empty()).map_err(invalid)?);
        let version = |m: &fs::Metadata| {
            (
                m.dev(),
                m.ino(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        };
        let before = file.metadata().map_err(invalid)?;
        if !before.is_file()
            || before.nlink() != 1
            || before.uid() != self.uid
            || before.mode() & 0o7177 != 0
            || before.len() > limit
        {
            return Err(invalid("evidence is not a bounded private owner file"));
        }
        let mut data = Vec::new();
        (&file)
            .take(limit + 1)
            .read_to_end(&mut data)
            .map_err(invalid)?;
        if data.len() as u64 != before.len()
            || version(&before) != version(&file.metadata().map_err(invalid)?)
        {
            return Err(invalid("evidence changed while being read"));
        }
        Ok(data)
    }
}

impl GateACustody for AttemptFiles {
    fn read_gate_a(&self, key: &ControlledAttemptKey) -> Result<GateACustodyRead> {
        if key != &self.key {
            return Err(invalid("Gate A read crossed exact attempt"));
        }
        let record = self.read("gate-a-result.json", RESULT_LIMIT)?;
        let intent: Value = serde_json::from_slice(&self.read("gate-a-intent.json", RESULT_LIMIT)?)
            .map_err(invalid)?;
        let parsed: Value = serde_json::from_slice(&record).map_err(invalid)?;
        let observed: Value =
            serde_json::from_slice(&self.read("gate-a-terminal.json", RESULT_LIMIT)?)
                .map_err(invalid)?;
        if serde_json::to_vec(&parsed).map_err(invalid)? != record
            || intent["attempt"] != parsed["attempt"]
            || intent["tree"] != parsed["sealed"]["tree"]
            || intent["policy_sha256"] != parsed["policy_sha256"]
            || observed["checked_gate_a_sha256"] != raw_sha256(&record)
            || observed["terminal"] != parsed["execution"]["terminal"]
            || observed["stdout_sha256"] != parsed["execution"]["stdout_sha256"]
            || observed["stderr_sha256"] != parsed["execution"]["stderr_sha256"]
            || observed["stdout_sha256"] != raw_sha256(&self.read("gate-a-stdout", LOG_LIMIT)?)
            || observed["stderr_sha256"] != raw_sha256(&self.read("gate-a-stderr", LOG_LIMIT)?)
        {
            return Err(invalid(
                "Gate A intent, terminal, result or retained streams differ",
            ));
        }
        Ok(GateACustodyRead { record })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportUse {
    Select,
    HistoricalReadback,
    ReviewPreparation,
    #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
    HostedGateBEffect,
}

impl ExportUse {
    fn permits_revoked_read(self) -> bool {
        // Existing Select reconciliation still cannot make a hosted effect
        // through the direct administration fence after revocation.
        matches!(self, Self::HistoricalReadback | Self::Select)
    }
}

impl ControlledSelectionOwner {
    /// The Host parses this separate, explicitly selected execution plan.
    /// Reading the plan neither reserves nor authorizes an attempt.
    #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
    pub fn hosted_gate_a_document(&self) -> Result<(&str, &str)> {
        let direct = self
            .direct_export
            .as_ref()
            .ok_or_else(|| invalid("no originating direct-runc owner"))?;
        direct.recheck()?;
        let source = self
            .export_source
            .as_ref()
            .ok_or_else(|| invalid("protected Gate A source unselected"))?;
        let document = source
            .selected
            .hosted_gate_a
            .as_deref()
            .ok_or_else(|| invalid("hosted Gate A execution unselected"))?;
        Ok((document, &source.selected.cargo_policy_sha256))
    }

    /// Reserve the exact hosted Gate A custody once, under the same owner
    /// fences used for export. Gate A does not extend those fences or grant
    /// export authority; a later export must re-check the full retained join.
    #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
    pub fn reserve_hosted_gate_a(&self, cargo_policy_sha256: &str) -> Result<HostedGateAInput> {
        use rustix::fs::{ResolveFlags, mkdirat, openat2};

        let _administration = self.new_export_effect_lock()?;
        let direct = self
            .direct_export
            .as_ref()
            .ok_or_else(|| invalid("no originating direct-runc owner"))?;
        let owner = self
            .inner
            .lock()
            .map_err(|_| invalid("Campaign owner gate poisoned"))?;
        let source = self
            .export_source
            .as_ref()
            .ok_or_else(|| invalid("protected Gate A source unselected"))?;
        source.check_root()?;
        if source.selected.hosted_gate_a.is_none() {
            return Err(invalid("hosted Gate A execution unselected"));
        }
        if cargo_policy_sha256 != source.selected.cargo_policy_sha256 {
            return Err(invalid("Gate A policy differs from protected selection"));
        }
        let selected = selection(&owner)?;
        let AttemptHistory::Committed(key) = history(&owner, &selected.approval, &selected.digest)?
        else {
            return Err(invalid("no current committed hosted attempt"));
        };
        let key_digest = attempt_digest(&key)?;
        if owner
            .store
            .read_controlled_export(&key, &key_digest)?
            .is_some()
        {
            return Err(invalid("export already selected; Gate A readback only"));
        }
        let steps = owner.store.controlled_builder_steps(&key, &key_digest)?;
        // Gate A is distinct from D7; only export needs both verdicts.
        let (projection, _) = direct.settled_candidate(&key, &key_digest, &steps)?;
        let allocation =
            File::from(open(direct.archive(&key)?, DIR, Mode::empty()).map_err(invalid)?);
        let frozen = File::from(
            openat2(
                &allocation,
                "workspace-frozen-source",
                DIR,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
            )
            .map_err(invalid)?,
        );
        let meta = frozen.metadata().map_err(invalid)?;
        if meta.uid() != source.uid || meta.mode() & 0o7777 != 0o700 {
            return Err(invalid("frozen source is not in observer custody"));
        }
        self.check_export_effect_current()?;
        mkdirat(&source.dir, key.attempt_id.as_str(), Mode::RWXU).map_err(invalid)?;
        source.dir.sync_all().map_err(invalid)?;
        source.check_root()?;
        let output = source.selected.root.join(&key.attempt_id);
        Ok(HostedGateAInput {
            attempt: key,
            frozen,
            projection,
            output,
        })
    }

    /// Read the direct-runc D7 observation from the originating protected
    /// observer and exact Campaign history. No export, Gate A or Gate B
    /// verdict is an input. Non-hosted owners do not use this reader.
    #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
    pub(crate) fn read_hosted_confinement(
        &self,
        key: &ControlledAttemptKey,
    ) -> Result<Option<super::direct_runc::HostedConfinement>> {
        let Some(direct) = self.direct_export.as_ref() else {
            return Ok(None);
        };
        if !direct.hosted_for(key)? {
            return Ok(None);
        }
        let owner = self
            .inner
            .lock()
            .map_err(|_| invalid("Campaign owner gate poisoned"))?;
        let selected = selection(&owner)?;
        match history(&owner, &selected.approval, &selected.digest)? {
            AttemptHistory::Committed(observed)
            | AttemptHistory::CommittedThenRevoked(observed)
                if &observed == key => {}
            _ => {
                return Err(invalid(
                    "D7 readback lacks the originating Campaign attempt",
                ));
            }
        }
        let key_digest = attempt_digest(key)?;
        let steps = owner.store.controlled_builder_steps(key, &key_digest)?;
        let (_, confinement) = direct.settled_candidate(key, &key_digest, &steps)?;
        confinement.map(Some)
    }

    /// Select the sole export; only the protected startup selection supplies
    /// the source, policy, attempt and object store. No effect on repeat.
    pub fn select_current_export(&self) -> Result<CheckedControlledExport> {
        self.export(ExportUse::Select)?
            .ok_or_else(|| invalid("committed attempt absent"))
    }

    /// Reconcile a confirmed or unacknowledged export. Never writes or creates
    /// a new subject from a detached object or an orphaned retention ref.
    pub fn read_current_export(&self) -> Result<Option<CheckedControlledExport>> {
        self.export(ExportUse::HistoricalReadback)
    }

    /// Preparation of a new native review may not use a revoked selection.
    /// This is an observation under the owner gate, not an issuance permit.
    pub fn read_current_export_for_review(&self) -> Result<Option<CheckedControlledExport>> {
        self.export(ExportUse::ReviewPreparation)
    }

    /// Stage the byte-exact selected export in a new private directory for a
    /// consumer's read-only mount (for the external evaluator: `candidate`).
    /// An error leaves no usable staging result; do not adopt a partial path.
    /// This does not authorize execution or issue a review/acceptance subject.
    pub fn stage_current_export(&self, dest: &Path) -> Result<CheckedControlledExport> {
        self.stage_selected_export(dest, stage_checked_export)
    }

    /// Stage the native reviewer input with local Git history and exact
    /// detached HEAD. Does not create a review job or an execution permit.
    pub fn stage_current_review_checkout(&self, dest: &Path) -> Result<CheckedControlledExport> {
        self.stage_selected_export(dest, stage_review_checkout)
    }

    fn stage_selected_export(
        &self,
        dest: &Path,
        stage: fn(&Path, &CheckedControlledExport, &Path) -> Result<()>,
    ) -> Result<CheckedControlledExport> {
        let source = self
            .export_source
            .as_ref()
            .ok_or_else(|| invalid("protected Gate A source unselected"))?;
        let parent = dest
            .parent()
            .ok_or_else(|| invalid("stage has no parent"))?;
        let _private = open_anchored(parent, source.uid)?;
        if dest.components().collect::<PathBuf>() != dest || dest.starts_with(&source.selected.root)
        {
            return Err(invalid("stage is not outside artifact custody"));
        }
        let export = self
            .read_current_export()?
            .ok_or_else(|| invalid("no durably selected export"))?;
        let (pins, _) = source.attempt(export.attempt())?;
        stage(&pins.repository, &export, dest)?;
        let current = self
            .read_current_export()?
            .ok_or_else(|| invalid("export no longer selected"))?;
        if current.attempt() != export.attempt()
            || current.commit() != export.commit()
            || current.gate_a_digest() != export.gate_a_digest()
        {
            return Err(invalid("selected export changed during staging"));
        }
        Ok(current)
    }

    /// Exercise the existing durable job-admission publication under the
    /// originating export owner's gate. Fixture policy only: no installed
    /// job or dispatch permit can be produced by this API.
    #[cfg(feature = "test-support")]
    pub fn admit_current_export_review_fixture(
        &self,
        candidate: &Path,
        policy: &crate::job_admission::JobReviewPolicy,
        policy_sha256: &str,
        request: &crate::job_admission::JobReviewRequest,
        selection_projection: &Value,
        check_frozen_rp0: impl FnOnce() -> Result<()>,
    ) -> Result<crate::job_admission::JobAdmissionEffect> {
        if !policy.fixture_scope_matches(candidate) {
            return Err(invalid("review admission is not selected fixture custody"));
        }
        self.admit_export_review(
            candidate,
            policy,
            policy_sha256,
            request,
            selection_projection,
            check_frozen_rp0,
        )
    }

    fn new_export_effect_lock(&self) -> Result<Option<File>> {
        #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
        if let Some(direct) = &self.direct_export {
            return direct.lock().map(Some);
        }
        Ok(None)
    }

    /// Downstream selection derives freshness from the retained originating
    /// owner, never from an argument, artifact or startup document.
    pub fn is_a11h_direct_origin(&self) -> bool {
        #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
        if let Some(direct) = &self.direct_export {
            return direct.scope() == super::direct_runc::DeploymentScope::A11h;
        }
        false
    }

    fn check_export_effect_current(&self) -> Result<()> {
        #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
        if let Some(direct) = &self.direct_export {
            direct.recheck()?;
        }
        Ok(())
    }

    /// Publish or reconcile the existing exact per-job admission under both
    /// owners' cuts. This is not dispatch: a re-opened pin never by itself
    /// supplies a fresh native launch permit.
    pub fn admit_current_export_review(
        &self,
        candidate: &Path,
        policy: &crate::job_admission::JobReviewPolicy,
        policy_sha256: &str,
        request: &crate::job_admission::JobReviewRequest,
        selection_projection: &Value,
        check_frozen_rp0: impl FnOnce() -> Result<()>,
    ) -> Result<crate::job_admission::JobAdmissionEffect> {
        policy.with_current_controlled_policy(self, |policy| {
            let _administration = self.new_export_effect_lock()?;
            self.admit_export_review(
                candidate,
                policy,
                policy_sha256,
                request,
                selection_projection,
                check_frozen_rp0,
            )
        })
    }

    fn admit_export_review(
        &self,
        candidate: &Path,
        policy: &crate::job_admission::JobReviewPolicy,
        policy_sha256: &str,
        request: &crate::job_admission::JobReviewRequest,
        selection_projection: &Value,
        check_frozen_rp0: impl FnOnce() -> Result<()>,
    ) -> Result<crate::job_admission::JobAdmissionEffect> {
        let mut owner = self
            .inner
            .lock()
            .map_err(|_| invalid("Campaign owner gate poisoned"))?;
        // The native caller checks the frozen boundary without re-entering
        // either owner. Rejoin the exact export and policy after this read,
        // before the first durable binding can adopt an RP0 identity.
        check_frozen_rp0()?;
        self.check_review_subject(
            &mut owner,
            candidate,
            policy,
            policy_sha256,
            request,
            selection_projection,
        )?;
        // Same guard as revoke_current, held through the existing
        // no-replace publication and readback.
        self.check_export_effect_current()?;
        policy.admit_controlled(request)
    }

    fn check_review_subject(
        &self,
        owner: &mut super::CampaignInner,
        candidate: &Path,
        policy: &crate::job_admission::JobReviewPolicy,
        policy_sha256: &str,
        request: &crate::job_admission::JobReviewRequest,
        selection_projection: &Value,
    ) -> Result<crate::subject_binding::ControlledReviewSubject> {
        if !policy.controlled_scope_matches(candidate) {
            return Err(invalid(
                "review does not use the selected policy repository",
            ));
        }
        let export = self
            .export_under_owner(ExportUse::ReviewPreparation, owner)?
            .ok_or_else(|| invalid("controlled export is not current for review"))?;
        let exact = crate::subject_binding::verify_controlled_review_subject(candidate, &export)?;
        if request.identity != export.attempt().identity
            || &request.candidate != exact.candidate()
            || request.physical_profile_digest != exact.profile_digest()
            || &policy.recheck_proposed_review_selection(request, policy_sha256)?
                != selection_projection
        {
            return Err(invalid("review differs from current export or policy"));
        }
        Ok(exact)
    }

    /// Issue through the existing review Campaign dispatch ledger. Export
    /// revocation and owner policy replacement cannot interleave with the
    /// dispatch commit. The retained native owner rechecks its exact RP0
    /// inside that cut; it must not re-enter Campaign or the policy lock.
    /// This does not launch the native provider.
    #[allow(clippy::too_many_arguments)]
    pub fn authorize_current_export_review_dispatch(
        &self,
        review: &super::Campaign,
        candidate: &Path,
        policy: &crate::job_admission::JobReviewPolicy,
        policy_sha256: &str,
        request: &crate::job_admission::JobReviewRequest,
        selection_projection: &Value,
        handle: crate::AdmissionHandle,
        operation_id: &str,
        command: crate::DispatchCommand,
        check_frozen_rp0: impl FnOnce() -> Result<()>,
    ) -> Result<crate::DispatchEffect> {
        if std::sync::Arc::ptr_eq(&self.inner, &review.inner) {
            return Err(invalid("export and review must have distinct owners"));
        }
        policy.with_current_controlled_policy(self, |policy| {
            // Lock order: installed policy, direct administration (if
            // selected), originating Campaign, review job. The direct
            // marker does not serialize on the Campaign mutex by itself.
            let _administration = self.new_export_effect_lock()?;
            let mut origin = self
                .inner
                .lock()
                .map_err(|_| invalid("Campaign owner gate poisoned"))?;
            let exact = self.check_review_subject(
                &mut origin,
                candidate,
                policy,
                policy_sha256,
                request,
                selection_projection,
            )?;
            let pin = policy.reopen(request)?;
            let mut job = review
                .inner
                .lock()
                .map_err(|_| invalid("review Campaign owner gate poisoned"))?;
            let startup = job
                .installed_authority
                .as_ref()
                .ok_or_else(|| invalid("controlled review startup not installed"))?;
            if startup.digest() != pin.digest()
                || job.config.acceptance_digest.as_deref() != Some(pin.digest())
                || job.config.repository != candidate
                || job
                    .config
                    .controlled_review
                    .as_ref()
                    .map(|subject| subject.export_receipt())
                    != Some(exact.export_receipt())
                || handle.identity != request.identity
                || command.runtime_session != request.session_id
            {
                return Err(invalid("dispatch differs from exact admitted startup"));
            }
            let state = job
                .store
                .read(&request.identity)?
                .ok_or_else(|| invalid("review Campaign state missing"))?;
            if state.candidate.as_ref() != Some(exact.candidate())
                || state.physical_profile.as_ref() != Some(exact.profile())
                || state.candidate_receipt.as_ref() != Some(exact.export_receipt())
                || state.review_selection.as_ref() != Some(selection_projection)
            {
                return Err(invalid(
                    "review Campaign not bound to exact controlled export",
                ));
            }
            // Resample eligibility at the dispatch ledger's commit edge,
            // still under all owner locks. Replays return the record only.
            job.authorize_dispatch_origin(
                handle,
                operation_id,
                command,
                crate::completion::DispatchOrigin::FreshInitial,
                || {
                    check_frozen_rp0()?;
                    // RP0 readback may take time. Rejoin the physical checkout
                    // and the export under the already-held originating owner,
                    // then resample policy/expiry at the commit edge. A
                    // pre-RP0 checkout observation cannot authorize issuance.
                    let observed = self.check_review_subject(
                        &mut origin,
                        candidate,
                        policy,
                        policy_sha256,
                        request,
                        selection_projection,
                    )?;
                    if observed.export_receipt() != exact.export_receipt() {
                        return Err(invalid("controlled export changed before dispatch"));
                    }
                    self.check_export_effect_current()
                },
            )
        })
    }

    fn export(&self, usage: ExportUse) -> Result<Option<CheckedControlledExport>> {
        let _administration = if usage == ExportUse::HistoricalReadback {
            None
        } else {
            self.new_export_effect_lock()?
        };
        let mut owner = self
            .inner
            .lock()
            .map_err(|_| invalid("Campaign owner gate poisoned"))?;
        self.export_under_owner(usage, &mut owner)
    }

    fn export_under_owner(
        &self,
        usage: ExportUse,
        owner: &mut super::CampaignInner,
    ) -> Result<Option<CheckedControlledExport>> {
        let select = usage == ExportUse::Select;
        let source = self
            .export_source
            .as_ref()
            .ok_or_else(|| invalid("protected Gate A source unselected"))?;
        let selected = selection(owner)?;
        let key = match history(owner, &selected.approval, &selected.digest)? {
            AttemptHistory::Committed(key) => key,
            AttemptHistory::CommittedThenRevoked(key) if usage.permits_revoked_read() => key,
            AttemptHistory::CommittedThenRevoked(_)
            | AttemptHistory::Absent
            | AttemptHistory::Revoked => return Ok(None),
        };
        let key_digest = attempt_digest(&key)?;
        let saved = owner.store.read_controlled_export(&key, &key_digest)?;
        if saved.is_none() && !select {
            return Ok(None);
        }
        if select && saved.is_some() {
            return Err(invalid("export already selected; readback only"));
        }
        let steps = owner.store.controlled_builder_steps(&key, &key_digest)?;
        #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
        let settled = self
            .direct_export
            .as_ref()
            .map(|direct| direct.settled_candidate(&key, &key_digest, &steps))
            .transpose()?;
        if !steps.iter().any(|s| s.stage == Stage::Held) {
            return Err(invalid("attempt has not reached checked Held"));
        }
        let (pins, artifacts) = source.attempt(&key)?;
        let reference = read_export_ref(&pins.repository)?;
        let gate = check_gate_a(&pins, &artifacts)?;
        #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
        if let Some((projection, confinement)) = settled {
            if projection != gate.source_projection_sha256() {
                return Err(invalid(
                    "Gate A source differs from independently frozen candidate",
                ));
            }
            // A source match does not establish effective confinement.
            confinement.map_err(|e| invalid(format!("hosted D7 unestablished: {e}")))?;
        }
        if let Some([gate_digest, oid, tree, patch]) = saved {
            if reference.as_deref() != Some(&oid) || gate.digest() != gate_digest {
                return Err(invalid("selected object or Gate A receipt changed"));
            }
            let checked = verify_controlled_export(&pins, gate, &oid)?;
            if checked.tree() != tree || checked.task_patch_digest() != patch {
                return Err(invalid("selected canonical export differs"));
            }
            return Ok(Some(checked));
        }
        if reference.is_some() {
            return Err(invalid(
                "retention exists without selection; outcome unresolved",
            ));
        }
        self.check_export_effect_current()?;
        let checked = materialize_controlled_export(&pins, gate)?;
        self.check_export_effect_current()?;
        retain_export(&pins.repository, checked.commit())?;
        owner
            .store
            .persist_controlled_export(&key, &key_digest, &checked, acknowledge())?;
        Ok(Some(checked))
    }
}
