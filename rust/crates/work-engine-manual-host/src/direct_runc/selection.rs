use super::observe::PolicyPin;
use super::resources::workspace_tool::ToolRoot;
use super::resources::{PlacementPin, checked_group, fd_path, is_sha, read_private};
use super::successor;
use super::{DirectoryIdentity, HandoffSchedule, OciPlan, ResourcePins, invalid, within};
use serde::{Deserialize, Serialize};
use slice_campaign::controlled_builder_admission::direct_runc::DeploymentScope;
use slice_campaign_identity::ControlledAttemptKey;
use std::fs::File;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(super) const MAX_RUN_MS: u64 = 60_000;
const A11H_MAX_RUN_MS: u64 = 1_800_000;
const MAX_CLEANUP_EXTENSION_MS: u64 = 180_000;

fn run_limit_ms(scope: DeploymentScope) -> u64 {
    match scope {
        DeploymentScope::Legacy => MAX_RUN_MS,
        DeploymentScope::A11h => A11H_MAX_RUN_MS,
    }
}

fn valid_max_run(scope: DeploymentScope, limit: u64) -> bool {
    (1000..=run_limit_ms(scope)).contains(&limit)
}

#[cfg(test)]
#[test]
fn a11h_run_window_does_not_expand_legacy_or_cleanup() {
    assert!(valid_max_run(DeploymentScope::Legacy, 60_000));
    assert!(!valid_max_run(DeploymentScope::Legacy, 60_001));
    assert!(valid_max_run(DeploymentScope::A11h, 1_800_000));
    assert!(!valid_max_run(DeploymentScope::A11h, 1_800_001));
    assert!(!valid_max_run(DeploymentScope::A11h, 999));
    let mut window = HandoffSchedule {
        start_at_ms: 100,
        launch_until_ms: 1_800_000 + 190,
        max_run_ms: 1_800_000,
        cleanup_until_ms: 1_800_000 + 190 + MAX_CLEANUP_EXTENSION_MS,
    };
    assert_eq!(window.launch_deadline(100).unwrap(), 1_800_100);
    assert!(window.check_reconcile_time(window.cleanup_until_ms + 1).is_err());
    window.launch_until_ms -= 100;
    assert!(window.launch_deadline(100).is_err());
}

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
    continuation: Option<super::prepare::continuation::ExecutionBasis>,
    successor_hold_sha256: Option<String>,
    hosted_job_sha256: Option<String>,
    hosted_provider_binding_sha256: Option<String>,
    observer_executable_sha256: Option<String>,
    pub(super) workspace_tool_root: Option<ToolRoot>,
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
    successor_hold_sha256: Option<String>,
    workspace_tool_root: Option<ToolRoot>,
}

impl Selection {
    pub(super) fn parse(raw: &[u8], attempt: &ControlledAttemptKey) -> io::Result<(Self, OciPlan)> {
        Self::parse_in(DeploymentScope::Legacy, raw, attempt)
    }

    pub(super) fn parse_in(scope: DeploymentScope, raw: &[u8], attempt: &ControlledAttemptKey) -> io::Result<(Self, OciPlan)> {
        let host: Self = serde_json::from_slice(raw)?;
        let s = host.schedule();
        if !scope.matches_host_schema(host.schema.into()) || !matches!(
            (
                host.schema,
                host.continuation.is_some(),
                host.successor_hold_sha256.as_deref(),
                host.hosted_job_sha256.as_deref(),
                host.observer_executable_sha256.as_deref(),
                host.workspace_tool_root.is_some(),
            ),
            (2, false, None, None, None, false)
                | (3, true, None, None, None, false)
                | (4, true, Some(successor::HOLD_SHA), None, None, false)
                | (5 | 6, false, None, Some(_), Some(_), true)
        ) || (host.is_successor() && !successor::schedule_shape(attempt, s))
            || host.hosted_provider_binding_sha256.as_deref().is_some_and(|pin| {
                !matches!(host.schema, 5 | 6) || !is_sha(pin)
            })
            || (scope == DeploymentScope::A11h && host.hosted_provider_binding_sha256.is_none())
            || !valid_max_run(scope, s.max_run_ms)
            || s.launch_until_ms >= u64::try_from(attempt.expires_at_unix_ms).map_err(invalid)?
            || s.cleanup_until_ms.saturating_sub(s.launch_until_ms) > MAX_CLEANUP_EXTENSION_MS
            || !is_sha(&host.cleanup_document_sha256)
            || host.unmounted_root.mount_id == host.resources.root.mount_id
        {
            return Err(invalid("invalid or crossed direct Host selection"));
        }
        let plan = if let Some(job) = &host.hosted_job_sha256 {
            if !is_sha(job) || !host.observer_executable_sha256().is_some_and(is_sha) {
                return Err(invalid("hosted Builder job or D7 observer is not content pinned"));
            }
            super::receiver::Frame::check_hosted_task(attempt)?;
            match scope {
                DeploymentScope::Legacy => OciPlan::project_hosted(attempt.clone(), Path::new(scope.base()), host.resources.clone(), s)?,
                DeploymentScope::A11h => OciPlan::project_a11h(attempt.clone(), host.resources.clone(), s)?,
            }
        } else {
            super::receiver::Frame::check_task(attempt)?;
            OciPlan::project(attempt.clone(), Path::new(scope.base()), host.resources.clone(), s)?
        };
        if plan.is_hosted()
            && !super::resources::AttemptImage::selected(true).matches_pins(&host.resources)
        {
            return Err(invalid(
                "Host selection crosses the exact prepared image profile",
            ));
        }
        if let Some(root) = &host.workspace_tool_root {
            root.check_selection(scope, &host.resources)?;
        }
        host.policy.validate(plan.selected_conversion_sha256())?;
        Ok((host, plan))
    }

    pub(super) fn scope(&self) -> DeploymentScope {
        if self.schema == 6 { DeploymentScope::A11h } else { DeploymentScope::Legacy }
    }

    pub(super) fn run_limit_ms(&self) -> u64 {
        run_limit_ms(self.scope())
    }

    pub(super) fn check_preparation(
        &self,
        key: &ControlledAttemptKey,
        prebuild_sha256: &str,
    ) -> io::Result<String> {
        let launcher = super::prepare::check_selection(
            key,
            self,
            prebuild_sha256,
            &self.prepared_host_sha256,
            self.continuation.as_ref(),
        )?;
        if self
            .observer_executable_sha256()
            .is_some_and(|observer| observer != launcher)
        {
            return Err(invalid("D7 observer does not match the prepared Host closure"));
        }
        Ok(launcher)
    }

    pub(super) fn hosted_job_sha256(&self) -> Option<&str> {
        self.hosted_job_sha256.as_deref()
    }

    pub(super) fn hosted_provider_binding_sha256(&self) -> Option<&str> {
        self.hosted_provider_binding_sha256.as_deref()
    }

    pub(super) fn observer_executable_sha256(&self) -> Option<&str> {
        self.observer_executable_sha256.as_deref()
    }

    pub(super) fn typed_continuation(&self) -> bool {
        self.continuation.is_some()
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

    pub(super) fn is_successor(&self) -> bool {
        self.successor_hold_sha256.is_some()
    }

    pub(super) fn cleanup_sha256(&self) -> &str {
        &self.cleanup_document_sha256
    }

    pub(super) fn dispatch_paths(&self) -> successor::DispatchPaths {
        if self.is_successor() {
            successor::NEXT
        } else {
            successor::FIRST
        }
    }

    pub(super) fn cleanup(&self, plan: &OciPlan, allocation: &File) -> io::Result<()> {
        let raw = read_private(&fd_path(allocation).join(self.dispatch_paths().grant), 8192)?;
        self.check_cleanup_bytes(plan, allocation, &raw)?;
        self.schedule().check_reconcile_time(wall()?)
    }

    pub(super) fn check_cleanup_bytes(
        &self,
        plan: &OciPlan,
        allocation: &File,
        raw: &[u8],
    ) -> io::Result<()> {
        let grant = self.cleanup_projection(plan, raw)?;
        if DirectoryIdentity::observe(allocation)? != grant.allocation
            || DirectoryIdentity::observe(&super::resources::protected(plan.allocation(), 0o700)?)?
                != grant.allocation
        {
            return Err(invalid("no exact and current separate cleanup allocation"));
        }
        Ok(())
    }

    fn cleanup_projection(&self, plan: &OciPlan, raw: &[u8]) -> io::Result<Cleanup> {
        let grant: Cleanup = serde_json::from_slice(raw)?;
        let schedule = self.schedule();
        if crate::digest(raw) != self.cleanup_document_sha256
            || grant.schema
                != match (self.is_successor(), plan.is_hosted()) {
                    (true, false) => 2,
                    (false, true) => 3,
                    _ => 1,
                }
            || grant.successor_hold_sha256 != self.successor_hold_sha256
            || grant.workspace_tool_root != self.workspace_tool_root
            || grant.attempt_id != plan.attempt_id()
            || (grant.begin_ms, grant.end_ms) != (schedule.start_at_ms, schedule.cleanup_until_ms)
            || grant.root != self.resources.root
            || grant.output != self.resources.output
            || grant.cli != self.placement.cli_dir
            || grant.workload_parent != self.placement.workload_parent
        {
            return Err(invalid("no exact and current separate cleanup grant"));
        }
        Ok(grant)
    }

    pub(super) fn check_workspace_tool_mount(&self, plan: &OciPlan) -> io::Result<()> {
        match (&self.workspace_tool_root, plan.is_hosted()) {
            (Some(root), true) => root.check_keeper_view(plan.deployment_scope(), plan.allocation()),
            (None, false) => Ok(()),
            _ => Err(invalid("workspace-tool mount crosses the selected route")),
        }
    }

    pub(super) fn cli(&self) -> io::Result<File> {
        checked_group(&self.placement.cli_cgroup, &self.placement.cli_dir)
    }

    pub(super) fn cleanup_clock(&self, budget: Instant) -> io::Result<()> {
        within(budget)?;
        self.schedule().check_reconcile_time(wall()?)
    }
}

#[cfg(test)]
#[test]
#[ignore = "uses the exact archived preparation and predecessor via an offline Python projection"]
fn successor_consumes_exact_archive_projection_without_crossing_grants_or_mount_views() {
    let path = std::env::var_os("WORK_ENGINE_DIRECT_RUNC_SUCCESSOR_FIXTURE")
        .expect("exact offline fixture path");
    let path = std::path::PathBuf::from(path);
    let read = |n: &str| std::fs::read(path.join(n)).unwrap();
    let decode_key = |n| serde_json::from_slice::<ControlledAttemptKey>(&read(n)).unwrap();
    let key = decode_key("successor-key.json");
    let previous = decode_key("predecessor-key.json");
    let host = read("successor-host.json");
    let old_host = read("predecessor-host.json");
    let grant = read("successor-grant.json");
    let old_grant = read("predecessor-grant.json");
    assert_eq!(crate::digest(&host), key.host_selection_sha256);
    assert_eq!(crate::digest(&old_host), previous.host_selection_sha256);
    assert_eq!(key.attempt_id, previous.attempt_id);
    assert_ne!(key.approval_sha256, previous.approval_sha256);
    assert_ne!(key.host_selection_sha256, previous.host_selection_sha256);
    assert_ne!(crate::digest(&grant), crate::digest(&old_grant));
    let (selected, plan) = Selection::parse(&host, &key).unwrap();
    let (predecessor, old_plan) = Selection::parse(&old_host, &previous).unwrap();
    assert_eq!(selected.dispatch_paths().grant, successor::NEXT.grant);
    assert_eq!(predecessor.dispatch_paths().grant, successor::FIRST.grant);
    let grant = selected.cleanup_projection(&plan, &grant).unwrap();
    assert_eq!(grant.allocation.mount_id, 4618); // FD must be opened after setns.
    let old = predecessor
        .cleanup_projection(&old_plan, &old_grant)
        .unwrap();
    assert_eq!(grant.allocation, old.allocation); // No replacement preparation.
    assert!(selected.cleanup_projection(&plan, &old_grant).is_err());
    assert!(Selection::parse(&host, &previous).is_err());
    let outside: DirectoryIdentity = serde_json::from_slice(&read("outside.json")).unwrap();
    let keeper_unmounted = selected.unmounted_root;
    let keeper_mounted = selected.resources.root;
    assert_eq!(
        (outside.device, outside.inode),
        (keeper_unmounted.device, keeper_unmounted.inode)
    );
    assert_eq!(
        (
            outside.mount_id,
            keeper_unmounted.mount_id,
            keeper_mounted.mount_id
        ),
        (32, 4367, 4368)
    );
    assert_ne!(outside, keeper_unmounted);
    let mut wrong: serde_json::Value = serde_json::from_slice(&host).unwrap();
    wrong["successor_hold_sha256"] = serde_json::json!("a".repeat(64));
    assert!(Selection::parse(&serde_json::to_vec(&wrong).unwrap(), &key).is_err());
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
