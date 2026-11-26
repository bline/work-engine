//! Independent Host selection of the closed, task-free A11 entry. No
//! qualification grant, fixture binding, locator, or task bytes are accepted.
use super::super::BuilderHeldRecord;
use super::*;
use crate::pi_docker::init_only_ready::Recipe;
use serde::Serialize;
use slice_campaign::controlled_builder_admission::{ControlledAttemptKey, ScopedExecution};
use slice_campaign_identity::{Baseline, CampaignIdentity};
use std::{
    path::{Component, PathBuf},
    time::Duration,
};

const PROFILE: &str = "/etc/work-engine/controlled-builder/host.json";
const PROFILE_LIMIT: u64 = 160 * 1024;

/// Closed Server job identity selected by the Host independently of the
/// Campaign approval and request. Deliberately has no execution options or
/// locator. All run-scoped values, not just its digest, must match Campaign.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Job {
    route: Route,
    root_id: String,
    identity: CampaignIdentity,
    approval_id: String,
    attempt_id: String,
    operation_id: String,
    objective_sha256: String,
    baseline: Baseline,
    task_sha256: String,
    task_byte_bound: u64,
}

#[derive(Deserialize, Serialize)]
enum Route {
    #[serde(rename = "work-engine.a11.controlled-builder-held.v1")]
    A11ControlledBuilderHeld,
}

impl Job {
    fn sha256(&self) -> Result<String> {
        campaign_digest(&json!(self)).map_err(invalid)
    }

    fn check(&self, key: &ControlledAttemptKey) -> Result<()> {
        if self.root_id != key.root_id
            || self.identity != key.identity
            || self.approval_id != key.approval_id
            || self.attempt_id != key.attempt_id
            || self.operation_id != key.operation_id
            || self.objective_sha256 != key.objective_sha256
            || self.baseline != key.baseline
            || self.task_sha256 != key.task_sha256
            || self.task_byte_bound != key.task_byte_bound
            || self.sha256()? != key.server_job_sha256
        {
            return refuse("protected Host job differs from the exact Campaign attempt");
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Profile {
    schema_version: u32,
    job: Job,
    controller_path: PathBuf,
    capture_root: PathBuf,
    capture_root_device_be: [u8; 8],
    capture_root_inode_be: [u8; 8],
    runtime: NaturalExitSelection,
    serving_sha256: String,
    recipe: Recipe,
    recipe_sha256: String,
    image_manifest_utf8: String,
    image_config_utf8: String,
    commissioning_utf8: String,
}

/// Produced only by the fixed, protected Host loader, not by deserializing a
/// public key. `verify_attempt` is a bounded in-memory veto under Campaign's
/// gate. Possessing this selection is not authority to spend or enter.
pub struct ProtectedBuilderSelection {
    profile: Profile,
    sha256: String,
}

fn strict_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && PathBuf::from_iter(path.components()).as_os_str() == path.as_os_str()
        && path.file_name().is_some()
}

fn protected_profile(path: &Path) -> Result<Vec<u8>> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 || !strict_absolute(path) {
        return refuse("missing protected A11 Host selection custody");
    }
    for dir in path.ancestors().skip(1) {
        super::super::authority::directory(dir)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let before = file.metadata()?;
    if !before.is_file()
        || before.uid() != 0
        || before.nlink() != 1
        || before.mode() & 0o7177 != 0
        || !(1..=PROFILE_LIMIT).contains(&before.len())
    {
        return refuse("A11 Host profile is not a bounded protected file");
    }
    let identity = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mode(),
            m.uid(),
            m.nlink(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    let mut bytes = Vec::new();
    (&file).take(PROFILE_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != before.len()
        || identity(&before) != identity(&file.metadata()?)
        || identity(&before) != identity(&fs::symlink_metadata(path)?)
    {
        return refuse("A11 Host profile changed while reading");
    }
    Ok(bytes)
}

impl ProtectedBuilderSelection {
    /// Local protected startup only. No request may supply a path or bytes.
    /// This opens no runtime socket, captures no task and makes no writes.
    pub fn load() -> Result<Self> {
        let raw = protected_profile(Path::new(PROFILE))?;
        let profile: Profile = serde_json::from_slice(&raw)?;
        profile.check_static()?;
        let selected = Self {
            profile,
            sha256: crate::digest(&raw),
        };
        selected.preflight()?;
        Ok(selected)
    }

    pub fn verify_attempt(&self, key: &ControlledAttemptKey) -> Result<()> {
        key.validate().map_err(invalid)?;
        if self.sha256 != key.host_selection_sha256 {
            return refuse("protected Host selection is not the one committed by Campaign");
        }
        self.profile.job.check(key)
    }

    pub(in crate::pi_docker::init_only_ready::acquisition) fn recipe_sha256(&self) -> &str {
        &self.profile.recipe_sha256
    }

    pub(in crate::pi_docker::init_only_ready::acquisition) fn serving_sha256(&self) -> &str {
        &self.profile.serving_sha256
    }

    pub(in crate::pi_docker::init_only_ready::acquisition) fn check_capture_root(
        &self,
        root: &Path,
    ) -> Result<()> {
        let p = &self.profile;
        if root != p.capture_root {
            return refuse("A11 acquisition is not using the selected capture root");
        }
        for dir in root.ancestors() {
            super::super::authority::directory(dir)?;
        }
        let m = super::super::super::custody::check_root(root)?.metadata()?;
        if (m.dev().to_be_bytes(), m.ino().to_be_bytes())
            != (p.capture_root_device_be, p.capture_root_inode_be)
        {
            return refuse("A11 capture root differs from the protected selection");
        }
        Ok(())
    }

    pub(in super::super) fn scope(
        &self,
        docker: &Endpoint,
        tasks: &Endpoint,
    ) -> Result<super::super::authority::Scope> {
        let scope = self.profile.commissioning(docker, tasks)?;
        scope.check(docker, tasks)?;
        Ok(scope)
    }

    /// Only readbacks; it is safe to repeat outside Campaign's no-I/O gate.
    pub(in crate::pi_docker) fn preflight(&self) -> Result<()> {
        let p = &self.profile;
        let deadline = Instant::now() + Duration::from_secs(10);
        self.check_capture_root(&p.capture_root)?;
        let (docker, tasks) = p.runtime.endpoints()?;
        let mut source = p.source(&docker)?;
        source.preflight(&docker, deadline)?;
        source.serving(&docker, deadline)?;
        tasks.check_path()?;
        self.scope(&docker, &tasks)?;
        within(deadline)
    }

    /// A protected, task-free scope; neither profile pins nor an operation
    /// path can construct the Campaign writer. No caller source or locator.
    pub(in crate::pi_docker) fn run(
        &self,
        writer: &mut ScopedExecution,
    ) -> Result<BuilderHeldRecord> {
        self.verify_attempt(writer.key())?;
        let p = &self.profile;
        let (docker, tasks) = p.runtime.endpoints()?;
        self.scope(&docker, &tasks)?;
        let n = &p.runtime.natural;
        let mut attempt = Attempt::new(
            &docker,
            n.docker_pid,
            &n.authority_sha256,
            &tasks,
            &n.runtime,
            &n.oci,
            &n.curl_sha256,
            n.trusted_gid0,
        )?;
        attempt.image = Some(super::super::ImageMetadata::read(
            &p.recipe.startup,
            p.image_manifest_utf8.as_bytes().to_vec(),
            p.image_config_utf8.as_bytes().to_vec(),
        )?);
        let mut source = p.source(&docker)?;
        super::super::run_mode(
            super::super::super::Admission::Builder {
                writer,
                selection: self,
            },
            &p.capture_root,
            &docker,
            &p.recipe,
            &mut source,
            Some(attempt),
            super::super::KernelTask::open,
            super::super::observe_builder,
        )?
        .ok_or_else(|| invalid("controlled Builder Held was not established"))
    }
}

impl Profile {
    fn source<'a>(&'a self, docker: &'a Endpoint) -> Result<StockSource<'a>> {
        Ok(StockSource {
            digest: &self.runtime.controller_sha256,
            serving: self.runtime.serving()?,
            docker,
            docker_pid: self.runtime.natural.docker_pid,
            root: &self.capture_root,
            controller: &self.controller_path,
        })
    }

    fn check_static(&self) -> Result<()> {
        let host = &self.runtime;
        if self.schema_version != 1
            || !strict_absolute(&self.controller_path)
            || !strict_absolute(&self.capture_root)
            || self.capture_root_inode_be == [0; 8]
            || !full_hex(&host.controller_sha256)
            || !full_hex(&host.natural.curl_sha256)
            || !host.natural.oci.check()
            || self.recipe.digest().map_err(invalid)? != self.recipe_sha256
            || host.serving_sha256()? != self.serving_sha256
            || !full_hex(&host.docker_sha256)
            || host.docker_boot == [0; 16]
            || host.docker_ticks == [0; 8]
            || host.natural.docker_pid <= 1
        {
            return refuse("invalid protected A11 recipe, serving or capture selection");
        }
        super::super::ImageMetadata::read(
            &self.recipe.startup,
            self.image_manifest_utf8.as_bytes().to_vec(),
            self.image_config_utf8.as_bytes().to_vec(),
        )?;
        let (docker, tasks) = host.endpoints()?;
        self.commissioning(&docker, &tasks)?;
        Ok(())
    }

    fn commissioning(
        &self,
        docker: &Endpoint,
        tasks: &Endpoint,
    ) -> Result<super::super::authority::Scope> {
        super::super::authority::Scope::selected_builder(
            &self.commissioning_utf8,
            &self.runtime.natural.authority_sha256,
            &self.job.attempt_id,
            &self.job.operation_id,
            &self.serving_sha256,
            &boot_key(&self.runtime.docker_boot),
            docker,
            tasks,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slice_campaign_identity::CampaignRevision;

    #[test]
    fn independently_selected_job_refuses_crossed_metadata_and_request_options() {
        let mut job: Job = serde_json::from_value(json!({
            "route": "work-engine.a11.controlled-builder-held.v1",
            "rootId": "fixture",
            "identity": {
                "runId": "run", "sliceNumber": 1, "attemptId": "builder", "planVersion": "fixture",
            },
            "approvalId": "approved",
            "attemptId": "a".repeat(64),
            "operationId": "b".repeat(64),
            "objectiveSha256": "c".repeat(64),
            "baseline": {
                "acceptedCommit": "1".repeat(40), "acceptedTree": "2".repeat(40),
                "interSliceCommit": "1".repeat(40),
            },
            "taskSha256": "d".repeat(64), "taskByteBound": 4096,
        }))
        .unwrap();
        let key = ControlledAttemptKey {
            root_id: job.root_id.clone(),
            identity: job.identity.clone(),
            revision: CampaignRevision::new("1".repeat(64)).unwrap(),
            objective_sha256: job.objective_sha256.clone(),
            baseline: job.baseline.clone(),
            approval_id: job.approval_id.clone(),
            approval_sha256: "e".repeat(64),
            attempt_id: job.attempt_id.clone(),
            operation_id: job.operation_id.clone(),
            server_job_sha256: job.sha256().unwrap(),
            host_selection_sha256: "f".repeat(64),
            task_sha256: job.task_sha256.clone(),
            task_byte_bound: job.task_byte_bound,
            expires_at_unix_ms: 100,
        };
        assert!(job.check(&key).is_ok());
        job.operation_id = "3".repeat(64);
        let mut crossed = key.clone();
        crossed.server_job_sha256 = job.sha256().unwrap();
        assert!(job.check(&crossed).is_err());
        job.operation_id = key.operation_id.clone();
        job.task_byte_bound += 1;
        assert!(job.check(&key).is_err());
        let mut wire = json!(job);
        wire["taskLocator"] = json!("unknown field");
        assert!(serde_json::from_value::<Job>(wire).is_err());
    }
}
