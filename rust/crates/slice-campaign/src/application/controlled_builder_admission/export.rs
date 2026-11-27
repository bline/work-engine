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

#[cfg(test)]
mod replay_tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    root: PathBuf,
    root_device: u64,
    root_inode: u64,
    cargo_policy_sha256: String,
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
    let m = cur.metadata().map_err(invalid)?;
    if m.uid() != uid || m.mode() & 0o7077 != 0 {
        return Err(invalid("artifact root is not private"));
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
}

impl ControlledSelectionOwner {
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
    ) -> Result<crate::job_admission::JobAdmissionEffect> {
        if !policy.fixture_scope_matches(candidate) {
            return Err(invalid("review admission is not selected fixture custody"));
        }
        let mut owner = self
            .inner
            .lock()
            .map_err(|_| invalid("Campaign owner gate poisoned"))?;
        let export = self
            .export_under_owner(ExportUse::ReviewPreparation, &mut owner)?
            .ok_or_else(|| invalid("controlled export is not current for fixture admission"))?;
        let exact = crate::subject_binding::verify_controlled_review_subject(candidate, &export)?;
        if request.identity != export.attempt().identity
            || &request.candidate != exact.candidate()
            || request.physical_profile_digest != exact.profile_digest()
            || &policy.recheck_proposed_review_selection(request, policy_sha256)?
                != selection_projection
        {
            return Err(invalid(
                "fixture admission differs from current export or policy",
            ));
        }
        // Same guard as revoke_current, held through the existing
        // no-replace publication and readback. No caller callback runs here.
        let effect = policy.admit(request);
        drop(owner);
        effect
    }

    fn export(&self, usage: ExportUse) -> Result<Option<CheckedControlledExport>> {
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
            AttemptHistory::CommittedThenRevoked(key) if usage != ExportUse::ReviewPreparation => {
                key
            }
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
        if !owner
            .store
            .controlled_builder_steps(&key, &key_digest)?
            .iter()
            .any(|s| s.stage == Stage::Held)
        {
            return Err(invalid("attempt has not reached checked Held"));
        }
        let (pins, artifacts) = source.attempt(&key)?;
        let reference = read_export_ref(&pins.repository)?;
        let gate = check_gate_a(&pins, &artifacts)?;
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
        let checked = materialize_controlled_export(&pins, gate)?;
        retain_export(&pins.repository, checked.commit())?;
        owner
            .store
            .persist_controlled_export(&key, &key_digest, &checked, acknowledge())?;
        Ok(Some(checked))
    }
}
