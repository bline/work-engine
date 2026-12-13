use super::archive::{self, absent, checked, save, save_json};
use super::containment::Frontier;
#[cfg(test)]
use super::cut::validate_cut;
use super::cut::{checked_cut, require_cut};
use super::hosted::{HostedJob, HostedRelay};
use super::observe::{StdioIdentity, sample_stdio, sealed_relay, stdio};
use super::observer::{self, Client, Reply, SupervisorCut};
use super::pipe::RelayInput;
use super::prepare;
use super::receiver::{Frame, HeldBinding};
use super::resources::{
    Placement, Prepared, checked_group, is_sha, membership, protected, read_private,
};
use super::runtime::{self, Cli, CreateEndpoints, Disposal, DisposalScope, Op};
use super::selection::{Selection, group_empty, launch_clock, until_wall, wall};
use super::successor::{self, DispatchPaths};
use super::{
    AttemptWaitOwner, ExitCause, InitGeneration, InputPipe, OciPlan, OutputPipe, invalid, within,
    zero,
};
use serde_json::json;
use slice_campaign::controlled_builder_admission::direct_runc::{
    self as campaign, DeploymentScope, Execution, Owner,
};
use slice_campaign_identity::ControlledAttemptKey;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::time::{Duration, Instant};

/// Fixed private operational entry. No environment or request can enable it;
/// `run` needs the protected selection, exact currently live Campaign and
/// admin grant. There is no fallback to a Docker/Server or production path.
/// No arguments is always a refusal and does not open either owner.
pub fn entry(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let args: Vec<_> = args.take(8).collect();
    let (scope, args) = deployment_args(&args)?;
    if scope == DeploymentScope::A11h && !matches!(args.first().and_then(|v| v.to_str()),
        Some("prepare-host" | "__prepare-custody" | "__observe-on-private-channel" |
            "readback" | "readback-json" | "revoke" | "run-hosted-gate-a" | "select-hosted-export" | "run"))
    {
        return Err(invalid("operation is not available in A11h deployment scope"));
    }
    match args {
        [verb] if verb == "__observe-on-private-channel" => observer::run(scope),
        [verb] if verb == "__observe-diagnostic-on-private-channel" => observer::run_diagnostic(),
        [verb] if verb == "derive-diagnostic-device-reference" => {
            super::diagnostic::reference::derive()
        }
        [verb, id, allocation, backing] if verb == "prepare-root-diagnostic-mount" => {
            let fd = |arg: &OsString| {
                arg.to_str()
                    .and_then(|s| s.parse::<i32>().ok())
                    .filter(|&n| n > 2)
                    .ok_or_else(|| invalid("expected a retained preparation fd"))
            };
            prepare::diagnostic_mount(
                id.to_str().ok_or_else(|| invalid("not a diagnostic id"))?,
                fd(allocation)?,
                fd(backing)?,
            )
        }
        [verb, id, hash] if verb == "run-root-diagnostic" => super::diagnostic::entry(
            id.to_str().ok_or_else(|| invalid("not a diagnostic id"))?,
            hash.to_str()
                .ok_or_else(|| invalid("not a diagnostic selection digest"))?,
        ),
        [verb, path, hash] if verb == "prepare-host" => prepare::prepare(
            scope,
            std::path::Path::new(path),
            hash.to_str()
                .ok_or_else(|| invalid("not a request digest"))?,
        ),
        [verb, path, hash] if verb == "continue-host-preparation" => prepare::continuation::run(
            std::path::Path::new(path),
            hash.to_str()
                .ok_or_else(|| invalid("not a continuation decision digest"))?,
        ),
        [verb, path, hash] if verb == "verify-retained-execution-proposal" => verify_retained(
            Path::new(path),
            hash.to_str()
                .ok_or_else(|| invalid("invalid proposed selection digest"))?,
        ),
        [verb, path, hash] if verb == "publish-retained-successor" => successor::publish(
            Path::new(path),
            hash.to_str()
                .ok_or_else(|| invalid("invalid successor selector digest"))?,
        ),
        [verb, attempt, hash]
            if verb == "__prepare-custody" || verb == prepare::continuation::KEEPER_VERB =>
        {
            prepare::keeper(
                scope,
                attempt
                    .to_str()
                    .ok_or_else(|| invalid("not an attempt identity"))?,
                hash.to_str()
                    .ok_or_else(|| invalid("not a custody intent digest"))?,
                verb == prepare::continuation::KEEPER_VERB,
            )
        }
        [verb] if verb == "prepare-campaign" => {
            let fresh = campaign::prepare_campaign().map_err(invalid)?;
            println!(
                "{}",
                serde_json::to_string(
                    &json!({"reference":fresh.reference(),"receipt":fresh.receipt()})
                )?
            );
            Ok(())
        }
        [verb, root, approval] if verb == "coordinates" => {
            let (id, op) = campaign::coordinates(
                root.to_str().ok_or_else(|| invalid("invalid root id"))?,
                approval
                    .to_str()
                    .ok_or_else(|| invalid("invalid approval id"))?,
            )
            .map_err(invalid)?;
            println!(
                "{}",
                json!({"attempt_id":id,"operation_id":op,"task_sha256":crate::digest(super::receiver::PROMPT.as_bytes()),"task_byte_bound":super::receiver::PROMPT.len()})
            );
            Ok(())
        }
        [verb] if verb == "readback" => {
            let (revoked, history, progress) = campaign::readback(scope).map_err(invalid)?;
            println!("administrative_revocation_present={revoked}\n{history:?}\n{progress:?}");
            Ok(())
        }
        [verb] if verb == "readback-json" => {
            let _trace = super::preflight_trace::best_effort("campaign-readback");
            let report = campaign::readback_json_observed(scope, |phase, result| {
                super::preflight_trace::mark(phase, result);
            })
            .map_err(invalid)?;
            println!("{report}");
            Ok(())
        }
        [verb] if verb == "revoke" => campaign::revoke(scope).map_err(invalid),
        [verb] if verb == "run-hosted-gate-a" => {
            host_boundary()?;
            let owner = campaign::Owner::open_export_owner(scope).map_err(invalid)?;
            let checked =
                crate::pi_docker::coding::validation::cargo_gate_a::run_hosted_and_archive(&owner)
                    .map_err(invalid)?;
            println!(
                "{}",
                json!({"gate_a_sha256": checked.digest(), "tree": checked.tree()})
            );
            Ok(())
        }
        [verb] if verb == "select-hosted-export" => {
            host_boundary()?;
            let owner = campaign::Owner::open_export_owner(scope).map_err(invalid)?;
            let checked = owner.select_current_export().map_err(invalid)?;
            println!(
                "{}",
                json!({
                    "attempt_id": checked.attempt().attempt_id,
                    "commit": checked.commit(),
                    "tree": checked.tree(),
                    "gate_a_sha256": checked.gate_a_digest(),
                    "task_patch_sha256": checked.task_patch_digest(),
                })
            );
            Ok(())
        }
        [verb] if verb == "run" => run(scope),
        _ => Err(invalid(
            "disabled by default; no recognized explicit direct-runc experiment operation",
        )),
    }
}

pub(crate) fn deployment_args(args: &[OsString]) -> io::Result<(DeploymentScope, &[OsString])> {
    deployment_args_at(args, &std::env::current_exe()?)
}

fn deployment_args_at<'a>(
    args: &'a [OsString],
    executable: &Path,
) -> io::Result<(DeploymentScope, &'a [OsString])> {
    match args {
        [flag, scope, rest @ ..] if flag == "--scope" && scope == "a11h" => {
            Ok((DeploymentScope::A11h, rest))
        }
        [flag, ..] if flag == "--scope" => Err(invalid("unknown or absent explicit deployment scope")),
        _ if executable.starts_with(DeploymentScope::A11h.libexec()) => {
            Err(invalid("A11h installation requires explicit --scope a11h"))
        }
        _ => Ok((DeploymentScope::Legacy, args)),
    }
}

#[cfg(test)]
#[test]
fn scoped_entry_never_defaults_to_historical_authority() {
    let scoped = Path::new("/usr/local/libexec/work-engine-a11h/work-engine-direct-runc-experiment");
    let legacy = Path::new("/usr/local/libexec/work-engine/work-engine-direct-runc-experiment");
    let args = |values: &[&str]| -> Vec<OsString> { values.iter().map(OsString::from).collect() };
    assert_eq!(deployment_args_at(&args(&["run"]), legacy).unwrap().0, DeploymentScope::Legacy);
    for bad in [&["run"][..], &["--scope"][..], &["--scope", "legacy", "run"][..]] {
        assert!(deployment_args_at(&args(bad), scoped).is_err());
    }
    assert_eq!(deployment_args_at(&args(&["--scope", "a11h", "run"]), scoped).unwrap().0, DeploymentScope::A11h);
}

pub(crate) fn host_boundary() -> io::Result<()> {
    if !cfg!(target_arch = "x86_64")
        || unsafe { libc::geteuid() } != 0
        || unsafe { libc::getegid() } != 0
        || unsafe { libc::getsid(0) } != std::process::id() as i32
    {
        return Err(invalid(
            "run requires the protected x86_64 root session owner",
        ));
    }
    // Fresh dedicated helper, no unintended caller file descriptors passed
    // to runtime, runc init or observer. The observation channel passes only
    // its protected socket and known stdout/stderr read ends explicitly.
    cloexec_non_stdio()?;
    unsafe { libc::umask(0o077) };
    Ok(())
}

/// Async-signal-safe: do not close the fixed exec source or pipes before
/// exec; only the endpoints explicitly reinstalled below FD_CLOEXEC survive.
pub(super) fn cloexec_non_stdio() -> io::Result<()> {
    zero(unsafe { libc::syscall(libc::SYS_close_range, 3_u32, u32::MAX, 4_u32) } as i32)
}

/// Retained-resource preflight before an administrator can publish a proposal.
/// Opens ordinary writable Campaign SQLite/WAL; not a read-only diagnostic.
/// No dispatch, cgroup write, grant, OCI state, or config publication.
fn verify_retained(staged: &Path, expected: &str) -> io::Result<()> {
    use super::preflight_trace::{edge, start, step};
    let _trace = start()?;
    step("host.initial-root-context", prepare::runtime_host_context)?;
    let (config, cleanup) = step("proposal.stage-and-bytes", || {
        protected(staged, 0o700)?;
        let config = read_private(&staged.join("proposed-config.json"), 1024 * 1024)?;
        if !is_sha(expected) || crate::digest(&config) != expected {
            return Err(invalid("proposed selection bytes changed"));
        }
        let cleanup = read_private(&staged.join("NOT-A-GRANT.cleanup.json"), 8192)?;
        Ok((config, cleanup))
    })?;
    let receipt = step(
        "campaign.retained-receipt-bytes",
        prepare::retained_campaign_receipt,
    )?;
    campaign::check_retained_proposal(&config, &receipt, edge, |key, prebuild_sha, host| {
        let (selected, plan) = step("host.selection-parse", || {
            let (selected, plan) = Selection::parse(host, &key)?;
            if !selected.typed_continuation() || selected.is_successor() {
                return Err(invalid("not the first typed execution proposal"));
            }
            Ok((selected, plan))
        })?;
        let launcher = step("host.preparation-join", || {
            selected.check_preparation(&key, prebuild_sha)
        })?;
        step("launch-image-and-principal", || {
            prepare::verify_launcher(DeploymentScope::Legacy, &launcher, plan.principal())
        })?;
        step("host.enter-keeper-mount-view", || {
            selected.placement.enter_mount_view(&key.attempt_id)
        })?;
        let p = &selected.placement;
        step("host.supervisor-and-cli-inventory", || {
            if super::containment::field_read(
                &checked_group(&p.supervisor_cgroup, &p.supervisor_dir)?,
                "cgroup.procs",
            )? != format!("{}\n", p.mount_keeper.pid)
                || !group_empty(&selected.cli()?)?
            {
                return Err(invalid(
                    "prepared survivor or CLI is not at the original boundary",
                ));
            }
            Ok(())
        })?;
        step("host.workload-frontier", || {
            Frontier::arm(&key.attempt_id, &p.workload_parent)
        })?;
        let prepared = step("host.prepared-resource-open", || {
            Prepared::open(&plan, &selected.resources)
        })?;
        step("cleanup.exact-staged-bytes", || {
            selected.check_cleanup_bytes(&plan, &prepared.dir, &cleanup)
        })?;
        step("host.freshness-and-grant-dispatch-absence", || {
            let paths = selected.dispatch_paths();
            fresh(&prepared, paths)?;
            for path in [
                plan.allocation().join(paths.intent),
                plan.allocation().join(paths.grant),
            ] {
                match fs::symlink_metadata(&path) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                    Ok(_) => {
                        return Err(invalid(
                            "direct runc proposal crosses an existing grant or dispatch",
                        ));
                    }
                }
            }
            Ok(())
        })
    })
    .map_err(invalid)?;
    println!(
        "{}",
        json!({"status":"CURRENT-PREPARATION-NO-GRANT","proposal_sha256":expected})
    );
    Ok(())
}

fn run(scope: DeploymentScope) -> io::Result<()> {
    host_boundary()?;
    let _trace = super::preflight_trace::best_effort("supervisor");
    super::preflight_trace::timing("run.session", || run_session(scope))
}

fn run_session(scope: DeploymentScope) -> io::Result<()> {
    use super::preflight_trace::timing;
    timing("run.host-context", prepare::runtime_host_context)?;
    let owner = timing("run.campaign-open", || Owner::open(scope)).map_err(invalid)?;
    let key = timing("run.campaign-cold-selection", || {
        let key = owner.selected_attempt().map_err(invalid)?;
        if owner.history().map_err(invalid)?.0
            != slice_campaign::controlled_builder_admission::AttemptHistory::Absent
        {
            return Err(invalid(
                "attempt already committed/revoked; reconcile without repeat",
            ));
        }
        Ok(key)
    })?;
    let (selected, plan) = Selection::parse_in(scope, owner.host_document(), &key)?;
    let paths = selected.dispatch_paths();
    let launcher_sha = timing("run.preparation-join", || {
        selected.check_preparation(&key, owner.prebuild_sha256())
    })?;
    timing("run.launcher-and-principal", || {
        prepare::verify_launcher(scope, &launcher_sha, plan.principal())
    })?;
    // Absent or crossed protected attachment refuses before placement,
    // mounts, credential access, dispatch or any provider effect.
    let hosted = plan.is_hosted()
        .then(|| timing("run.hosted-provider-cold-preflight", ||
            HostedJob::load_for_dispatch(&selected, &plan, &key)))
        .transpose()?;
    let start = wall()?;
    let deadline_ms = selected.schedule().launch_deadline(start)?;
    let deadline = until_wall(deadline_ms, selected.run_limit_ms())?;
    if selected.typed_continuation() {
        // Spend this specific administrator invocation even on a later
        // precommit refusal. No repeat of precommit or OCI effects.
        timing("run.dispatch-intent-sync", || {
            let mut record = json!({
                "attempt_id": key.attempt_id, "approval_sha256": key.approval_sha256,
                "host_selection_sha256": key.host_selection_sha256,
                "launcher_sha256": launcher_sha, "observed_wall_ms": start,
                "disposition": "one-invocation-no-retry"
            });
            if selected.is_successor() {
                return owner
                    .bind_retained_successor_dispatch(|| {
                        record["successor_hold_sha256"] = json!(successor::HOLD_SHA);
                        record["cleanup_grant_sha256"] = json!(selected.cleanup_sha256());
                        let (dir, outer_sha256) =
                            successor::verify_dispatch(&key, &plan, &selected, &launcher_sha)?;
                        record["outer_dispatch_sha256"] = json!(outer_sha256);
                        save_json(&dir, paths.intent, &record)
                    })
                    .map_err(invalid);
            }
            let dir = protected(plan.allocation(), 0o700)?;
            save_json(&dir, paths.intent, &record)
        })?;
    }
    timing("run.join-placement", || {
        selected.placement.join(&key.attempt_id)
    })?;
    let placement = Placement::enter(selected.placement.clone(), &key.attempt_id)?;
    if selected.typed_continuation() {
        let p = &selected.placement;
        let mut observed: Vec<u32> = super::containment::field_read(
            &checked_group(&p.supervisor_cgroup, &p.supervisor_dir)?,
            "cgroup.procs",
        )?
        .lines()
        .map(|v| v.parse().map_err(invalid))
        .collect::<io::Result<_>>()?;
        observed.sort_unstable();
        let mut expected = [p.mount_keeper.pid, std::process::id()];
        expected.sort_unstable();
        if observed != expected {
            return Err(invalid("selected supervisor has an unowned process"));
        }
    }
    if !group_empty(&selected.cli()?)? {
        return Err(invalid("selected CLI cgroup is not a fresh exact leaf"));
    }
    let frontier = Frontier::arm(&key.attempt_id, &selected.placement.workload_parent)?;
    let prepared = timing("run.prepared-open", || {
        Prepared::open(&plan, &selected.resources)
    })?;
    selected.check_workspace_tool_mount(&plan)?;
    selected.cleanup(&plan, &prepared.dir)?;
    fresh(&prepared, paths)?;
    let hosted = hosted.map(|job| job.admit(&plan)).transpose()?;
    protect_stdio(&prepared.dir, paths)?;
    let mut input = InputPipe::new()?;
    let mut relay = (plan.payload() == super::oci::Payload::HostedOneInit)
        .then(InputPipe::new)
        .transpose()?;
    let (out, stdout) = OutputPipe::new()?;
    let (err, stderr) = OutputPipe::new()?;
    let pipes = StdioIdentity {
        input: input.identity_for_observer(),
        stdout: out.identity()?,
        stderr: err.identity()?,
        relay: relay.as_ref().map(InputPipe::identity_for_observer),
    };
    let mut observer = timing("run.spawn-observer", || Client::spawn(scope, out, err))?;
    let before_commit = timing("run.observer-arm", || {
        let reply = observer.arm(
            placement.supervisor.clone(),
            key.clone(),
            deadline_ms,
            deadline,
        )?;
        let Reply::Armed {
            observer: readback, ..
        } = reply
        else {
            return Err(invalid("protected observer unavailable"));
        };
        if readback.pid != observer.pid()
            || InitGeneration::observe(&key.attempt_id, observer.pid())? != readback
            || membership(observer.pid())? != selected.placement.supervisor_cgroup
        {
            return Err(invalid("independent observer placement crossed"));
        }
        placement.gate()?;
        launch_clock(deadline_ms, deadline)?;
        Ok(readback)
    })
    .and_then(|observer_generation| {
        let mut endpoints = CreateEndpoints::from((input.take_create_stdin()?, stdout, stderr));
        if let Some(relay) = relay.as_mut() {
            endpoints = endpoints.with_relay(relay.take_create_relay(pipes.input)?);
        }
        let waiter = AttemptWaitOwner::enter(key.clone(), prepared.dir.try_clone()?)?;
        plan.require_create_window(wall()?)?;
        launch_clock(deadline_ms, deadline)?;
        Ok((endpoints, waiter, observer_generation))
    });
    let (endpoints, waiter, observer_generation) = match before_commit {
        Ok(v) => v,
        Err(error) => {
            observer
                .join(Instant::now() + Duration::from_secs(2), true)
                .map_err(|join| {
                    invalid(format!("{error}; exact precommit observer join: {join}"))
                })?;
            return Err(error);
        }
    };

    super::preflight_trace::mark("run.campaign-commit", None);
    let result = owner.execute(&key, |execution| {
        super::preflight_trace::mark("run.campaign-commit", Some(true));
        let attempt = Attempt {
            execution,
            selected: &selected,
            plan: &plan,
            key: &key,
            placement: &placement,
            prepared: Some(prepared),
            input: Some(input),
            relay,
            hosted,
            endpoints: Some(endpoints),
            observer: &mut observer,
            observer_generation,
            waiter,
            frontier,
            cli: Cli::new(),
            init: None,
            pipes,
            deadline,
            deadline_ms,
            resources_armed: false,
        };
        attempt.transact()
    });
    match result {
        Ok(transaction) => transaction,
        Err(error) => {
            super::preflight_trace::mark("run.campaign-commit", Some(false));
            observer
                .join(Instant::now() + Duration::from_secs(2), true)
                .map_err(|join| {
                    invalid(format!(
                        "{error}; exact observer join after admission refusal: {join}"
                    ))
                })?;
            Err(invalid(error))
        }
    }
}

fn protect_stdio(allocation: &File, paths: DispatchPaths) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = super::resources::fd_path(allocation);
    let stdout = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dir.join(paths.stdout))?;
    let stderr = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dir.join(paths.stderr))?;
    let stdin = File::open("/dev/null")?;
    allocation.sync_all()?;
    for (fd, n) in [(&stdin, 0), (&stdout, 1), (&stderr, 2)] {
        if unsafe { libc::dup2(fd.as_raw_fd(), n) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn fresh(prepared: &Prepared, paths: DispatchPaths) -> io::Result<()> {
    for forbidden in [
        "r",
        "p",
        paths.stdout,
        paths.stderr,
        "init.pid",
        "create-dispatch.json",
        "observed-held.json",
        "observed-running.json",
        "held-preflight-refused.json",
        "held-observation-unavailable.json",
        "running-observation-unavailable.json",
        "applied-created.json",
        "applied-ready.json",
        "release-mark.json",
        "release-written.json",
        "exit.json",
        "reap.json",
        "direct-retirement.json",
        observer::HOSTED_RETIREMENT,
        "hosted-terminal-join.json",
        "hosted-accounting.json",
        "workspace-sealed.json",
        "workspace-frozen.json",
        super::hosted::FROZEN_SOURCE,
        super::hosted::PENDING_SOURCE,
        "cleanup-abort.json",
        "wait-owner.json",
    ] {
        if !absent(&prepared.dir, forbidden)? {
            return Err(invalid(format!(
                "experiment allocation already has {forbidden}"
            )));
        }
    }
    if !absent(&prepared.bundle, "config.json")? {
        return Err(invalid("arbitrary OCI config not accepted"));
    }
    Ok(())
}

struct Attempt<'a> {
    execution: Execution<'a>,
    selected: &'a Selection,
    plan: &'a OciPlan,
    key: &'a ControlledAttemptKey,
    placement: &'a Placement,
    prepared: Option<Prepared>,
    input: Option<InputPipe>,
    relay: Option<InputPipe>,
    hosted: Option<HostedRelay>,
    endpoints: Option<CreateEndpoints>,
    observer: &'a mut Client,
    observer_generation: InitGeneration,
    waiter: AttemptWaitOwner,
    frontier: Frontier,
    cli: Cli,
    init: Option<InitGeneration>,
    pipes: StdioIdentity,
    deadline: Instant,
    deadline_ms: u64,
    resources_armed: bool,
}

fn gate(placement: &Placement, until_ms: u64, until: Instant) -> io::Result<()> {
    launch_clock(until_ms, until)?;
    placement.gate()?;
    launch_clock(until_ms, until)
}

fn plan_create_gate(plan: &OciPlan, check: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    check()?;
    plan.require_create_window(wall()?)?;
    Ok(())
}

impl Attempt<'_> {
    fn transact(mut self) -> io::Result<()> {
        let archive = self
            .prepared
            .as_ref()
            .ok_or_else(|| invalid("prepared resources absent"))
            .and_then(|prepared| prepared.dir.try_clone());
        let archive = match archive {
            Ok(dir) => dir,
            Err(error) => {
                // No transaction effect was issued. Reap just the observer.
                self.observer
                    .join(Instant::now() + Duration::from_secs(2), true)
                    .map_err(|join| invalid(format!("{error}; exact observer join: {join}")))?;
                return Err(error);
            }
        };
        let result = self.run_transaction(&archive);
        if let Err(reason) = result {
            // No runtime replay, retry, reader repair or generation lookup.
            // Once anything is uncertain the only possible effects are from
            // the independently selected disposal grant, not Campaign release.
            self.input.take();
            self.relay.take();
            self.endpoints.take();
            // `run_transaction` has dropped its active FD3 writer. Reconcile
            // already-issued effects in the Host's own custody; no effect
            // grant is available here. Accounting failure cannot skip disposal.
            // Leave the cleanup grant time for the independent observer and
            // exact runtime cutoff even if an upstream reader does not exit.
            let account_until = Instant::now() + Duration::from_millis(150);
            let reason = match self
                .hosted
                .as_mut()
                .map(|hosted| hosted.finish_provider_accounting(account_until))
            {
                Some(Err(accounting)) => invalid(format!("{reason}; {accounting}")),
                Some(Ok(false)) => invalid(format!(
                    "{reason}; one-init provider effects remain unresolved; protected reservation evidence retained"
                )),
                _ => reason,
            };
            let observer = self
                .observer
                .join(Instant::now() + Duration::from_millis(300), false)
                .or_else(|_| {
                    self.observer
                        .join(Instant::now() + Duration::from_secs(2), true)
                });
            let disposed = if self.resources_armed && self.prepared.is_some() {
                // Cut off exact live resources even if the observer failed.
                // Only attempt mount disposal after observer fd custody ended.
                super::preflight_trace::timing("cleanup.abort", || self.abort(observer))
            } else {
                Err(invalid(
                    "no intact armed resource custody; preserve for exact reconciliation; no Delete retry",
                ))
            };
            return Err(abort_failure(&archive, reason, disposed));
        }
        Ok(())
    }

    fn run_transaction(&mut self, archive: &File) -> io::Result<()> {
        use super::preflight_trace::{mark, timing};
        gate(self.placement, self.deadline_ms, self.deadline)?;
        timing("run.campaign-spend", || self.execution.spend()).map_err(invalid)?;
        let cfg = self.plan.config().0;
        let prepared = self
            .prepared
            .as_ref()
            .ok_or_else(|| invalid("no prepared root"))?;
        mark("run.bundle-and-frontier-setup", None);
        let config_digest = save(&prepared.bundle, "config.json", cfg)?;
        save(archive, "config.selected.json", cfg)?;
        fs::create_dir(self.plan.allocation().join("r"))?;
        let listener = UnixListener::bind(self.plan.allocation().join("p"))?;
        listener.set_nonblocking(true)?;
        archive.sync_all()?;
        self.resources_armed = true;
        mark("run.bundle-and-frontier-setup", Some(true));
        let until = self.deadline;
        let until_ms = self.deadline_ms;
        let placement = self.placement;
        let check = || gate(placement, until_ms, until);
        plan_create_gate(self.plan, &check)?;
        mark("run.create", None);
        let (create_mark, dispatched) = self.execution.create(&config_digest, |mark| {
            prepared.recheck(self.plan)?;
            if !self.frontier.is_absent()? { return Err(invalid("fresh workload cgroup appeared before actual Create")); }
            save_json(archive,"create-dispatch.json",&json!({"attemptId":self.key.attempt_id,"stepSha256":mark,
                "configSha256":config_digest,"runtimeSha256":self.selected.resources.runc_executable_sha256}))?;
            let endpoints = self.endpoints.take().ok_or_else(||invalid("Create descriptors already spent"))?;
            check()?;
            if let Some(hosted) = self.hosted.as_mut() {
                hosted.bind_provider_for_create()?;
                check()?;
                hosted.before_entry(self.plan)?;
            }
            timing("run.create-cli-spawn", || self.cli.spawn(Op::Create, &self.selected.cli()?,self.plan,prepared,Some(endpoints),(until, check)))
        }).map_err(invalid)?;
        dispatched?;
        let pidfd = timing("run.create-pidfd", || {
            runtime::accept_pidfd(listener, &self.cli, until, check)
        })?;
        if !self.cli.wait(until, check)?.success() {
            return Err(invalid("stock Create did not confirm zero exit"));
        }
        if !group_empty(&self.selected.cli()?)? {
            return Err(invalid(
                "pre-containment runtime helpers remain after Create",
            ));
        }
        let init = runtime::read_init(self.plan)?;
        self.waiter.bind_adopted(init.clone(), pidfd)?;
        self.init = Some(init.clone());
        let mut reached = preheld_reached(&init, self.pipes.input);
        let sealed = (|| {
            let leaf = self
                .frontier
                .bind_live(&init)
                .and_then(super::DirectoryIdentity::observe);
            let seen = after_preheld_leaf(leaf, &mut reached, |reached| {
                held_stdin(init.pid, 0, self.pipes.input, reached)
            })?;
            let input = self
                .input
                .take()
                .ok_or_else(|| invalid("direct pipe writer already spent"))?;
            self.plan
                .restrict_held_input(&self.waiter, &init, seen, input)
        })();
        let sealed = match sealed {
            Ok(sealed) => sealed,
            Err(e) => return Err(preheld_failure(archive, reached, e)),
        };
        let mut relay = match (self.relay.take(), self.pipes.relay) {
            (Some(pipe), Some(pin)) => {
                let observed = stdio(init.pid, 3, libc::O_RDONLY as u32)?;
                if observed != pin || self.waiter.check_pre_start()? != &init {
                    return Err(invalid("Created init FD3 crossed before relay seal"));
                }
                Some(RelayInput::seal(
                    pipe,
                    observed,
                    self.pipes.input,
                    self.plan.principal(),
                )?)
            }
            (None, None) => None,
            _ => return Err(invalid("FD3 relay custody is missing")),
        };
        let check_relay = || {
            if let Some((relay, pin)) = relay.as_ref().zip(self.pipes.relay) {
                sealed_relay(init.pid, pin)?;
                relay.recheck(pin)?;
            }
            Ok::<_, io::Error>(())
        };
        let created = require_cut(archive, "held", &init, &self.observer_generation, || {
            let limit = SupervisorCut::new(until, until_ms);
            let Reply::Held { digest } = self.observer.held(init.clone(), self.pipes, limit)?
            else {
                return Err(invalid(
                    "independent Create policy/pipe readback unavailable",
                ));
            };
            limit.verify(|| {
                checked_cut(
                    archive,
                    "applied-created.json",
                    "held",
                    &digest,
                    &init,
                    &self.observer_generation,
                )
            })?;
            Ok(digest)
        })?;
        let creation = save_json(
            archive,
            "created-join.json",
            &json!({"createStepSha256":create_mark,"appliedSha256":created,"init":init}),
        )?;
        self.execution.created(&creation).map_err(invalid)?;
        mark("run.create", Some(true));
        mark("run.start-and-held-ready", None);
        let (_, dispatched) = self
            .execution
            .start(&creation, |_| {
                prepared.recheck(self.plan)?;
                if self.waiter.check_pre_start()? != &init {
                    return Err(invalid("Created init changed before Start"));
                }
                self.frontier.live(&init)?;
                sealed.recheck(self.pipes.input)?;
                check_relay()?;
                check()?;
                timing("run.start-cli-spawn", || {
                    self.cli.spawn(
                        Op::Start,
                        &self.selected.cli()?,
                        self.plan,
                        prepared,
                        None,
                        (until, check),
                    )
                })
            })
            .map_err(invalid)?;
        dispatched?;
        if !self.cli.wait(until, check)?.success() || !group_empty(&self.selected.cli()?)? {
            return Err(invalid("stock Start not confirmed or CLI still populated"));
        }
        let (ready, session) =
            require_cut(archive, "running", &init, &self.observer_generation, || {
                loop {
                    check()?;
                    let _ = self.waiter.check_pre_start()?;
                    let limit = SupervisorCut::new(until, until_ms);
                    match self.observer.ready(limit)? {
                        Reply::Pending => runtime::tick(),
                        Reply::Ready { digest, session } => {
                            limit.verify(|| {
                                checked_cut(
                                    archive,
                                    "applied-ready.json",
                                    "running",
                                    &digest,
                                    &init,
                                    &self.observer_generation,
                                )
                            })?;
                            break Ok((digest, session));
                        }
                        _ => return Err(invalid("observer missing exact running Held receiver")),
                    }
                }
            })?;
        let (applied_ready, applied_sha) = archive::get_json(archive, "applied-ready.json")?;
        if applied_sha != ready {
            return Err(invalid(
                "one-init applied Held bytes changed after checked cut",
            ));
        }
        let binding = HeldBinding::from_checked_ready(
            self.key,
            &init,
            &session,
            self.pipes.input,
            &applied_sha,
            &applied_ready,
        )?;
        self.execution.running(&ready).map_err(invalid)?;
        mark("run.start-and-held-ready", Some(true));
        mark("run.first-byte", None);
        let intent = save_json(
            archive,
            "release-intent.json",
            &json!({"attemptId":self.key.attempt_id,"readySha256":ready,
                "taskSha256":self.key.task_sha256,"taskByteBound":self.key.task_byte_bound,
                "deadlineMs":until_ms,"directStdin":self.pipes.input,"binding":binding}),
        )?;
        let check_receiver = || {
            prepared.recheck(self.plan)?;
            if let Some(hosted) = &self.hosted {
                hosted.check_mounts(self.plan)?;
            }
            self.frontier.live(&init)?;
            let stdin = stdio(init.pid, 0, libc::O_RDONLY as u32)?;
            binding.check_live(self.waiter.check_pre_start()?, stdin)?;
            check_relay()?;
            check()
        };
        let (release, delivered) = self
            .execution
            .first_frame(
                &intent,
                check_receiver,
                |mark| {
                    sealed.recheck(self.pipes.input)?;
                    // No protected acquisition before the one-use Campaign
                    // mark and checked receiver binding.
                    let frame = match &self.hosted {
                        Some(hosted) => hosted.first_frame(self.key, session.clone(), until_ms)?,
                        None if !self.plan.is_hosted() => {
                            Frame::new(self.key, session.clone(), until_ms)?
                        }
                        None => return Err(invalid("hosted source custody absent")),
                    };
                    let bytes = frame.bytes()?;
                    let frame_sha = crate::digest(&bytes);
                    save_json(
                        archive,
                        "release-mark.json",
                        &json!({"attemptId":self.key.attempt_id,"stepSha256":mark,
                            "readySha256":ready,"frameSha256":frame_sha,"intentSha256":intent}),
                    )?;
                    Ok((sealed, bytes, frame_sha))
                },
                |(mut sealed, bytes, frame_sha)| {
                    sealed.send_once(self.pipes.input, &bytes)?;
                    Ok((frame_sha, bytes.len()))
                },
            )
            .map_err(invalid)?;
        let (frame_sha, frame_len) = delivered?;
        // No writer survives this cut (EOF is not claimed as exit). A sync
        // failure here is uncertain delivery, not grounds for another write.
        save_json(
            archive,
            "release-written.json",
            &json!({"stepSha256":release,"frameSha256":frame_sha,"bytes":frame_len}),
        )?;
        let relay_fence = if let Some(hosted) = self.hosted.as_mut() {
            let fence = self
                .execution
                .relay_effect_fence(&release)
                .map_err(invalid)?;
            hosted.bind_release(&fence, &session, until_ms, &frame_sha, frame_len)?;
            Some(fence)
        } else {
            None
        };
        mark("run.first-byte", Some(true));
        mark("run.natural-exit", None);
        loop {
            launch_clock(until_ms, until)?;
            match (
                self.hosted.as_mut(),
                relay.as_mut(),
                self.pipes.relay,
                &relay_fence,
            ) {
                (Some(hosted), Some(writer), Some(pin), Some(fence)) => {
                    let mut actuator = super::hosted::tool::Actuator {
                        plan: self.plan,
                        selection: self.selected,
                        prepared,
                        placement,
                        fence,
                        observer: self.observer,
                        observer_generation: &self.observer_generation,
                        session: &session,
                        deadline: until,
                        deadline_ms: until_ms,
                    };
                    hosted.tick(&mut actuator, writer, &init, pin, &check)?;
                }
                (None, None, None, None) if !self.plan.is_hosted() => {
                    if !matches!(self.observer.pump(until)?, Reply::Pumped) {
                        return Err(invalid("lost attributed pipe capture"));
                    }
                }
                _ => return Err(invalid("missing attributed hosted relay custody")),
            }
            if let Some(exit) = self.waiter.collect_ready()? {
                if exit.cause != (ExitCause::Exited { code: 0 }) {
                    return Err(invalid("exact init did not exit naturally with zero"));
                }
                break;
            }
            self.waiter.wait_tick(until)?;
        }
        // The one task writer is already gone. This closes the separate
        // reply capability before any independent terminal accounting.
        drop(relay);
        let cleanup_deadline = self.cleanup_deadline()?;
        if let Some(hosted) = self.hosted.as_mut() {
            if !hosted.finish_provider_accounting(cleanup_deadline)? {
                return Err(invalid(
                    "one-init provider effects remain unresolved after exit",
                ));
            }
            hosted.record_accounting(archive, &release, &frame_sha, frame_len)?;
        }
        mark("run.natural-exit", Some(true));
        if !matches!(
            timing("run.observer-terminal", || self
                .observer
                .terminal(release, cleanup_deadline))?,
            Reply::Terminal
        ) {
            return Err(invalid(
                "independent exact receiver/exit/retirement unavailable",
            ));
        }
        let prepared = self
            .prepared
            .take()
            .ok_or_else(|| invalid("prepared cleanup ownership unavailable"))?;
        let disposal = Disposal {
            scope: DisposalScope::Governed {
                selection: self.selected,
                placement: self.placement,
            },
            plan: self.plan,
            deadline: cleanup_deadline,
        };
        timing("cleanup.exact-disposal", || {
            disposal.finish(&mut self.cli, &mut self.frontier, prepared, Some(&init))
        })?;
        if self.plan.is_hosted() {
            let exact = || disposal.gate(archive);
            exact()?;
            super::oci::workspace_tool::idle(self.plan)?;
            let tool = self
                .selected
                .workspace_tool_root
                .as_ref()
                .ok_or_else(|| invalid("hosted cleanup has no selected tool root"))?;
            exact()?;
            tool.finish_mount_release(self.plan.deployment_scope(), self.plan.allocation())?;
            self.hosted
                .take()
                .ok_or_else(|| invalid("hosted cleanup has no volatile custody"))?
                .dispose_retired(self.plan, archive, exact)?;
        }
        let Reply::Settled { digest } = timing("cleanup.observer-readback", || {
            self.observer.cleanup(cleanup_deadline)
        })?
        else {
            return Err(invalid("independent cleanup not settled"));
        };
        timing("cleanup.observer-join", || {
            self.observer.join(cleanup_deadline, false)
        })?;
        let (member, classification) = if self.plan.is_hosted() {
            (observer::HOSTED_RETIREMENT, "one-hosted-init-retirement")
        } else {
            ("direct-retirement.json", "one-inert-init-experiment")
        };
        checked(archive, member, &digest)?;
        let step =
            timing("run.campaign-retire", || self.execution.retire_one_init()).map_err(invalid)?;
        println!(
            "{}",
            json!({"attemptId": self.key.attempt_id,"retiredStepSha256":step,"observerArchiveSha256":digest,"classification":classification})
        );
        Ok(())
    }

    fn cleanup_deadline(&self) -> io::Result<Instant> {
        let schedule = self.selected.schedule();
        until_wall(
            schedule.cleanup_until_ms,
            schedule.cleanup_until_ms - schedule.start_at_ms,
        )
    }

    fn abort(&mut self, observer: io::Result<()>) -> io::Result<()> {
        let prepared = self
            .prepared
            .take()
            .ok_or_else(|| invalid("no intact abort cleanup ownership"))?;
        let deadline = self.cleanup_deadline()?;
        let disposal = Disposal {
            scope: DisposalScope::Governed {
                selection: self.selected,
                placement: self.placement,
            },
            plan: self.plan,
            deadline,
        };
        disposal.cutoff(&mut self.cli, &mut self.frontier, &prepared.dir)?;
        if self.init.is_some() && absent(&prepared.dir, "exit.json")? {
            loop {
                self.selected.cleanup_clock(deadline)?;
                if self.waiter.collect_ready()?.is_some() {
                    break;
                }
                self.waiter.wait_tick(deadline)?;
            }
        }
        observer?;
        let allocation = prepared.dir.try_clone()?;
        disposal.finish(
            &mut self.cli,
            &mut self.frontier,
            prepared,
            self.init.as_ref(),
        )?;
        within(deadline)?;
        archive::expected_unmounted(self.plan, &self.selected.unmounted_root)?;
        super::resources::check_loop_inactive(self.plan, &self.selected.resources)?;
        if !self.frontier.is_absent()? || !absent(&allocation, "r")? {
            return Err(invalid("abort cleanup outcome unresolved"));
        }
        if self.plan.is_hosted() {
            return Err(invalid(
                "receiver disposal complete; hosted tool and volatile custody not certified retired",
            ));
        }
        Ok(())
    }
}

fn abort_failure(archive: &File, reason: io::Error, disposed: io::Result<()>) -> io::Error {
    let summary = runtime::summarize_abort(archive, &reason, &disposed);
    let reason =
        format!("committed/unresolved, no natural settlement: {reason}; cleanup: {disposed:?}");
    match summary {
        Ok(_) => invalid(reason),
        Err(e) => invalid(format!("{reason}; abort summary archive failed: {e}")),
    }
}

pub(super) fn preheld_reached(
    init: &InitGeneration,
    expected: super::InputIdentity,
) -> serde_json::Value {
    json!({
        "schema":1, "phase":"held-preflight", "init":init, "stdioExpected":expected,
        "stdioSources":{
            "fd":0,
            "metadata":{"notObserved":"workload leaf/scope not established"},
            "fdinfo":{"notObserved":"workload leaf/scope not established"},
        },
    })
}

pub(super) fn after_preheld_leaf<T>(
    leaf: io::Result<super::DirectoryIdentity>,
    reached: &mut serde_json::Value,
    observe_stdin: impl FnOnce(&mut serde_json::Value) -> io::Result<T>,
) -> io::Result<T> {
    reached["boundWorkloadLeaf"] = leaf.as_ref().map_or_else(
        |e| json!({"error":e.to_string(),"errno":e.raw_os_error()}),
        |id| json!(id),
    );
    leaf?;
    observe_stdin(reached)
}

pub(super) fn held_stdin(
    pid: u32,
    fd: u32,
    expected: super::InputIdentity,
    reached: &mut serde_json::Value,
) -> io::Result<super::InputIdentity> {
    reached["stdioExpected"] = json!(expected);
    let seen = sample_stdio(pid, fd, libc::O_RDONLY as u32, |sample| {
        reached["stdioSources"] = sample;
    })?;
    if seen != expected {
        return Err(invalid("Create installed different stdin"));
    }
    Ok(seen)
}

pub(super) fn preheld_failure(
    archive: &File,
    reached: serde_json::Value,
    reason: io::Error,
) -> io::Error {
    match save_preheld_refusal(archive, reached, &reason) {
        Ok(()) => reason,
        Err(e) => invalid(format!(
            "{reason}; held preflight refusal archive failed: {e}"
        )),
    }
}

fn save_preheld_refusal(
    archive: &File,
    mut reached: serde_json::Value,
    error: &io::Error,
) -> io::Result<()> {
    reached["refusal"] = json!({"error":error.to_string(),"errno":error.raw_os_error()});
    reached["notObserved"] =
        json!("supervisor prerecondition refused before independent Held; no positive cut");
    save_json(archive, "held-preflight-refused.json", &reached).map(|_| ())
}

#[cfg(test)]
mod cut_join_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn evidence_identity() -> InitGeneration {
        InitGeneration {
            runtime_id: "offline-cut-fixture".into(),
            pid: 401,
            boot_id: "scripted-boot".into(),
            start_ticks: 15,
        }
    }

    #[test]
    fn unbound_preheld_leaf_retains_expected_input_without_sampling() {
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let dir = File::open(tmp.path()).unwrap();
        let init = evidence_identity();
        let expected = super::super::InputIdentity {
            device: 7,
            inode: 27,
        };
        let mut reached = preheld_reached(&init, expected);
        let reason = after_preheld_leaf::<()>(Err(invalid("leaf refused")), &mut reached, |_| {
            panic!("must not sample fdinfo or metadata without exact leaf")
        })
        .unwrap_err();
        assert_eq!(
            preheld_failure(&dir, reached, reason).to_string(),
            "leaf refused"
        );
        let raw: serde_json::Value = serde_json::from_slice(
            &fs::read(tmp.path().join("held-preflight-refused.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["stdioExpected"], json!(expected));
        assert_eq!(raw["init"], json!(init));
        assert!(raw["stdioSources"]["metadata"]["notObserved"].is_string());
        assert!(raw["stdioSources"]["fdinfo"]["notObserved"].is_string());
        assert!(!tmp.path().join("applied-created.json").exists());
    }

    #[test]
    fn unavailable_and_summary_write_failures_do_not_mask_original_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let dir = File::open(tmp.path()).unwrap();
        for name in [
            ".held-observation-unavailable.json.pending",
            ".cleanup-abort.json.pending",
            ".held-preflight-refused.json.pending",
        ] {
            fs::write(tmp.path().join(name), b"do not replace").unwrap();
        }
        let init = evidence_identity();
        let observer = InitGeneration {
            pid: 402,
            ..init.clone()
        };
        let reason = require_cut::<()>(&dir, "held", &init, &observer, || {
            Err(invalid("original cut transport refusal"))
        })
        .unwrap_err();
        let error =
            abort_failure(&dir, reason, Err(invalid("exact cleanup unresolved"))).to_string();
        for cause in [
            "original cut transport refusal",
            "held supervisor unavailability archive failed",
            "exact cleanup unresolved",
            "abort summary archive failed",
        ] {
            assert!(error.contains(cause), "{error}");
        }
        let exists = io::Error::from_raw_os_error(libc::EEXIST).to_string();
        assert_eq!(error.matches(&exists).count(), 2, "{error}");
        let expected = super::super::InputIdentity {
            device: 7,
            inode: 27,
        };
        let reached = preheld_reached(&init, expected);
        let error = preheld_failure(&dir, reached, invalid("unbound leaf")).to_string();
        assert!(error.contains("unbound leaf"));
        assert!(error.contains("held preflight refusal archive failed"));
        assert!(
            !tmp.path()
                .join("held-observation-unavailable.json")
                .exists()
        );
        assert!(!tmp.path().join("cleanup-abort.json").exists());
    }

    #[test]
    fn preheld_wrong_stdin_mode_archives_values_the_actual_comparator_refused() {
        use std::os::{
            fd::AsRawFd,
            unix::fs::{MetadataExt, PermissionsExt},
        };
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let dir = File::open(tmp.path()).unwrap();
        let (pipe, writer) = OutputPipe::pair().unwrap();
        let pid = std::process::id();
        let fd = writer.as_raw_fd() as u32;
        let init = InitGeneration {
            runtime_id: "a".repeat(64),
            boot_id: "fixture".into(),
            pid,
            start_ticks: 9,
        };
        let expected = pipe.identity().unwrap();
        let mut reached = json!({"schema":1,"phase":"held-preflight","init":init});
        let e = held_stdin(pid, fd, expected, &mut reached).unwrap_err();
        save_preheld_refusal(&dir, reached, &e).unwrap();
        let cut: serde_json::Value = serde_json::from_slice(
            &fs::read(tmp.path().join("held-preflight-refused.json")).unwrap(),
        )
        .unwrap();
        let sources = &cut["stdioSources"];
        assert_eq!(cut["init"], json!(init));
        assert_eq!(cut["stdioExpected"], json!(expected));
        assert_eq!(sources["requiredAccess"], libc::O_RDONLY);
        assert_eq!(
            sources["metadata"],
            json!({"device":expected.device,"inode":expected.inode,"mode":writer.metadata().unwrap().mode()})
        );
        let flags = sources["fdinfo"]["text"]
            .as_str()
            .unwrap()
            .lines()
            .find_map(|s| s.strip_prefix("flags:\t"))
            .unwrap();
        assert_eq!(
            u32::from_str_radix(flags, 8).unwrap() & libc::O_ACCMODE as u32,
            libc::O_WRONLY as u32
        );
        assert!(
            cut["refusal"]["error"]
                .as_str()
                .unwrap()
                .contains("access mode")
        );
        assert!(!tmp.path().join("observed-held.json").exists());
        assert!(!tmp.path().join("applied-created.json").exists());
    }

    #[test]
    fn applied_ack_requires_exact_raw_member_under_same_cut() {
        let init = InitGeneration {
            runtime_id: "f".repeat(64),
            boot_id: "fixture".into(),
            pid: 401,
            start_ticks: 27,
        };
        let observer = InitGeneration {
            pid: 402,
            ..init.clone()
        };
        let mut raw = json!({"schema":2,"phase":"held","init":init,"observer":observer,
            "generationStable":true,"captureOverflow":false,"refusal":null});
        let to_bytes = |v: &serde_json::Value| serde_json::to_vec(v).unwrap();
        let actual = to_bytes(&raw);
        let check = |pinned: &[u8], found: Option<&[u8]>, length: usize| {
            let applied = to_bytes(
                &json!({"observer":observer,"applied":{"init":init,"running":false},
                "rawObservation":{"sha256":crate::digest(pinned),"length":length}}),
            );
            validate_cut(
                "applied-created.json",
                "held",
                &crate::digest(&applied),
                &init,
                &observer,
                |name| match name {
                    "applied-created.json" => Ok(applied.clone()),
                    "observed-held.json" => found
                        .map(ToOwned::to_owned)
                        .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT)),
                    _ => unreachable!(),
                },
            )
        };
        assert!(check(&actual, Some(&actual), actual.len()).is_ok());
        assert_eq!(
            check(&actual, None, actual.len())
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ENOENT)
        );
        assert!(check(&actual, Some(&actual), actual.len() + 1).is_err());
        raw["phase"] = json!("running");
        let wrong_phase = to_bytes(&raw);
        assert!(check(&actual, Some(&wrong_phase), actual.len()).is_err());
        assert!(check(&wrong_phase, Some(&wrong_phase), wrong_phase.len()).is_err());
        raw["phase"] = json!("held");
        raw["init"]["start_ticks"] = json!(28);
        let wrong_init = to_bytes(&raw);
        assert!(check(&wrong_init, Some(&wrong_init), wrong_init.len()).is_err());
    }
}
