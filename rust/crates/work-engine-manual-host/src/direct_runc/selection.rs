use super::observe::PolicyPin;
use super::resources::{PlacementPin, checked_group, fd_path, is_sha, read_private};
use super::{DirectoryIdentity, HandoffSchedule, OciPlan, ResourcePins, invalid, within};
use serde::{Deserialize, Serialize};
use slice_campaign::controlled_builder_admission::direct_runc::BASE;
use slice_campaign_identity::ControlledAttemptKey;
use std::fs::File;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(super) const MAX_RUN_MS: u64 = 60_000;
const MAX_CLEANUP_EXTENSION_MS: u64 = 180_000;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Schedule {
    start_at_ms: u64,
    launch_until_ms: u64,
    max_run_ms: u64,
    cleanup_until_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    schema: u32,
    schedule: Schedule,
    pub resources: ResourcePins,
    pub placement: PlacementPin,
    pub policy: PolicyPin,
    pub unmounted_root: DirectoryIdentity,
    cleanup_document_sha256: String,
    prepared_host_sha256: String,
}

/// Distinct administrative authority: the approval clock, a receipt, and a
/// Campaign mark do not confer these exact disposal rights on their own.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cleanup {
    schema: u32,
    attempt_id: String,
    begin_ms: u64,
    end_ms: u64,
    root: DirectoryIdentity,
    output: DirectoryIdentity,
    cli: DirectoryIdentity,
    workload_parent: DirectoryIdentity,
    allocation: DirectoryIdentity,
}

impl Selection {
    pub(super) fn parse(raw: &[u8], attempt: &ControlledAttemptKey) -> io::Result<(Self, OciPlan)> {
        let host: Self = serde_json::from_slice(raw)?;
        let s = host.schedule();
        if host.schema != 2
            || s.max_run_ms > MAX_RUN_MS
            || s.max_run_ms < 1000
            || s.launch_until_ms >= u64::try_from(attempt.expires_at_unix_ms).map_err(invalid)?
            || s.cleanup_until_ms.saturating_sub(s.launch_until_ms) > MAX_CLEANUP_EXTENSION_MS
            || !is_sha(&host.cleanup_document_sha256)
            || host.unmounted_root.mount_id == host.resources.root.mount_id
            || super::receiver::Frame::check_task(attempt).is_err()
        {
            return Err(invalid("invalid or crossed direct Host selection"));
        }
        let plan = OciPlan::project(attempt.clone(), Path::new(BASE), host.resources.clone(), s)?;
        host.policy.validate(plan.selected_conversion_sha256())?;
        Ok((host, plan))
    }

    pub(super) fn check_preparation(&self, key: &ControlledAttemptKey) -> io::Result<String> {
        super::prepare::check_selection(
            key,
            &self.resources,
            &self.placement,
            &self.policy,
            &self.unmounted_root,
            &self.prepared_host_sha256,
            self.schedule.cleanup_until_ms,
        )
    }

    pub(super) fn schedule(&self) -> HandoffSchedule {
        let s = self.schedule;
        HandoffSchedule {
            start_at_ms: s.start_at_ms,
            launch_until_ms: s.launch_until_ms,
            max_run_ms: s.max_run_ms,
            cleanup_until_ms: s.cleanup_until_ms,
        }
    }

    pub(super) fn cleanup(&self, plan: &OciPlan, allocation: &File) -> io::Result<()> {
        let raw = read_private(&plan.allocation().join("cleanup-grant.json"), 8192)?;
        let grant: Cleanup = serde_json::from_slice(&raw)?;
        let now = wall()?;
        let schedule = self.schedule();
        if crate::digest(&raw) != self.cleanup_document_sha256
            || grant.schema != 1
            || grant.attempt_id != plan.attempt_id()
            || (grant.begin_ms, grant.end_ms) != (schedule.start_at_ms, schedule.cleanup_until_ms)
            || grant.root != self.resources.root
            || grant.output != self.resources.output
            || grant.cli != self.placement.cli_dir
            || grant.workload_parent != self.placement.workload_parent
            || DirectoryIdentity::observe(allocation)? != grant.allocation
            || DirectoryIdentity::observe(&super::resources::protected(plan.allocation(), 0o700)?)?
                != grant.allocation
        {
            return Err(invalid("no exact and current separate cleanup grant"));
        }
        schedule.check_reconcile_time(now)
    }

    pub(super) fn cli(&self) -> io::Result<File> {
        checked_group(&self.placement.cli_cgroup, &self.placement.cli_dir)
    }

    pub(super) fn cleanup_clock(&self, budget: Instant) -> io::Result<()> {
        within(budget)?;
        self.schedule().check_reconcile_time(wall()?)
    }
}

pub(super) fn wall() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(invalid)?
        .as_millis()
        .try_into()
        .map_err(invalid)
}

pub(super) fn launch_clock(deadline_ms: u64, deadline: Instant) -> io::Result<()> {
    within(deadline)?;
    if wall()? >= deadline_ms {
        return Err(invalid("direct runc wall deadline exceeded"));
    }
    Ok(())
}

pub(super) fn until_wall(end: u64, max_ms: u64) -> io::Result<Instant> {
    let diff = end
        .checked_sub(wall()?)
        .filter(|m| *m > 0 && *m <= max_ms)
        .ok_or_else(|| invalid("direct runc approved interval already ended or outside bound"))?;
    Ok(Instant::now() + Duration::from_millis(diff))
}

pub(super) fn group_empty(dir: &File) -> io::Result<bool> {
    use super::containment::field_read;
    let mut children = false;
    for child in std::fs::read_dir(fd_path(dir))? {
        children |= !child?.file_type()?.is_file();
    }
    let events = field_read(dir, "cgroup.events")?;
    Ok(!children
        && field_read(dir, "cgroup.procs")?.is_empty()
        && field_read(dir, "cgroup.type")? == "domain\n"
        && events
            .lines()
            .filter_map(|r| r.strip_prefix("populated "))
            .collect::<Vec<_>>()
            == ["0"])
}
