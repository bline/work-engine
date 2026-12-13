//! The separate private Campaign owner for the one-init direct OCI experiment.
//! No protected production Builder capability or successor writer is returned.
use super::{
    AdmissionError, AttemptHistory, Campaign, CampaignInner, ControlledAttemptKey,
    ControlledSelectionOwner, ExecutionError, ScopedExecution, Stage, Step, acknowledge,
    commit_checked, crossed, history, key_for, open_selected, owner_now_ms, parse_approval,
    selection, startup,
};
use crate::{CampaignError, CampaignRef, Result, prebuild};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

pub const BASE: &str = "/var/lib/work-engine/direct-runc";
const CONFIG: &str = "/etc/work-engine/direct-runc-experiment.json";

/// Closed local deployment choice. Legacy paths and archive operations are
/// not candidates for an explicitly selected A11h owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeploymentScope {
    Legacy,
    A11h,
}

/// The two distinct SquashFS attachments owned by Host preparation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreparedLoop {
    Receiver,
    WorkspaceTool,
}

impl DeploymentScope {
    /// A11h binds the kernel device identity as well as the node number.
    /// Legacy preparation retains kernel-selected existing loops.
    pub fn exact_prepared_loop(self, role: PreparedLoop) -> Option<(u32, u64)> {
        match self {
            Self::Legacy => None,
            Self::A11h => {
                let number = match role {
                    PreparedLoop::Receiver => 49,
                    PreparedLoop::WorkspaceTool => 50,
                };
                Some((number, rustix::fs::makedev(7, number)))
            }
        }
    }

    pub const fn base(self) -> &'static str {
        match self {
            Self::Legacy => BASE,
            Self::A11h => "/var/lib/work-engine/a11h",
        }
    }

    pub const fn selector(self) -> &'static str {
        match self {
            Self::Legacy => CONFIG,
            Self::A11h => "/etc/work-engine/a11h.json",
        }
    }

    pub const fn libexec(self) -> &'static str {
        match self {
            Self::Legacy => "/usr/local/libexec/work-engine",
            Self::A11h => "/usr/local/libexec/work-engine-a11h",
        }
    }

    const fn selector_schema(self) -> u32 {
        match self {
            Self::Legacy => 1,
            Self::A11h => 2,
        }
    }

    pub const fn matches_host_schema(self, schema: u64) -> bool {
        match self {
            Self::Legacy => matches!(schema, 2..=5),
            Self::A11h => schema == 6,
        }
    }

    fn check_host_document(self, raw: &[u8]) -> Result<()> {
        #[derive(Deserialize)]
        struct HostSchema { schema: u64 }
        let host: HostSchema = serde_json::from_slice(raw).map_err(io_json)?;
        if !self.matches_host_schema(host.schema) {
            return Err(conflict("direct Host document crosses deployment scope"));
        }
        Ok(())
    }
}
const APPROVAL_LOCK: &str = "authorization.lock";
const REVOKED: &str = "authorization.revoked";
const LIMIT: u64 = 1024 * 1024;
const RETIREMENT: &str = "direct-retirement.json";
/// Explicit same-init archive format. This does not modify historical Contract B.
pub const ONE_INIT_RETIREMENT_SCHEMA: u32 = 2;
mod retirement;
pub(crate) use retirement::hosted::HostedConfinement;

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
    export_source: Option<super::export::Selection>,
}

/// Retained binding to the same direct-runc selection and irreversible
/// administration fence used at the first-byte effect. The Campaign gate is
/// separate; consumers take both fences when they make a new effect.
pub(super) struct ExportAuthority {
    scope: DeploymentScope,
    config_sha256: String,
    attempt: ControlledAttemptKey,
    host_document: String,
}

impl ExportAuthority {
    pub(super) fn scope(&self) -> DeploymentScope {
        self.scope
    }

    pub(super) fn lock(&self) -> Result<File> {
        check_base(self.scope)?;
        let lock = authority_lock(self.scope)?;
        self.recheck()?;
        Ok(lock)
    }

    pub(super) fn recheck(&self) -> Result<()> {
        require_not_revoked(self.scope)?;
        require_config_sha(self.scope, &self.config_sha256)
    }

    pub(super) fn archive(&self, key: &ControlledAttemptKey) -> Result<std::path::PathBuf> {
        if key != &self.attempt {
            return Err(conflict("direct archive crosses the retained attempt"));
        }
        retirement_archive(self.scope, key)
    }

    fn selection(&self, key: &ControlledAttemptKey) -> Result<retirement::hosted::Selection> {
        if key != &self.attempt {
            return Err(conflict("direct readback crosses the retained attempt"));
        }
        retirement::hosted::selection(self.scope, key, self.host_document.as_bytes())
    }

    pub(super) fn hosted_for(&self, key: &ControlledAttemptKey) -> Result<bool> {
        Ok(matches!(self.selection(key)?, retirement::hosted::Selection::Hosted(_)))
    }

    pub(super) fn settled_candidate(
        &self,
        key: &ControlledAttemptKey,
        key_digest: &str,
        steps: &[Step],
    ) -> Result<(String, Result<HostedConfinement>)> {
        let retirement::hosted::Selection::Hosted(selection) = self.selection(key)? else {
            return Err(conflict("direct export requires the hosted all-writer settlement"));
        };
        check_base(self.scope)?;
        let attempt = self.archive(key)?;
        retirement::check_export_settlement(
            key,
            &selection,
            key_digest,
            steps,
            |leaf| read_retirement_member(&attempt, leaf),
        )
        .map(|checked| (checked.candidate_projection, checked.confinement))
    }
}

fn retirement_archive(scope: DeploymentScope, key: &ControlledAttemptKey) -> Result<std::path::PathBuf> {
    key.validate()?;
    let attempt = Path::new(scope.base()).join(&key.attempt_id);
    let m = fs::symlink_metadata(&attempt).map_err(io)?;
    if !m.is_dir() || m.uid() != 0 || m.mode() & 0o7777 != 0o700 {
        return Err(conflict("direct retirement allocation is not protected"));
    }
    Ok(attempt)
}

fn read_retirement_member(attempt: &Path, leaf: &str) -> Result<Vec<u8>> {
    let path = attempt.join(leaf);
    let f = private_file(&path, LIMIT)?;
    let mut bytes = Vec::new();
    (&f).take(LIMIT + 1).read_to_end(&mut bytes).map_err(io)?;
    startup::read_bytes(&path, &f, &crate::codec::raw_sha256(&bytes))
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

fn check_base(scope: DeploymentScope) -> Result<()> {
    if !rustix::process::geteuid().is_root() {
        return Err(conflict(
            "direct runc experiment requires the protected root owner",
        ));
    }
    let base = Path::new(scope.base());
    for p in base.ancestors() {
        let m = fs::symlink_metadata(p).map_err(io)?;
        if !m.is_dir()
            || m.uid() != 0
            || m.mode() & 0o022 != 0
            || (p == base && m.mode() & 0o7777 != 0o700)
        {
            return Err(conflict("direct runc experimental base is not protected"));
        }
    }
    Ok(())
}

fn config_file(scope: DeploymentScope) -> Result<(Config, String)> {
    let path = Path::new(scope.selector());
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
    if config.schema != scope.selector_schema() {
        return Err(conflict("direct runc startup schema crosses deployment scope"));
    }
    validate_prebuild(scope, &config.prebuild_sha256, config.prebuild_document.as_bytes())?;
    if let Some(host) = &config.host_document {
        if scope == DeploymentScope::A11h {
            scope.check_host_document(host.as_bytes())?;
        }
    }
    Ok((config, crate::codec::raw_sha256(&bytes)))
}

fn validate_prebuild(scope: DeploymentScope, sha: &str, bytes: &[u8]) -> Result<()> {
    if scope == DeploymentScope::A11h {
        super::prebuild::check_scoped_paths(bytes, Path::new(scope.base()))?;
    }
    let selected = super::prebuild::config(Some(sha), bytes)?;
    if selected.root != Path::new(scope.base()).join("campaign") {
        return Err(conflict("direct runc cannot use another Campaign root"));
    }
    Ok(())
}

fn config(scope: DeploymentScope) -> Result<(Config, String)> {
    check_base(scope)?;
    config_file(scope)
}

fn disabled(c: &Config, sha: &str, bytes: &[u8]) -> Result<()> {
    if c.enabled
        || c.approval.is_some()
        || c.reference.is_some()
        || c.host_document.is_some()
        || c.export_source.is_some()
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
pub fn check_host_preparation(scope: DeploymentScope, sha: &str, bytes: &[u8]) -> Result<()> {
    validate_prebuild(scope, sha, bytes)?;
    let selector = Path::new(scope.selector());
    for parent in selector.ancestors().skip(1) {
        if !no_file(parent)? {
            let m = fs::symlink_metadata(parent).map_err(io)?;
            if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
                return Err(conflict(
                    "direct runc configuration ancestry is not protected",
                ));
            }
        }
    }
    if !no_file(selector)? {
        disabled(&config_file(scope)?.0, sha, bytes)?;
    } else if scope == DeploymentScope::A11h {
        return Err(conflict("A11h preparation requires the exact disabled selector"));
    }
    require_not_revoked(scope)
}

/// Hold the existing Campaign fence through the administrator's separate
/// preparation transaction. Nothing here grants a live attempt.
pub struct HostPreparation(DeploymentScope, File);

impl HostPreparation {
    pub fn lock(scope: DeploymentScope, sha: &str, bytes: &[u8]) -> Result<Self> {
        check_base(scope)?;
        let lock = authority_lock(scope)?;
        check_host_preparation(scope, sha, bytes)?;
        if !no_file(&Path::new(scope.base()).join("campaign"))? {
            return Err(conflict(
                "a direct runc Campaign root already exists; reconcile, do not resume preparation",
            ));
        }
        Ok(Self(scope, lock))
    }

    pub fn recheck(&self, sha: &str, bytes: &[u8]) -> Result<()> {
        let scope = self.0;
        check_base(scope)?;
        let held = self.1.metadata().map_err(io)?;
        let current = private_file(&Path::new(scope.base()).join(APPROVAL_LOCK), 128)?
            .metadata()
            .map_err(io)?;
        if (held.dev(), held.ino()) != (current.dev(), current.ino()) {
            return Err(conflict("preparation authorization lock replaced"));
        }
        check_host_preparation(scope, sha, bytes)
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

/// The separately authorized, retained-preparation route observes a current
/// implementing head and its original receipt without bootstrapping or exposing
/// a Campaign write/execution port. Both owner locks stay held across custody.
pub struct RetainedHostPreparation {
    fence: HostPreparation,
    campaign: Campaign,
    reference: CampaignRef,
}

impl RetainedHostPreparation {
    pub fn lock(
        sha: &str,
        bytes: &[u8],
        reference: &CampaignRef,
        receipt: &crate::OperationReceipt,
    ) -> Result<Self> {
        Self::lock_with_observation(sha, bytes, reference, receipt, None, |_, _| Ok(()))
    }

    fn lock_with_observation(
        sha: &str,
        bytes: &[u8],
        reference: &CampaignRef,
        receipt: &crate::OperationReceipt,
        disabled_predecessor: Option<&str>,
        observe: Observation,
    ) -> Result<Self> {
        let fence = observed(observe, "campaign.base-and-authority-lock", || {
            let scope = DeploymentScope::Legacy;
            check_base(scope)?;
            Ok(HostPreparation(scope, authority_lock(scope)?))
        })?;
        observed(observe, "campaign.initial-authority-recheck", || {
            check_retained_selector(&fence, sha, bytes, disabled_predecessor)
        })?;
        let config = prebuild::config(Some(sha), bytes)?;
        if config.identity != reference.identity || no_file(&config.root.join(".writer.lock"))? {
            return Err(conflict(
                "retained Campaign identity or existing writer lock differs",
            ));
        }
        let campaign = observed(observe, "campaign.store-open-writable", || {
            Campaign::open(config)
        })?;
        let locator = crate::RecoveryLocator {
            root_id: reference.root_id.clone(),
            anchored_root: campaign.anchored_root().to_owned(),
            identity: reference.identity.clone(),
            operation_id: "controlled-prebuild/implementing".into(),
            kind: "advance".into(),
            request_digest: receipt.request_digest.clone(),
            expected_revision: receipt.prior_revision.clone(),
            profile_digest: sha.into(),
        };
        let committed = observed(
            observe,
            "campaign.bootstrap-receipt-reconcile",
            || match campaign.reconcile_operation(&locator) {
                crate::Reconcile::Committed(committed) => Ok(committed),
                _ => Err(conflict("initial Campaign receipt cannot be reconciled")),
            },
        )?;
        if committed.result_revision != reference.revision
            || serde_json::to_value(&committed).map_err(|e| conflict(e.to_string()))?
                != serde_json::to_value(receipt).map_err(|e| conflict(e.to_string()))?
        {
            return Err(conflict("retained bootstrap receipt differs"));
        }
        let result = Self {
            fence,
            campaign,
            reference: reference.clone(),
        };
        observed(observe, "campaign.initial-exact-head", || {
            result.recheck_at(sha, bytes, disabled_predecessor)
        })?;
        Ok(result)
    }

    pub fn recheck(&self, sha: &str, bytes: &[u8]) -> Result<()> {
        self.recheck_at(sha, bytes, None)
    }

    fn recheck_at(
        &self,
        sha: &str,
        bytes: &[u8],
        disabled_predecessor: Option<&str>,
    ) -> Result<()> {
        check_retained_selector(&self.fence, sha, bytes, disabled_predecessor)?;
        if self.campaign.root_id() != self.reference.root_id
            || !self
                .campaign
                .read(&self.reference.identity)?
                .is_some_and(|s| s.phase == "implementing" && s.revision == self.reference.revision)
        {
            return Err(conflict("retained Campaign head changed since bootstrap"));
        }
        Ok(())
    }
}

fn check_retained_selector(
    fence: &HostPreparation,
    sha: &str,
    bytes: &[u8],
    disabled_predecessor: Option<&str>,
) -> Result<()> {
    let Some(expected) = disabled_predecessor else {
        return fence.recheck(sha, bytes);
    };
    let scope = DeploymentScope::Legacy;
    check_base(scope)?;
    let held = fence.1.metadata().map_err(io)?;
    let current = private_file(&Path::new(scope.base()).join(APPROVAL_LOCK), 128)?
        .metadata()
        .map_err(io)?;
    if (held.dev(), held.ino()) != (current.dev(), current.ino()) {
        return Err(conflict("successor authorization lock replaced"));
    }
    let (prior, digest) = config_file(scope)?;
    if prior.enabled
        || digest != expected
        || prior.prebuild_sha256 != sha
        || prior.prebuild_document.as_bytes() != bytes
    {
        return Err(conflict(
            "exact disabled predecessor selection is not current",
        ));
    }
    require_not_revoked(scope)
}

/// Legacy separated administration-only bootstrap, with no OCI port.
pub fn prepare_campaign() -> anyhowless::Run<prebuild::FreshImplementing> {
    let scope = DeploymentScope::Legacy;
    let (c, _) = config(scope)?;
    disabled(&c, &c.prebuild_sha256, c.prebuild_document.as_bytes())?;
    let hold = HostPreparation::lock(scope, &c.prebuild_sha256, c.prebuild_document.as_bytes())?;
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

fn authority_lock(scope: DeploymentScope) -> Result<File> {
    let path = Path::new(scope.base()).join(APPROVAL_LOCK);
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

fn require_not_revoked(scope: DeploymentScope) -> Result<()> {
    match fs::symlink_metadata(Path::new(scope.base()).join(REVOKED)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io(e)),
        Ok(_) => Err(conflict("direct runc authorization revoked")),
    }
}

/// An irreversible stop of this private experiment, serialized with its actual
/// effect cuts. An administrative conflict is not acknowledgment of a revoke.
/// This does not alter cleanup authority or grant a replacement attempt.
pub fn revoke(scope: DeploymentScope) -> Result<()> {
    check_base(scope)?;
    let _lock = authority_lock(scope)?;
    let f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(Path::new(scope.base()).join(REVOKED))
        .map_err(io)?;
    (&f).write_all(b"direct-runc-experiment revoked\n")
        .map_err(io)?;
    f.sync_all().map_err(io)?;
    File::open(scope.base()).and_then(|d| d.sync_all()).map_err(io)
}

pub struct Owner {
    scope: DeploymentScope,
    campaign: Campaign,
    administration: ControlledSelectionOwner,
    reference: CampaignRef,
    host_document: String,
    config_sha256: String,
    prebuild_sha256: String,
}

type Observation = fn(&'static str, Option<bool>) -> std::io::Result<()>;

fn observed<T>(
    observe: Observation,
    id: &'static str,
    read: impl FnOnce() -> Result<T>,
) -> Result<T> {
    observe(id, None).map_err(io)?;
    let result = read();
    observe(id, Some(result.is_ok())).map_err(io)?;
    result
}

/// Validate proposed protected selection bytes against the exact retained
/// Campaign without installing configuration or returning an execution port.
/// Uses the ordinary writable Store/WAL open; do not use as a passive probe.
pub fn check_retained_proposal(
    bytes: &[u8],
    receipt: &crate::OperationReceipt,
    observe: Observation,
    inspect: impl FnOnce(ControlledAttemptKey, &str, &[u8]) -> std::io::Result<()>,
) -> Result<()> {
    check_retained_at(bytes, receipt, observe, None, inspect, |()| Ok(()))
}

/// Keep both existing writer fences across the Host's final currentness
/// checks and selector publication. Neither a new admission API nor a retry.
/// The caller owns exact Host lineage, resource, grant and durable file cuts.
pub fn publish_retained_successor<T>(
    bytes: &[u8],
    receipt: &crate::OperationReceipt,
    observe: Observation,
    disabled_predecessor: &str,
    inspect: impl FnOnce(ControlledAttemptKey, &str, &[u8]) -> std::io::Result<T>,
    publish: impl FnOnce(T) -> std::io::Result<()>,
) -> Result<()> {
    check_retained_at(
        bytes,
        receipt,
        observe,
        Some(disabled_predecessor),
        inspect,
        publish,
    )
}

fn check_retained_at<T>(
    bytes: &[u8],
    receipt: &crate::OperationReceipt,
    observe: Observation,
    disabled_predecessor: Option<&str>,
    inspect: impl FnOnce(ControlledAttemptKey, &str, &[u8]) -> std::io::Result<T>,
    publish: impl FnOnce(T) -> std::io::Result<()>,
) -> Result<()> {
    let (c, document, approval, digest, reference, host) =
        observed(observe, "campaign.proposed-selection-parse", || {
            let c: Config = serde_json::from_slice(bytes).map_err(io_json)?;
            let (1, true, Some(approval), Some(reference), Some(host)) = (
                c.schema,
                c.enabled,
                c.approval,
                c.reference,
                c.host_document,
            ) else {
                return Err(conflict("invalid proposed direct runc selection"));
            };
            let (approval, digest) = parse_approval(approval.as_bytes())?;
            let config =
                prebuild::config(Some(&c.prebuild_sha256), c.prebuild_document.as_bytes())?;
            crossed(&approval, &config)?;
            if approval.host_selection_sha256 != crate::codec::raw_sha256(host.as_bytes())
                || approval.root_id != reference.root_id
                || approval.identity != reference.identity
            {
                return Err(conflict(
                    "proposed selection crosses prepared Campaign or Host",
                ));
            }
            Ok((
                c.prebuild_sha256,
                c.prebuild_document,
                approval,
                digest,
                reference,
                host,
            ))
        })?;
    let fence = RetainedHostPreparation::lock_with_observation(
        &c,
        document.as_bytes(),
        &reference,
        receipt,
        disabled_predecessor,
        observe,
    )?;
    let key = key_for(&approval, &digest, reference.revision.clone())?.0;
    if let Some(expected) = disabled_predecessor {
        observed(observe, "campaign.exact-predecessor-never-admitted", || {
            let (prior, actual) = config_file(DeploymentScope::Legacy)?;
            if actual != expected || prior.enabled || prior.reference.as_ref() != Some(&reference) {
                return Err(conflict("disabled predecessor Campaign reference crossed"));
            }
            let (old, old_digest) = parse_approval(
                prior
                    .approval
                    .as_deref()
                    .ok_or_else(|| conflict("missing predecessor approval"))?
                    .as_bytes(),
            )?;
            let old_host = prior
                .host_document
                .as_deref()
                .ok_or_else(|| conflict("missing predecessor Host document"))?;
            let old_key = key_for(&old, &old_digest, reference.revision.clone())?.0;
            let owner = fence.campaign.owner()?;
            crossed(&old, &owner.config)?;
            if old.host_selection_sha256 != crate::codec::raw_sha256(old_host.as_bytes())
                || old_key.root_id != key.root_id
                || old_key.identity != key.identity
                || old_key.approval_id != key.approval_id
                || old_key.attempt_id != key.attempt_id
                || old_key.operation_id != key.operation_id
                || old_key.task_sha256 != key.task_sha256
                || old_key.task_byte_bound != key.task_byte_bound
                || old_digest == digest
                || old_key.host_selection_sha256 == key.host_selection_sha256
                || old_key.expires_at_unix_ms >= owner_now_ms()?
                || history(&owner, &old, &old_digest)? != AttemptHistory::Absent
            {
                return Err(conflict(
                    "not a fresh selection of the never-admitted prepared attempt",
                ));
            }
            // Private, dedicated one-attempt Campaign: refuse orphan progress,
            // including rows the approval-history projection cannot expose.
            owner.store.require_empty_controlled_builder_history()
        })?;
    }
    let inspected = observed(observe, "campaign.inspect-host-proposal", || {
        inspect(key, &c, host.as_bytes()).map_err(io)
    })?;
    observed(observe, "campaign.final-authority-and-head", || {
        fence.recheck_at(&c, document.as_bytes(), disabled_predecessor)
    })?;
    // The retained Store owns the exclusive writer lock until this returns.
    publish(inspected).map_err(io)
}

fn io_json(e: serde_json::Error) -> CampaignError {
    conflict(e.to_string())
}

/// Pure observer inputs; reads the protected selection without competing
/// for the Campaign writer lock or acquiring any execution capability.
pub fn observe_selection(scope: DeploymentScope) -> Result<(ControlledAttemptKey, String)> {
    let (c, _) = config(scope)?;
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
    pub fn open(scope: DeploymentScope) -> Result<Self> {
        Self::open_mode(scope, true)
    }

    /// Reopen the installed originating Campaign, never an A11 dispatch
    /// capability. No arbitrary root or selection is accepted.
    pub fn open_export_owner(scope: DeploymentScope) -> Result<ControlledSelectionOwner> {
        let owner = Self::open_mode(scope, true)?;
        if owner.administration.direct_export.is_none() {
            return Err(conflict("no installed direct-runc export source"));
        }
        Ok(owner.administration)
    }

    fn open_mode(scope: DeploymentScope, require_enabled: bool) -> Result<Self> {
        let (c, config_sha256) = config(scope)?;
        let (Some(approval), Some(reference), Some(host_document)) =
            (c.approval, c.reference, c.host_document)
        else {
            return Err(conflict("no direct runc attempt is selected"));
        };
        if require_enabled && !c.enabled {
            return Err(conflict("direct runc experiment disabled"));
        }
        let (parsed, approval_sha256) = parse_approval(approval.as_bytes())?;
        if parsed.host_selection_sha256 != crate::codec::raw_sha256(host_document.as_bytes()) {
            return Err(conflict(
                "Campaign approval does not pin the direct runc Host document",
            ));
        }
        if let Some(source) = &c.export_source {
            source.check_direct_scope(scope)?;
        }
        let (campaign, mut administration) = open_selected(
            &c.prebuild_sha256,
            c.prebuild_document.as_bytes(),
            Some(approval.as_bytes()),
            false,
        )?;
        if campaign.root_id() != reference.root_id
            || parsed.root_id != reference.root_id
            || parsed.identity != reference.identity
        {
            return Err(conflict("direct runc Campaign reference crossed"));
        }
        if let Some(source) = c.export_source {
            administration.export_source = Some(super::export::Source::open(source)?);
            administration.direct_export = Some(ExportAuthority {
                scope,
                config_sha256: config_sha256.clone(),
                attempt: key_for(&parsed, &approval_sha256, reference.revision.clone())?.0,
                host_document: host_document.clone(),
            });
        }
        Ok(Self {
            scope,
            campaign,
            administration,
            reference,
            host_document,
            config_sha256,
            prebuild_sha256: c.prebuild_sha256,
        })
    }

    pub fn prebuild_sha256(&self) -> &str {
        &self.prebuild_sha256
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

    /// Retained successor dispatch evidence only. The caller gets no effect
    /// handle, and must still use the unchanged one-shot `execute` boundary.
    pub fn bind_retained_successor_dispatch<T>(
        &self,
        record: impl FnOnce() -> std::io::Result<T>,
    ) -> Result<T> {
        if self.scope != DeploymentScope::Legacy {
            return Err(conflict("retained successor dispatch is legacy only"));
        }
        let _lock = authority_lock(self.scope)?;
        require_not_revoked(self.scope)?;
        require_config_sha(self.scope, &self.config_sha256)?;
        if !self
            .campaign
            .read(&self.reference.identity)?
            .is_some_and(|s| s.phase == "implementing" && s.revision == self.reference.revision)
        {
            return Err(conflict("retained successor Campaign head crossed"));
        }
        let owner = self.campaign.owner()?;
        owner.store.require_empty_controlled_builder_history()?;
        record().map_err(io)
    }

    pub fn execute<T>(
        self,
        prepared: &ControlledAttemptKey,
        run: impl FnOnce(Execution<'_>) -> T,
    ) -> std::result::Result<T, AdmissionError> {
        let committed = {
            let _lock = authority_lock(self.scope)?;
            require_not_revoked(self.scope)?;
            require_config_sha(self.scope, &self.config_sha256)?;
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
                deployment: self.scope,
                config_sha256: Some(&self.config_sha256),
                host_document: self.host_document.as_bytes(),
                relay_live: None,
            })
        }))
    }
}

fn require_config_sha(scope: DeploymentScope, expected: &str) -> Result<()> {
    if config(scope)?.1 != expected {
        return Err(conflict("direct runc startup selection changed"));
    }
    Ok(())
}

/// Reconciliation retains no fresh effect capability. An administrative
/// revoke remains observable independently of the SQLite execution chain.
pub fn readback(scope: DeploymentScope) -> Result<(bool, AttemptHistory, Option<super::ExecutionProgress>)> {
    readback_observed(scope, |_, _| {})
}

fn readback_observed(
    scope: DeploymentScope,
    mut observe: impl FnMut(&'static str, Option<bool>),
) -> Result<(bool, AttemptHistory, Option<super::ExecutionProgress>)> {
    observe("readback.campaign-writable-open", None);
    let owner = Owner::open_mode(scope, false);
    observe("readback.campaign-writable-open", Some(owner.is_ok()));
    let owner = owner?;
    observe("readback.campaign-history", None);
    let history = owner.history();
    observe("readback.campaign-history", Some(history.is_ok()));
    let (attempt, progress) = history?;
    let revoked = match require_not_revoked(scope) {
        Ok(()) => false,
        Err(CampaignError::Conflict(_)) => true,
        Err(other) => return Err(other),
    };
    Ok((revoked, attempt, progress))
}

/// Structured reconciliation of the original attempt, with no new effect
/// handle. Opens the ordinary writable Campaign store, including SQLite/WAL.
pub fn readback_json() -> Result<serde_json::Value> {
    readback_json_observed(DeploymentScope::Legacy, |_, _| {})
}

pub fn readback_json_observed(
    scope: DeploymentScope,
    observe: impl FnMut(&'static str, Option<bool>),
) -> Result<serde_json::Value> {
    let (revoked, history, progress) = readback_observed(scope, observe)?;
    let (disposition, key) = match &history {
        AttemptHistory::Absent => ("absent", None),
        AttemptHistory::Revoked => ("revoked", None),
        AttemptHistory::Committed(key) => ("committed", Some(key)),
        AttemptHistory::CommittedThenRevoked(key) => ("committed_then_revoked", Some(key)),
    };
    if progress.as_ref().is_some_and(|p| Some(&p.key) != key) {
        return Err(conflict(
            "direct runc history and execution identify different attempts",
        ));
    }
    Ok(serde_json::json!({
        "administrative_revocation_present": revoked,
        "disposition": disposition,
        "attempt": key,
        "stages": progress.into_iter().flat_map(|p| p.stages).map(|s| serde_json::json!({
            "stage": s.stage.label(), "sha256": s.sha256,
            "previous_sha256": s.previous_sha256, "witness_sha256": s.witness_sha256
        })).collect::<Vec<_>>()
    }))
}

/// A closure port to the trusted, fixed Host implementation. A successful
/// return from a storage mark alone does not authorize an effect. Currentness
/// is sampled again after durable acknowledgement. Application-specific runtime
/// deadlines/identity checks belong in the bounded, synchronous effect itself.
pub struct Execution<'a> {
    scope: &'a mut ScopedExecution,
    deployment: DeploymentScope,
    config_sha256: Option<&'a str>,
    host_document: &'a [u8],
    relay_live: Option<Rc<Cell<bool>>>,
}

/// In-memory proof of the single active hosted continuation. Neither an
/// archived Held mark nor a reopened Host can construct this capability.
pub struct RelayEffectFence {
    deployment: DeploymentScope,
    owner: Arc<Mutex<CampaignInner>>,
    key: ControlledAttemptKey,
    key_digest: String,
    config_sha256: String,
    release_sha256: String,
    live: Rc<Cell<bool>>,
}

impl RelayEffectFence {
    /// Serialize a bounded effect with both the direct Host and Campaign
    /// revocation owners. This does not authorize a type of effect; the Host
    /// must separately admit the exact provider/tool intent and deadline.
    pub fn while_current<T>(
        &self,
        effect: impl FnOnce() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let stale = || std::io::Error::other("hosted relay release fence is not current");
        if !self.live.get() {
            return Err(stale());
        }
        let _cut = authority_lock(self.deployment).map_err(std::io::Error::other)?;
        let owner = self.owner.lock().map_err(|_| stale())?;
        Execution::live(
            self.deployment,
            &owner,
            &self.key,
            &self.key_digest,
            Some(&self.config_sha256),
        )
        .map_err(std::io::Error::other)?;
        let steps = owner
            .store
            .controlled_builder_steps(&self.key, &self.key_digest)
            .map_err(std::io::Error::other)?;
        if !self.live.get()
            || steps
                .last()
                .is_none_or(|step| step.stage != Stage::Held || step.sha256 != self.release_sha256)
        {
            return Err(stale());
        }
        effect()
    }
}

impl Drop for Execution<'_> {
    fn drop(&mut self) {
        if let Some(live) = self.relay_live.take() {
            live.set(false);
        }
    }
}

#[cfg(test)]
#[test]
fn a11h_scope_rejects_historical_prebuild_paths_before_filesystem_reads() {
    use serde_json::json;
    let a11h = DeploymentScope::A11h;
    let base = Path::new(a11h.base());
    let doc = json!({
        "schemaVersion":1, "identity":{"runId":"fixture","sliceNumber":1,"attemptId":"a","planVersion":"one"},
        "acceptedBoundary":{"reference":"none","sha256":"a".repeat(64)},
        "baseline":{"acceptedCommit":"b".repeat(40),"acceptedTree":"c".repeat(40),"interSliceCommit":"b".repeat(40)},
        "root":base.join("campaign"), "repository":base.join("baseline"),
        "workspace":base.join("inert-workspace"), "writerIdentity":"fixture",
    });
    super::prebuild::check_scoped_paths(doc.to_string().as_bytes(), base).unwrap();
    assert!(a11h.check_host_document(br#"{"schema":6}"#).is_ok());
    assert!(a11h.check_host_document(br#"{"schema":5}"#).is_err());
    assert!(DeploymentScope::Legacy.check_host_document(br#"{"schema":6}"#).is_err());
    for (field, path) in [("root", "campaign"), ("repository", "baseline"), ("workspace", "inert-workspace")] {
        let mut crossed = doc.clone();
        crossed[field] = json!(Path::new(DeploymentScope::Legacy.base()).join(path));
        let raw = crossed.to_string();
        let failure = validate_prebuild(a11h, &crate::codec::raw_sha256(raw.as_bytes()), raw.as_bytes()).unwrap_err();
        assert!(failure.to_string().contains("crosses deployment custody"), "{failure}");
    }
}

#[cfg(test)]
pub(super) fn fixture(scope: &mut ScopedExecution) -> Execution<'_> {
    Execution {
        scope,
        deployment: DeploymentScope::Legacy,
        config_sha256: None,
        host_document: b"",
        relay_live: None,
    }
}

impl Execution<'_> {
    /// Mint a single non-recoverable relay fence only from a confirmed
    /// in-process first-frame write on an explicitly selected hosted job.
    pub fn relay_effect_fence(&mut self, release: &str) -> Result<RelayEffectFence> {
        let selected: serde_json::Value = serde_json::from_slice(self.host_document)
            .map_err(|_| conflict("hosted job selection missing"))?;
        let config_sha = self
            .config_sha256
            .ok_or_else(|| conflict("host configuration fence absent"))?;
        if self.relay_live.is_some()
            || selected["schema"] != match self.deployment {
                DeploymentScope::Legacy => 5,
                DeploymentScope::A11h => 6,
            }
            || !selected["hosted_job_sha256"].as_str().is_some_and(|s| {
                s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
            || !matches!(&self.scope.current, Some((Stage::Held, step)) if step == release)
        {
            return Err(conflict(
                "hosted relay does not follow a successful one-use write",
            ));
        }
        let live = Rc::new(Cell::new(true));
        self.relay_live = Some(Rc::clone(&live));
        Ok(RelayEffectFence {
            deployment: self.deployment,
            owner: Arc::clone(&self.scope.owner),
            key: self.scope.key.clone(),
            key_digest: self.scope.key_digest.clone(),
            config_sha256: config_sha.into(),
            release_sha256: release.into(),
            live,
        })
    }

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
        deployment: DeploymentScope,
        owner: &CampaignInner,
        key: &ControlledAttemptKey,
        digest: &str,
        config_sha256: Option<&str>,
    ) -> Result<()> {
        if let Some(sha) = config_sha256 {
            require_not_revoked(deployment)?;
            require_config_sha(deployment, sha)?;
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
        dispatch: impl FnOnce(&str, &dyn Fn() -> Result<()>) -> std::io::Result<T>,
    ) -> std::result::Result<(String, std::io::Result<T>), ExecutionError> {
        let Some((have, previous)) = self.scope.current.as_ref() else {
            return Err(ExecutionError::Order);
        };
        if *have != expected {
            return Err(ExecutionError::Order);
        }
        let step = Step::new(&self.scope.key_digest, stage, previous, intent)?;
        self.scope.current = None;
        let _cut = self.config_sha256.map(|_| authority_lock(self.deployment)).transpose()?;
        let mut owner = self.scope.owner.lock().map_err(|_| ExecutionError::Order)?;
        Self::live(
            self.deployment,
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
            self.deployment,
            &owner,
            &self.scope.key,
            &self.scope.key_digest,
            self.config_sha256,
        )?;
        // Both owners remain fenced through the actual effect. A Host that
        // prepares bytes inside the fence can resample expiry/currentness at
        // the last cut without reentering the owner lock.
        let current = || {
            Self::live(
                self.deployment,
                &owner,
                &self.scope.key,
                &self.scope.key_digest,
                self.config_sha256,
            )
        };
        let dispatched = dispatch(&step.sha256, &current);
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
        self.effect(Stage::Spent, Stage::CreateMarked, intent, |mark, _| {
            dispatch(mark)
        })
    }
    pub fn start<T>(
        &mut self,
        intent: &str,
        dispatch: impl FnOnce(&str) -> std::io::Result<T>,
    ) -> std::result::Result<(String, std::io::Result<T>), ExecutionError> {
        self.effect(Stage::Created, Stage::StartMarked, intent, |mark, _| {
            dispatch(mark)
        })
    }

    /// One-init release. The intent binds the checked Held cut and task
    /// metadata, not a pre-materialized frame. Preparation starts only after
    /// the once-only mark was durably acknowledged. Check the receiver again,
    /// then sample Campaign eligibility at the last cut; both owners remain
    /// locked through the synchronous write. Any failure is non-rearmable.
    pub fn first_frame<P, T>(
        &mut self,
        intent: &str,
        mut check_receiver: impl FnMut() -> std::io::Result<()>,
        prepare: impl FnOnce(&str) -> std::io::Result<P>,
        write: impl FnOnce(P) -> std::io::Result<T>,
    ) -> std::result::Result<(String, std::io::Result<T>), ExecutionError> {
        self.effect(Stage::Running, Stage::Held, intent, |mark, current| {
            check_receiver()?;
            let frame = prepare(mark)?;
            check_receiver()?;
            current().map_err(std::io::Error::other)?;
            write(frame)
        })
    }

    /// Read back the fixed protected observer archive, not a launcher-supplied
    /// success flag, path or digest. No sibling experiment or production export
    /// is opened by this interface. No new effects follow a lost acknowledgment.
    pub fn retire_one_init(&mut self) -> std::result::Result<String, ExecutionError> {
        let attempt = retirement_archive(self.deployment, &self.scope.key)?;
        self.retire_one_init_with(|leaf| read_retirement_member(&attempt, leaf))
    }

    fn retire_one_init_with(
        &mut self,
        read: impl FnMut(&str) -> Result<Vec<u8>>,
    ) -> std::result::Result<String, ExecutionError> {
        let Some((Stage::Held, previous)) = self.scope.current.take() else {
            return Err(ExecutionError::Order);
        };
        let mut owner = self.scope.owner.lock().map_err(|_| ExecutionError::Order)?;
        let history = owner
            .store
            .controlled_builder_steps(&self.scope.key, &self.scope.key_digest)?;
        use retirement::hosted::Selection;
        let proof_digest =
            match retirement::hosted::selection(self.deployment, &self.scope.key, self.host_document)? {
                Selection::Hosted(selected) => {
                    retirement::hosted::check(&self.scope.key, &previous, &history, &selected, read)
                        .map(|checked| checked.digest)
                }
                Selection::Inert(placement) => retirement::check(
                    &self.scope.key,
                    &previous,
                    &history,
                    &placement["unmounted_root"],
                    ONE_INIT_RETIREMENT_SCHEMA,
                    read,
                ),
            }?;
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
