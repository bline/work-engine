//! The separate private Campaign owner for the one-init direct OCI experiment.
//! No protected production Builder capability or successor writer is returned.
use super::{
    AdmissionError, AttemptHistory, Campaign, CampaignInner, ControlledAttemptKey,
    ControlledSelectionOwner, ExecutionError, ScopedExecution, Stage, Step, acknowledge,
    commit_checked, crossed, key_for, open_selected, owner_now_ms, parse_approval, selection,
    startup,
};
use crate::{CampaignError, CampaignRef, Result, prebuild};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub const BASE: &str = "/var/lib/work-engine/direct-runc";
const CONFIG: &str = "/etc/work-engine/direct-runc-experiment.json";
const APPROVAL_LOCK: &str = "authorization.lock";
const REVOKED: &str = "authorization.revoked";
const LIMIT: u64 = 1024 * 1024;
const RETIREMENT: &str = "direct-retirement.json";
mod retirement;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema: u32,
    enabled: bool,
    prebuild_sha256: String,
    prebuild_document: String,
    approval: Option<String>,
    reference: Option<CampaignRef>,
    host_document: Option<String>,
}

fn conflict(why: impl Into<String>) -> CampaignError {
    CampaignError::Conflict(why.into())
}

fn io(e: std::io::Error) -> CampaignError {
    CampaignError::Io(e.to_string())
}

fn private_file(path: &Path, limit: u64) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(
            rustix::fs::OFlags::NOFOLLOW.bits() as i32 | rustix::fs::OFlags::NONBLOCK.bits() as i32,
        )
        .open(path)
        .map_err(io)?;
    let m = f.metadata().map_err(io)?;
    if !m.is_file()
        || m.uid() != 0
        || m.nlink() != 1
        || m.mode() & 0o7177 != 0
        || !(1..=limit).contains(&m.len())
    {
        return Err(conflict(
            "direct runc file is not a private bounded root-owned regular file",
        ));
    }
    Ok(f)
}

fn check_base() -> Result<()> {
    if !rustix::process::geteuid().is_root() {
        return Err(conflict(
            "direct runc experiment requires the protected root owner",
        ));
    }
    for p in Path::new(BASE).ancestors() {
        let m = fs::symlink_metadata(p).map_err(io)?;
        if !m.is_dir()
            || m.uid() != 0
            || m.mode() & 0o022 != 0
            || (p == Path::new(BASE) && m.mode() & 0o7777 != 0o700)
        {
            return Err(conflict("direct runc experimental base is not protected"));
        }
    }
    Ok(())
}

fn config_file() -> Result<(Config, String)> {
    let path = Path::new(CONFIG);
    for parent in path.ancestors().skip(1) {
        let m = fs::symlink_metadata(parent).map_err(io)?;
        if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
            return Err(conflict(
                "direct runc configuration ancestry is not protected",
            ));
        }
    }
    let f = private_file(path, LIMIT)?;
    let mut initial = Vec::new();
    (&f).take(LIMIT + 1).read_to_end(&mut initial).map_err(io)?;
    let bytes = startup::read_bytes(path, &f, &crate::codec::raw_sha256(&initial))?;
    let config: Config = serde_json::from_slice(&bytes).map_err(|e| conflict(e.to_string()))?;
    if config.schema != 1 {
        return Err(conflict("direct runc startup schema is unsupported"));
    }
    validate_prebuild(&config.prebuild_sha256, config.prebuild_document.as_bytes())?;
    Ok((config, crate::codec::raw_sha256(&bytes)))
}

fn validate_prebuild(sha: &str, bytes: &[u8]) -> Result<()> {
    let selected = super::prebuild::config(Some(sha), bytes)?;
    if selected.root != Path::new(BASE).join("campaign") {
        return Err(conflict("direct runc cannot use another Campaign root"));
    }
    Ok(())
}

fn config() -> Result<(Config, String)> {
    check_base()?;
    config_file()
}

fn disabled(c: &Config, sha: &str, bytes: &[u8]) -> Result<()> {
    if c.enabled
        || c.approval.is_some()
        || c.reference.is_some()
        || c.host_document.is_some()
        || c.prebuild_sha256 != sha
        || c.prebuild_document.as_bytes() != bytes
    {
        return Err(conflict(
            "preparation requires no selected launch and the exact disabled profile if present",
        ));
    }
    Ok(())
}

fn no_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(io(e)),
        Ok(_) => Ok(false),
    }
}

/// Read-only check for the standalone Host provisioner. It neither publishes
/// configuration nor chooses approval or window endpoints.
pub fn check_host_preparation(sha: &str, bytes: &[u8]) -> Result<()> {
    validate_prebuild(sha, bytes)?;
    for parent in Path::new(CONFIG).ancestors().skip(1) {
        if !no_file(parent)? {
            let m = fs::symlink_metadata(parent).map_err(io)?;
            if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
                return Err(conflict(
                    "direct runc configuration ancestry is not protected",
                ));
            }
        }
    }
    if !no_file(Path::new(CONFIG))? {
        disabled(&config_file()?.0, sha, bytes)?;
    }
    require_not_revoked()
}

/// Hold the existing Campaign fence through the administrator's separate
/// preparation transaction. Nothing here grants a live attempt.
pub struct HostPreparation(File);

impl HostPreparation {
    pub fn lock(sha: &str, bytes: &[u8]) -> Result<Self> {
        check_base()?;
        let lock = authority_lock()?;
        check_host_preparation(sha, bytes)?;
        if !no_file(&Path::new(BASE).join("campaign"))? {
            return Err(conflict(
                "a direct runc Campaign root already exists; reconcile, do not resume preparation",
            ));
        }
        Ok(Self(lock))
    }

    pub fn recheck(&self, sha: &str, bytes: &[u8]) -> Result<()> {
        check_base()?;
        let held = self.0.metadata().map_err(io)?;
        let current = private_file(&Path::new(BASE).join(APPROVAL_LOCK), 128)?
            .metadata()
            .map_err(io)?;
        if (held.dev(), held.ino()) != (current.dev(), current.ino()) {
            return Err(conflict("preparation authorization lock replaced"));
        }
        check_host_preparation(sha, bytes)
    }

    pub fn bootstrap(
        &self,
        sha: &str,
        bytes: &[u8],
    ) -> anyhowless::Run<prebuild::FreshImplementing> {
        self.recheck(sha, bytes)?;
        Ok(prebuild::start(Some(sha), bytes)?)
    }
}

/// Legacy separated administration-only bootstrap, with no OCI port.
pub fn prepare_campaign() -> anyhowless::Run<prebuild::FreshImplementing> {
    let (c, _) = config()?;
    disabled(&c, &c.prebuild_sha256, c.prebuild_document.as_bytes())?;
    let hold = HostPreparation::lock(&c.prebuild_sha256, c.prebuild_document.as_bytes())?;
    hold.bootstrap(&c.prebuild_sha256, c.prebuild_document.as_bytes())
}

/// Coordinate prediction before Host resources and approval are sealed.
pub fn coordinates(root_id: &str, approval_id: &str) -> Result<(String, String)> {
    if root_id.trim().is_empty()
        || approval_id.trim().is_empty()
        || root_id.len() > 256
        || approval_id.len() > 256
    {
        return Err(conflict("invalid direct allocation coordinates"));
    }
    super::attempt_ids(root_id, approval_id)
}

mod anyhowless {
    use super::{CampaignError, prebuild};
    #[derive(Debug, thiserror::Error)]
    pub enum Error {
        #[error(transparent)]
        Config(#[from] CampaignError),
        #[error(transparent)]
        Startup(#[from] prebuild::StartupError),
    }
    pub type Run<T> = std::result::Result<T, Error>;
}

fn authority_lock() -> Result<File> {
    let path = Path::new(BASE).join(APPROVAL_LOCK);
    // The administrator creates this once. No unlink/replacement is allowed.
    let f = private_file(&path, 128)?;
    flock(&f, FlockOperation::NonBlockingLockExclusive).map_err(|e| io(e.into()))?;
    let m = f.metadata().map_err(io)?;
    let visible = fs::symlink_metadata(path).map_err(io)?;
    if (m.dev(), m.ino()) != (visible.dev(), visible.ino()) {
        return Err(conflict("direct runc authorization lock replaced"));
    }
    Ok(f)
}

fn require_not_revoked() -> Result<()> {
    match fs::symlink_metadata(Path::new(BASE).join(REVOKED)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io(e)),
        Ok(_) => Err(conflict("direct runc authorization revoked")),
    }
}

/// An irreversible stop of this private experiment, serialized with its actual
/// effect cuts. An administrative conflict is not acknowledgment of a revoke.
/// This does not alter cleanup authority or grant a replacement attempt.
pub fn revoke() -> Result<()> {
    check_base()?;
    let _lock = authority_lock()?;
    let f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(Path::new(BASE).join(REVOKED))
        .map_err(io)?;
    (&f).write_all(b"direct-runc-experiment revoked\n")
        .map_err(io)?;
    f.sync_all().map_err(io)?;
    File::open(BASE).and_then(|d| d.sync_all()).map_err(io)
}

pub struct Owner {
    campaign: Campaign,
    administration: ControlledSelectionOwner,
    reference: CampaignRef,
    host_document: String,
    config_sha256: String,
}

/// Pure observer inputs; reads the protected selection without competing
/// for the Campaign writer lock or acquiring any execution capability.
pub fn observe_selection() -> Result<(ControlledAttemptKey, String)> {
    let (c, _) = config()?;
    let (true, Some(approval), Some(reference), Some(host)) =
        (c.enabled, c.approval, c.reference, c.host_document)
    else {
        return Err(conflict("no selected direct runc observer profile"));
    };
    let (approval, digest) = parse_approval(approval.as_bytes())?;
    if approval.host_selection_sha256 != crate::codec::raw_sha256(host.as_bytes())
        || approval.root_id != reference.root_id
        || approval.identity != reference.identity
    {
        return Err(conflict("direct runc observer selection crosses approval"));
    }
    Ok((key_for(&approval, &digest, reference.revision)?.0, host))
}

impl Owner {
    pub fn open() -> Result<Self> {
        Self::open_mode(true)
    }

    fn open_mode(require_enabled: bool) -> Result<Self> {
        let (c, config_sha256) = config()?;
        let (Some(approval), Some(reference), Some(host_document)) =
            (c.approval, c.reference, c.host_document)
        else {
            return Err(conflict("no direct runc attempt is selected"));
        };
        if require_enabled && !c.enabled {
            return Err(conflict("direct runc experiment disabled"));
        }
        let parsed = parse_approval(approval.as_bytes())?.0;
        if parsed.host_selection_sha256 != crate::codec::raw_sha256(host_document.as_bytes()) {
            return Err(conflict(
                "Campaign approval does not pin the direct runc Host document",
            ));
        }
        let (campaign, administration) = open_selected(
            &c.prebuild_sha256,
            c.prebuild_document.as_bytes(),
            Some(approval.as_bytes()),
            false,
        )?;
        if campaign.root_id() != reference.root_id {
            return Err(conflict("direct runc Campaign reference crosses roots"));
        }
        Ok(Self {
            campaign,
            administration,
            reference,
            host_document,
            config_sha256,
        })
    }

    pub fn host_document(&self) -> &[u8] {
        self.host_document.as_bytes()
    }

    /// Read-only resource selection. This never mints an effect capability.
    pub fn selected_attempt(&self) -> Result<ControlledAttemptKey> {
        let owner = self.campaign.owner()?;
        let selected = selection(&owner)?;
        crossed(&selected.approval, &owner.config)?;
        key_for(
            &selected.approval,
            &selected.digest,
            self.reference.revision.clone(),
        )
        .map(|v| v.0)
    }

    pub fn history(&self) -> Result<(AttemptHistory, Option<super::ExecutionProgress>)> {
        Ok((
            self.administration.reconcile_current()?,
            self.administration.reconcile_current_execution()?,
        ))
    }

    pub fn execute<T>(
        self,
        prepared: &ControlledAttemptKey,
        run: impl FnOnce(Execution<'_>) -> T,
    ) -> std::result::Result<T, AdmissionError> {
        let committed = {
            let _lock = authority_lock()?;
            require_not_revoked()?;
            require_config_sha(&self.config_sha256)?;
            let mut owner = self.campaign.owner()?;
            let selected = selection(&owner)?;
            let (key, digest) = key_for(
                &selected.approval,
                &selected.digest,
                self.reference.revision.clone(),
            )?;
            if &key != prepared
                || key.root_id != self.reference.root_id
                || key.identity != self.reference.identity
            {
                return Err(conflict("prepared allocation crosses the Campaign selection").into());
            }
            commit_checked(&self.campaign.inner, &mut owner, key, digest, |_| Ok(()))?
        };
        Ok(committed.with_execution(|scope| {
            run(Execution {
                scope,
                config_sha256: Some(&self.config_sha256),
                host_document: self.host_document.as_bytes(),
            })
        }))
    }
}

fn require_config_sha(expected: &str) -> Result<()> {
    if config()?.1 != expected {
        return Err(conflict("direct runc startup selection changed"));
    }
    Ok(())
}

/// Reconciliation retains no fresh effect capability. An administrative
/// revoke remains observable independently of the SQLite execution chain.
pub fn readback() -> Result<(bool, AttemptHistory, Option<super::ExecutionProgress>)> {
    let (attempt, progress) = Owner::open_mode(false)?.history()?;
    let revoked = match require_not_revoked() {
        Ok(()) => false,
        Err(CampaignError::Conflict(_)) => true,
        Err(other) => return Err(other),
    };
    Ok((revoked, attempt, progress))
}

/// A closure port to the trusted, fixed Host implementation. A successful
/// return from a storage mark alone does not authorize an effect. Currentness
/// is sampled again after durable acknowledgement. Application-specific runtime
/// deadlines/identity checks belong in the bounded, synchronous effect itself.
pub struct Execution<'a> {
    scope: &'a mut ScopedExecution,
    config_sha256: Option<&'a str>,
    host_document: &'a [u8],
}

#[cfg(test)]
pub(super) fn fixture(scope: &mut ScopedExecution) -> Execution<'_> {
    Execution {
        scope,
        config_sha256: None,
        host_document: b"",
    }
}

impl Execution<'_> {
    pub fn spend(&mut self) -> std::result::Result<String, ExecutionError> {
        self.scope.spend()
    }
    pub fn created(&mut self, readback: &str) -> std::result::Result<String, ExecutionError> {
        self.scope.confirm_created(readback)
    }
    pub fn running(&mut self, readback: &str) -> std::result::Result<String, ExecutionError> {
        self.scope.confirm_running(readback)
    }

    fn live(
        owner: &CampaignInner,
        key: &ControlledAttemptKey,
        digest: &str,
        config_sha256: Option<&str>,
    ) -> Result<()> {
        if let Some(sha) = config_sha256 {
            require_not_revoked()?;
            require_config_sha(sha)?;
        }
        owner
            .store
            .check_direct_runc_current(key, digest, owner_now_ms()?)
    }

    fn effect<T>(
        &mut self,
        expected: Stage,
        stage: Stage,
        intent: &str,
        dispatch: impl FnOnce(&str) -> std::io::Result<T>,
    ) -> std::result::Result<(String, std::io::Result<T>), ExecutionError> {
        let Some((have, previous)) = self.scope.current.as_ref() else {
            return Err(ExecutionError::Order);
        };
        if *have != expected {
            return Err(ExecutionError::Order);
        }
        let step = Step::new(&self.scope.key_digest, stage, previous, intent)?;
        self.scope.current = None;
        let _cut = self.config_sha256.map(|_| authority_lock()).transpose()?;
        let mut owner = self.scope.owner.lock().map_err(|_| ExecutionError::Order)?;
        Self::live(
            &owner,
            &self.scope.key,
            &self.scope.key_digest,
            self.config_sha256,
        )?;
        owner
            .store
            .confirm_controlled_builder_step(
                &self.scope.key,
                &self.scope.key_digest,
                expected,
                &step,
                acknowledge(),
            )
            .map_err(|e| ExecutionError::Unconfirmed {
                attempt_id: self.scope.key.attempt_id.clone(),
                stage: "direct_runc_effect",
                reason: e.to_string(),
            })?;
        Self::live(
            &owner,
            &self.scope.key,
            &self.scope.key_digest,
            self.config_sha256,
        )?;
        // The gate and external revocation lock remain held until the *actual*
        // local dispatch/write call returns. No reusable permit leaves this call.
        let dispatched = dispatch(&step.sha256);
        if dispatched.is_ok() {
            self.scope.current = Some((stage, step.sha256.clone()));
        }
        Ok((step.sha256, dispatched))
    }

    pub fn create<T>(
        &mut self,
        intent: &str,
        dispatch: impl FnOnce(&str) -> std::io::Result<T>,
    ) -> std::result::Result<(String, std::io::Result<T>), ExecutionError> {
        self.effect(Stage::Spent, Stage::CreateMarked, intent, dispatch)
    }
    pub fn start<T>(
        &mut self,
        intent: &str,
        dispatch: impl FnOnce(&str) -> std::io::Result<T>,
    ) -> std::result::Result<(String, std::io::Result<T>), ExecutionError> {
        self.effect(Stage::Created, Stage::StartMarked, intent, dispatch)
    }
    /// Experiment-only Held: this confirmed witness binds the checked Held
    /// cut AND first frame bytes, with exactly one synchronous write attempt.
    pub fn first_frame<T>(
        &mut self,
        intent: &str,
        dispatch: impl FnOnce(&str) -> std::io::Result<T>,
    ) -> std::result::Result<(String, std::io::Result<T>), ExecutionError> {
        self.effect(Stage::Running, Stage::Held, intent, dispatch)
    }

    /// Read back the fixed protected observer archive, not a launcher-supplied
    /// success flag, path or digest. No sibling experiment or production export
    /// is opened by this interface. No new effects follow a lost acknowledgment.
    pub fn retire(&mut self) -> std::result::Result<String, ExecutionError> {
        let attempt = Path::new(BASE).join(&self.scope.key.attempt_id);
        let m = fs::symlink_metadata(&attempt).map_err(io)?;
        if !m.is_dir() || m.uid() != 0 || m.mode() & 0o7777 != 0o700 {
            return Err(conflict("direct retirement allocation is not protected").into());
        }
        let Some((Stage::Held, previous)) = self.scope.current.take() else {
            return Err(ExecutionError::Order);
        };
        let mut owner = self.scope.owner.lock().map_err(|_| ExecutionError::Order)?;
        let history = owner
            .store
            .controlled_builder_steps(&self.scope.key, &self.scope.key_digest)?;
        let placement: serde_json::Value =
            serde_json::from_slice(self.host_document).map_err(|e| conflict(e.to_string()))?;
        let proof_digest = retirement::check(
            &self.scope.key,
            &previous,
            &history,
            &placement["unmounted_root"],
            |leaf| {
                let path = attempt.join(leaf);
                let f = private_file(&path, LIMIT)?;
                let mut bytes = Vec::new();
                (&f).take(LIMIT + 1).read_to_end(&mut bytes).map_err(io)?;
                startup::read_bytes(&path, &f, &crate::codec::raw_sha256(&bytes))
            },
        )?;
        let step = Step::new(
            &self.scope.key_digest,
            Stage::Retired,
            &previous,
            &proof_digest,
        )?;
        owner
            .store
            .confirm_controlled_builder_step(
                &self.scope.key,
                &self.scope.key_digest,
                Stage::Held,
                &step,
                acknowledge(),
            )
            .map_err(|e| ExecutionError::Unconfirmed {
                attempt_id: self.scope.key.attempt_id.clone(),
                stage: "direct_runc_retirement",
                reason: e.to_string(),
            })?;
        self.scope.current = Some((Stage::Retired, step.sha256.clone()));
        Ok(step.sha256)
    }
}

/// Written only by the fixed observer after natural exit, qualified receiver
/// consumption and exact resource disposal; never passes an abort as natural.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retirement {
    pub schema: u32,
    pub attempt: ControlledAttemptKey,
    pub release_step_sha256: String,
    pub receiver_sha256: String,
    pub exit_sha256: String,
    pub containment_sha256: String,
    pub cleanup_sha256: String,
}
