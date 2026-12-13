//! The private selected Host job and the distinct, task-free FD3 relay.
pub(super) mod accounting;
mod provider;
mod staging;
pub(super) mod tool;
mod workspace;

pub(super) use staging::{Volumes, WorkspaceAccess, observe_workspace, open_workspace, workspace_absent_from_view};
#[cfg(test)]
pub(crate) use workspace::{stage_fixture, write_seed_fixture};
pub(super) use workspace::{
    BYTES as WORKSPACE_BYTES, CandidateDigests, FROZEN_SOURCE, INODES as WORKSPACE_INODES,
    PENDING_SOURCE, inspect_candidate, retain_candidate,
};
pub(crate) use workspace::{VerifiedSeed, copy_frozen_for_gate_a};

use super::observe::sealed_relay;
use super::pipe::RelayInput;
use super::receiver::Frame;
use super::resources::{protected, read_private};
use super::selection::Selection;
use super::{InitGeneration, InputIdentity, OciPlan, invalid};
use crate::pi_docker::{Host, Job, coding};
use slice_campaign_identity::ControlledAttemptKey;
use std::{
    io,
    path::{Component, PathBuf},
    time::Instant,
};

// The selected single-attempt Codex subscription attachment's bound.
pub(super) const MAX_PROVIDER_REQUESTS: u32 = 12;
const JOB_LIMIT: u64 = 1024 * 1024;

pub(super) struct HostedJob {
    job: Job,
    task_path: PathBuf,
    task_selection: coding::OneInitTask,
    attachment: Option<provider::Attachment>,
}

impl HostedJob {
    /// The Job itself is data pinned by the selected Host document. Parsing it
    /// neither opens the protected task source nor creates a Host capability.
    pub(super) fn load(
        selected: &Selection,
        plan: &OciPlan,
        key: &ControlledAttemptKey,
    ) -> io::Result<Self> {
        Self::read_selected(selected, plan, key, false)
    }

    /// Launcher-only cold preflight. This proves no access or authority. The
    /// observer never opens the separate attachment, even for nonsecret checks.
    pub(super) fn load_for_dispatch(
        selected: &Selection,
        plan: &OciPlan,
        key: &ControlledAttemptKey,
    ) -> io::Result<Self> {
        Self::read_selected(selected, plan, key, true)
    }

    fn read_selected(
        selected: &Selection,
        plan: &OciPlan,
        key: &ControlledAttemptKey,
        check_provider: bool,
    ) -> io::Result<Self> {
        let binding_pin = if check_provider {
            Some(selected.hosted_provider_binding_sha256()
                .ok_or_else(|| invalid("hosted launch has no selected nonsecret provider binding"))?)
        } else {
            None
        };
        let job_sha = selected
            .hosted_job_sha256()
            .filter(|_| plan.is_hosted())
            .ok_or_else(|| invalid("no selected hosted job"))?;
        protected(plan.allocation(), 0o700)?;
        let bytes = read_private(&plan.allocation().join("hosted-job.json"), JOB_LIMIT)?;
        if crate::digest(&bytes) != job_sha {
            return Err(invalid("hosted job changed after selection"));
        }
        let job: Job =
            serde_json::from_slice(&bytes).map_err(|_| invalid("invalid selected hosted job"))?;
        let profile = job
            .coding
            .as_ref()
            .filter(|p| p.schema == coding::HOSTED_BATTERY_PROFILE)
            .ok_or_else(|| invalid("selected job is not the hosted coding profile"))?;
        let provider = profile
            .provider
            .as_ref()
            .ok_or_else(|| invalid("hosted provider plan absent"))?;
        let task_path = &provider.task.path;
        let task_parent = task_path
            .parent()
            .filter(|_| task_path.file_name().is_some())
            .ok_or_else(|| invalid("selected task has no source owner directory"))?;
        if job.job_id != key.attempt_id
            || job.state_dir != plan.allocation().join("pi-host")
            || job.receiver.is_some()
            || !task_path.is_absolute()
            || task_path
                .components()
                .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
            || task_path.starts_with(&job.state_dir)
            || provider.task.sha256 != key.task_sha256
            || !provider.allow_shell
            || provider.allow_background
        {
            return Err(invalid(
                "selected hosted job crosses attempt or task metadata",
            ));
        }
        let scope = plan.deployment_scope();
        if scope == slice_campaign::controlled_builder_admission::direct_runc::DeploymentScope::A11h
            && task_path.as_os_str() != "/var/lib/work-engine/a11h/a11h-task-owner/task.md"
        {
            return Err(invalid("protected task source crosses A11h deployment scope"));
        }
        let attachment = binding_pin
            .map(|pin| provider::Attachment::load(scope, plan.allocation(), pin, provider))
            .transpose()?;
        let provider_owner = attachment.as_ref().map(provider::Attachment::owner_directory);
        if provider_owner.is_some_and(|dir| provider::overlaps(dir, task_parent)) {
            return Err(invalid("protected provider and task sources overlap"));
        }
        // Public inputs must not name the sources or scan their protected
        // directories. Neither source leaf is opened or canonicalized here.
        for tree in [&job.runtime, &job.workspace, &provider.lane.pi_config]
            .into_iter()
            .chain(profile.toolchain.iter())
        {
            let root = tree.root.canonicalize()?;
            if task_path.starts_with(&root)
                || provider_owner.is_some_and(|dir| provider::overlaps(dir, &root))
            {
                return Err(invalid("protected source overlaps a public input tree"));
            }
        }
        for input in [
            &job.authority,
            &job.packet,
            &job.docker,
            &job.runtime.manifest,
            &job.workspace.manifest,
            &profile.shim,
            &provider.catalog,
            &provider.stream_adapter,
            &provider.lane.pi_config.manifest,
        ]
        .into_iter()
        .chain(profile.toolchain.iter().map(|tree| &tree.manifest))
        .chain(profile.acceptance.iter())
        .chain(
            provider
                .failover
                .iter()
                .flat_map(|f| std::iter::once(&f.policy).chain(f.observation.iter())),
        ) {
            let path = input.path.canonicalize()?;
            if input.sha256 == key.task_sha256 || path.starts_with(task_parent)
                || provider_owner.is_some_and(|dir| path.starts_with(dir))
            {
                return Err(invalid("public Host input crosses protected source custody"));
            }
        }
        // Inspect only the protected task directory; the leaf may not yet
        // exist. Never make an absent task a startup/Ready failure.
        protected(task_parent, 0o700)?;
        let task_path = task_path.clone();
        let task_selection =
            coding::OneInitTask::selected(key, selected.schedule().launch_until_ms, true)
                .map_err(invalid)?;
        Ok(Self {
            job,
            task_path,
            task_selection,
            attachment,
        })
    }

    pub(super) fn input_digest(&self) -> io::Result<String> {
        Ok(crate::digest(&serde_json::to_vec(&self.job)?))
    }

    /// All mutable Host state can include conversation-derived data. Admit
    /// only inside independently owned bounded volatile state, before overlaying
    /// the receiver's separate writable spool. Does not start the relay.
    pub(super) fn admit(self, plan: &OciPlan) -> io::Result<HostedRelay> {
        let attachment = self.attachment.ok_or_else(|| invalid("hosted dispatch has no selected provider attachment"))?;
        let mut staging = staging::Staging::fresh(plan)?;
        let seed = staging.stage_workspace(plan, &self.job.workspace)?;
        let host = Host::admit_one_init_relay(self.job, self.task_selection, &seed)
            .map_err(|_| invalid("selected one-init Host admission refused"))?;
        staging.mount_spool(plan)?;
        Ok(HostedRelay {
            host,
            staging,
            task_path: self.task_path,
            attachment: Some(attachment),
        })
    }
}

pub(super) struct HostedRelay {
    host: Host,
    staging: staging::Staging,
    task_path: PathBuf,
    attachment: Option<provider::Attachment>,
}

impl HostedRelay {
    pub(super) fn before_entry(&mut self, plan: &OciPlan) -> io::Result<()> {
        self.staging.before_entry(plan)
    }

    pub(super) fn check_mounts(&self, plan: &OciPlan) -> io::Result<()> {
        self.staging.recheck(plan)
    }

    // Only the live Campaign Create callback calls this. It reads neither the
    // task nor the network. The relay still cannot egress before exact FD0.
    pub(super) fn bind_provider_for_create(&mut self) -> io::Result<()> {
        let attachment = self.attachment.take().ok_or_else(|| invalid("provider attachment already consumed"))?;
        self.host.bind_hosted_transport(Box::new(attachment.transport()?))
            .map_err(|_| invalid("selected hosted transport admission refused"))?;
        if !self.host.one_init_transport_bound() {
            return Err(invalid("selected hosted job has no fenced transport"));
        }
        Ok(())
    }

    pub(super) fn finish_provider_accounting(&mut self, deadline: Instant) -> io::Result<bool> {
        self.host
            .coding_hosted_finish_one_init(deadline)
            .map_err(|_| invalid("one-init provider accounting could not be reconciled"))
    }

    pub(super) fn record_accounting(
        &self,
        archive: &std::fs::File,
        release_sha256: &str,
        frame_sha256: &str,
        frame_bytes: usize,
    ) -> io::Result<()> {
        let ledger = self
            .host
            .one_init_accounting()
            .map_err(|_| invalid("settled one-init provider accounting unavailable"))?;
        accounting::record(archive, ledger, release_sha256, frame_sha256, frame_bytes)
    }

    /// Natural settlement only. Drop the joined Host before ordinary unmounts.
    pub(super) fn dispose_retired(
        self,
        plan: &OciPlan,
        allocation: &std::fs::File,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        let Self { host, staging, .. } = self;
        drop(host);
        staging.dispose_retired(plan, allocation, check).map(drop)
    }

    pub(super) fn bind_release(
        &mut self,
        fence: &slice_campaign::controlled_builder_admission::direct_runc::RelayEffectFence,
        session: &str,
        deadline_ms: u64,
        frame_sha256: &str,
        frame_bytes: usize,
    ) -> io::Result<()> {
        fence.while_current(|| Ok(()))?;
        self.host
            .bind_one_init_release(session, deadline_ms, frame_sha256, frame_bytes)
            .map_err(|_| invalid("selected Host release binding refused"))
    }

    /// Called only by the prepare callback of `Execution::first_frame` after
    /// its durable one-use mark. No other method reads the source's leaf.
    pub(super) fn first_frame(
        &self,
        key: &ControlledAttemptKey,
        session: String,
        deadline_ms: u64,
    ) -> io::Result<Frame> {
        let parent = self
            .task_path
            .parent()
            .ok_or_else(|| invalid("protected source directory absent"))?;
        let owner = protected(parent, 0o700)?;
        let name = self
            .task_path
            .file_name()
            .ok_or_else(|| invalid("protected source leaf absent"))?;
        let bytes = read_private(
            &super::resources::fd_path(&owner).join(name),
            key.task_byte_bound,
        )?;
        Frame::from_authorized_task(key, session, deadline_ms, bytes, true)
    }

    pub(super) fn tick(
        &mut self,
        actuator: &mut tool::Actuator<'_>,
        writer: &mut RelayInput,
        init: &InitGeneration,
        identity: InputIdentity,
        check: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        check()?;
        let fence = actuator.fence;
        fence.while_current(|| Ok(()))?;
        self.host
            .coding_io_tick_read(actuator, &mut |bytes| {
                Ok(writer.send(bytes, |write| {
                    check()?;
                    fence.while_current(|| {
                        sealed_relay(init.pid, identity)?;
                        write()
                    })
                })?)
            })
            .map_err(|_| invalid("hosted FD3 relay refused"))?;
        Ok(())
    }
}
