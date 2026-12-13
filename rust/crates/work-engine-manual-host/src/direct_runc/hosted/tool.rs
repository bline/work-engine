//! Acting half of the selected workspace-tool transaction. Uses the same
//! stock CLI, wait core, containment primitives and observer as the receiver.
//! No task, Docker, provider, privileged fallback, replay or generic exec port.
use super::{observe_workspace, workspace};
use crate::digest;
use crate::direct_runc::{
    DirectoryIdentity, InitGeneration, OciPlan, OutputPipe,
    archive::{absent, get, get_json, save, save_json},
    containment::Frontier,
    cut::{checked_cut, require_cut},
    invalid,
    observe::{StdioIdentity, sealed_read_pipe, stdio},
    observer::{Client, Reply, SupervisorCut},
    oci::workspace_tool::{self as tool, Scope},
    pipe::InputPipe,
    resources::{Placement, Prepared, open, protected},
    runtime::{self, Cli, Op},
    selection::{Selection, group_empty, launch_clock, until_wall, wall},
    wait::WorkspaceWaitOwner,
};
use crate::pi_docker::coding::{CodingRelayRead, CodingToolIntent, OneInitToolResult};
use serde_json::{Value, json};
use slice_campaign::controlled_builder_admission::direct_runc::RelayEffectFence;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io,
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt},
        net::UnixListener,
    },
    path::Path,
    time::Instant,
};

const RESULT_MAX: usize = 60_000;

pub(in crate::direct_runc) struct Actuator<'a> {
    pub(in crate::direct_runc) plan: &'a OciPlan,
    pub(in crate::direct_runc) selection: &'a Selection,
    pub(in crate::direct_runc) prepared: &'a Prepared,
    pub(in crate::direct_runc) placement: &'a Placement,
    pub(in crate::direct_runc) fence: &'a RelayEffectFence,
    pub(in crate::direct_runc) observer: &'a mut Client,
    pub(in crate::direct_runc) observer_generation: &'a InitGeneration,
    pub(in crate::direct_runc) session: &'a str,
    pub(in crate::direct_runc) deadline: Instant,
    pub(in crate::direct_runc) deadline_ms: u64,
}

impl CodingRelayRead for Actuator<'_> {
    fn read(&mut self, offset: u64) -> crate::Result<Vec<u8>> {
        Ok(self.observer.hosted_tail(offset, self.deadline)?)
    }

    fn checkpoint_one_init_provider(
        &mut self,
        reservation: &crate::pi_docker::coding::hosted::OneInitReservation,
    ) -> crate::Result<()> {
        if reservation.attempt_id != self.plan.attempt_id()
            || reservation.session_id != self.session
        {
            return Err(invalid("provider crash witness crossed relay scope").into());
        }
        self.live(self.deadline_ms, self.deadline)?;
        self.fence.while_current(|| {
            launch_clock(self.deadline_ms, self.deadline)?;
            super::accounting::checkpoint(&self.prepared.dir, reservation)
        })?;
        Ok(())
    }

    fn one_init_provider_fence(&self) -> Option<&dyn crate::pi_docker::coding::hosted::OneInitNetworkFence> {
        Some(self)
    }

    fn one_init_workspace_exec(
        &mut self,
        intent: &CodingToolIntent,
        command: &str,
        deadline_ms: u64,
    ) -> crate::Result<OneInitToolResult> {
        Ok(self.execute(intent, command, deadline_ms)?)
    }

    fn check_one_init_workspace(
        &mut self,
        settlements: &BTreeMap<String, String>,
        manifest_sha256: &str,
    ) -> crate::Result<()> {
        self.live(self.deadline_ms, self.deadline)?;
        let hashed: BTreeMap<String, &str> = settlements.iter()
            .map(|(id, sha)| (digest(id.as_bytes()), sha.as_str()))
            .collect();
        if hashed.is_empty() || hashed.len() != settlements.len() {
            return Err(invalid("workspace call identity digest crossed").into());
        }
        let set_sha = digest(&serde_json::to_vec(&hashed)?);
        // This terminal-history cut has no transition back to writable. A
        // failed or uncertain remount cannot authorize sealing or replay.
        let backing = self.fence.while_current(|| {
            launch_clock(self.deadline_ms, self.deadline)?;
            tool::idle(self.plan)?;
            if !group_empty(&self.selection.cli()?)? {
                return Err(invalid("workspace CLI still active at writer barrier"));
            }
            super::staging::seal_workspace(self.plan)
        })?;
        let Reply::WorkspaceSealed { digest: sealed } = self
            .observer
            .workspace_seal(set_sha.clone(), manifest_sha256.into(), self.deadline)?
        else {
            return Err(invalid("workspace command scope was not independently sealed").into());
        };
        let (record, actual): (Value, _) = get_json(&self.prepared.dir, "workspace-sealed.json")?;
        if sealed != actual
            || record["schema"] != "work-engine.direct-runc.workspace-sealed.v2"
            || record["observer"] != json!(self.observer_generation)
            || record["workspace"] != json!(backing)
            || record["workspaceSuperblockReadOnly"] != true
            || record["settlementsSha256"] != set_sha
            || record["manifestSha256"] != manifest_sha256
        {
            return Err(invalid("workspace seal digest crossed").into());
        }
        Ok(())
    }
}

impl crate::pi_docker::coding::hosted::OneInitNetworkFence for Actuator<'_> {
    fn edge(&self, until_ms: i64, effect: &mut dyn FnMut() -> io::Result<()>) -> crate::Result<()> {
        let by_ms = self.deadline_ms.min(u64::try_from(until_ms).map_err(invalid)?);
        self.live(by_ms, self.deadline)?;
        Ok(self.fence.while_current(|| {
            super::super::selection::launch_clock(by_ms, self.deadline)?;
            effect()
        })?)
    }
}

impl Actuator<'_> {
    fn execute(
        &mut self,
        intent: &CodingToolIntent,
        command: &str,
        deadline_ms: u64,
    ) -> io::Result<OneInitToolResult> {
        let by_ms = self.deadline_ms.min(deadline_ms);
        let schedule = self.selection.schedule();
        let deadline = self.deadline.min(until_wall(
            by_ms,
            schedule.launch_until_ms - schedule.start_at_ms,
        )?);
        self.live(by_ms, deadline)?;
        self.fence.while_current(|| Ok(()))?;
        let workspace = observe_workspace(self.plan)?;
        let scope = Scope::project(self.plan, intent, self.session, workspace, wall()?, by_ms)?;
        let frame = tool::command_frame(intent, command)?;
        tool::idle(self.plan)?;
        let frontier = Frontier::arm_workspace_tool(
            self.plan.attempt_id(),
            &scope,
            &self.selection.placement.workload_parent,
        )?;
        let limit = SupervisorCut::new(deadline, by_ms);
        let Reply::WorkspaceArmed { digest: arm } =
            self.observer.workspace_arm(intent.clone(), by_ms, limit)?
        else {
            return Err(invalid("workspace tool observer did not arm"));
        };
        let evidence = limit.verify(|| {
            let evidence = tool::call_archive(self.plan, &scope)?;
            let (record, readback): (Value, _) = get_json(&evidence, "arm.json")?;
            if arm != readback
                || record["subject"] != scope.site().id
                || record["observer"] != json!(self.observer_generation)
                || record["configSha256"] != digest(scope.config())
                || record["commandSha256"] != intent.command_sha256
                || record["workspace"] != json!(scope.workspace())
                || record["deadlineMs"] != by_ms
                || record["initialLeafAbsent"] != true
            {
                return Err(invalid("workspace tool arm digest or scope crossed"));
            }
            Ok(evidence)
        })?;
        let mut call = Call {
            scope,
            frontier,
            evidence,
            cli: Cli::new(),
            waiter: None,
            init: None,
            slot_touched: false,
            create_attempted: false,
            delete_attempted: false,
        };
        match call.transact(self, &frame, deadline, by_ms) {
            Ok(result) => Ok(result),
            Err(_) => {
                // The tool input and both read pipes have been closed by the
                // acting stack. No further relay frame or tool retry follows.
                let disposed = call.abort(self);
                let _ = save_json(
                    &call.evidence,
                    "abort.json",
                    &json!({
                        "schema":"work-engine.direct-runc.workspace-tool-abort.v1",
                        "subject":call.scope.site().id,
                        "cleanupEffectConfirmed":disposed.is_ok(), "independentlySettled":false,
                    }),
                );
                Err(invalid(
                    "workspace tool stopped without an independently settled result",
                ))
            }
        }
    }

    fn live(&self, wall_until: u64, deadline: Instant) -> io::Result<()> {
        self.placement.gate()?;
        launch_clock(wall_until, deadline)
    }

    fn cleanup_deadline(&self) -> io::Result<Instant> {
        let schedule = self.selection.schedule();
        until_wall(
            schedule.cleanup_until_ms,
            schedule.cleanup_until_ms - schedule.start_at_ms,
        )
    }

    fn cleanup(&self, deadline: Instant) -> io::Result<()> {
        self.selection.cleanup_clock(deadline)?;
        self.selection.cleanup(self.plan, &self.prepared.dir)?;
        self.placement.survivor()
    }
}

struct Call {
    scope: Scope,
    frontier: Frontier,
    evidence: File,
    cli: Cli,
    waiter: Option<WorkspaceWaitOwner>,
    init: Option<InitGeneration>,
    slot_touched: bool,
    create_attempted: bool,
    delete_attempted: bool,
}

impl Call {
    fn transact(
        &mut self,
        ctx: &mut Actuator<'_>,
        frame: &[u8],
        deadline: Instant,
        by_ms: u64,
    ) -> io::Result<OneInitToolResult> {
        ctx.live(by_ms, deadline)?;
        ctx.prepared.recheck(ctx.plan)?;
        ctx.selection.check_workspace_tool_mount(ctx.plan)?;
        tool::idle(ctx.plan)?;
        let workdir = open(&ctx.plan.allocation().join("workspace"), true)?;
        if &DirectoryIdentity::observe(&workdir)? != self.scope.workspace() {
            return Err(invalid("workspace mount crossed acting scope"));
        }
        let site = self.scope.site();
        let bundle = protected(&site.allocation.join("b"), 0o700)?;
        let slot = protected(site.allocation, 0o700)?;
        let group = ctx.selection.cli()?;
        let mut input = InputPipe::new()?;
        let (mut out, stdout) = OutputPipe::new()?;
        let (mut err, stderr) = OutputPipe::new()?;
        let pipes = StdioIdentity {
            input: input.identity_for_observer(),
            stdout: out.identity()?,
            stderr: err.identity()?,
            relay: None,
        };
        let endpoints = (input.take_create_stdin()?, stdout, stderr);
        self.waiter = Some(WorkspaceWaitOwner::enter(
            site.id,
            self.evidence.try_clone()?,
        )?);
        self.slot_touched = true;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(site.allocation.join("r"))?;
        save(&bundle, "config.json", self.scope.config())?;
        let listener = UnixListener::bind(site.allocation.join("p"))?;
        listener.set_nonblocking(true)?;
        slot.sync_all()?;
        let check = |ctx: &Actuator<'_>| ctx.live(by_ms, deadline);
        let current =
            |ctx: &Actuator<'_>| check(ctx).and_then(|()| ctx.fence.while_current(|| Ok(())));
        if !self.frontier.is_absent()? {
            return Err(invalid("workspace tool frontier appeared before Create"));
        }
        save_json(
            &self.evidence,
            "create-dispatch.json",
            &json!({
                "subject":site.id, "configSha256":digest(self.scope.config()),
                "runtimeSha256":ctx.selection.resources.runc_executable_sha256,
            }),
        )?;
        self.create_attempted = true;
        ctx.fence.while_current(|| {
            self.cli.spawn_workspace_tool(
                Op::Create,
                &group,
                &self.scope,
                ctx.prepared,
                Some(endpoints),
                (deadline, || check(ctx)),
            )
        })?;
        let pidfd = runtime::accept_pidfd(listener, &self.cli, deadline, || current(ctx))?;
        if !self.cli.wait(deadline, || current(ctx))?.success() || !group_empty(&group)? {
            return Err(invalid("workspace tool stock Create not confirmed"));
        }
        let init = runtime::read_site_init(site)?;
        let waiter = self
            .waiter
            .as_mut()
            .ok_or_else(|| invalid("workspace tool wait owner missing"))?;
        waiter.bind(init.clone(), pidfd)?;
        self.init = Some(init.clone());
        self.frontier.bind_live(&init)?;
        if stdio(init.pid, 0, libc::O_RDONLY as u32)? != pipes.input
            || waiter.check_pre_start()? != &init
        {
            return Err(invalid(
                "workspace tool Created stdin or wait rights crossed",
            ));
        }
        let writer = input.seal_workspace(pipes.input, ctx.plan.principal())?;
        let held = require_cut(
            &self.evidence,
            "held",
            &init,
            ctx.observer_generation,
            || {
                let limit = SupervisorCut::new(deadline, by_ms);
                let Reply::WorkspaceApplied { digest } =
                    ctx.observer.workspace_held(init.clone(), pipes, limit)?
                else {
                    return Err(invalid("workspace tool Created readback unavailable"));
                };
                limit.verify(|| {
                    checked_cut(
                        &self.evidence,
                        "applied-created.json",
                        "held",
                        &digest,
                        &init,
                        ctx.observer_generation,
                    )
                })?;
                Ok(digest)
            },
        )?;
        ctx.prepared.recheck(ctx.plan)?;
        ctx.selection.check_workspace_tool_mount(ctx.plan)?;
        let gate_start = || {
            if waiter.check_pre_start()? != &init {
                return Err(invalid("workspace tool wait identity changed"));
            }
            writer.recheck(pipes.input)?;
            sealed_read_pipe(init.pid, 0, pipes.input)?;
            check(ctx)
        };
        self.frontier.live(&init)?;
        ctx.fence.while_current(|| {
            self.cli.spawn_workspace_tool(
                Op::Start,
                &group,
                &self.scope,
                ctx.prepared,
                None,
                (deadline, gate_start),
            )
        })?;
        if !self.cli.wait(deadline, || current(ctx))?.success() || !group_empty(&group)? {
            return Err(invalid("workspace tool stock Start not confirmed"));
        }
        let running = require_cut(
            &self.evidence,
            "running",
            &init,
            ctx.observer_generation,
            || {
                let limit = SupervisorCut::new(deadline, by_ms);
                let Reply::WorkspaceApplied { digest } = ctx.observer.workspace_running(limit)?
                else {
                    return Err(invalid("workspace tool running readback unavailable"));
                };
                limit.verify(|| {
                    checked_cut(
                        &self.evidence,
                        "applied-running.json",
                        "running",
                        &digest,
                        &init,
                        ctx.observer_generation,
                    )?;
                    let (record, recheck): (Value, _) =
                        get_json(&self.evidence, "applied-running.json")?;
                    if recheck != digest
                        || record["heldSha256"] != held
                        || record["subject"] != site.id
                    {
                        return Err(invalid("workspace tool running cut crosses Created join"));
                    }
                    Ok(())
                })?;
                Ok(digest)
            },
        )?;
        ctx.prepared.recheck(ctx.plan)?;
        ctx.selection.check_workspace_tool_mount(ctx.plan)?;
        writer.deliver(pipes.input, frame, deadline, |write| {
            ctx.fence.while_current(|| {
                check(ctx)?;
                self.frontier.bind_live(&init)?;
                if waiter.check_pre_start()? != &init {
                    return Err(invalid("workspace tool live init identity differs"));
                }
                sealed_read_pipe(init.pid, 0, pipes.input)?;
                write()
            })
        })?;
        save_json(
            &self.evidence,
            "delivery.json",
            &json!({
                "subject":site.id, "runningSha256":running, "frameSha256":digest(frame), "bytes":frame.len(),
            }),
        )?;
        let exit = loop {
            current(ctx)?;
            out.drain_tick()?;
            err.drain_tick()?;
            let _ = capture(&out, &err)?;
            if let Some(exit) = waiter.collect_ready()? {
                break exit;
            }
            waiter.wait_tick(deadline)?;
        };
        let exit_code = exit.ordinary_code()?;
        let (_, exit_sha): (Value, _) = get_json(&self.evidence, "exit.json")?;
        let (stdout, stderr, done) = loop {
            current(ctx)?;
            out.drain_tick()?;
            err.drain_tick()?;
            let (a, b, done) = capture(&out, &err)?;
            if done {
                break (a.to_vec(), b.to_vec(), done);
            }
            runtime::tick();
        };
        save_json(
            &self.evidence,
            "capture.json",
            &json!({
                "exitSha256":exit_sha, "bothEof":done,
                "stdoutSha256":digest(&stdout), "stderrSha256":digest(&stderr),
                "stdoutBytes":stdout.len(), "stderrBytes":stderr.len(),
            }),
        )?;
        self.frontier.end()?;
        let limit = SupervisorCut::new(deadline, by_ms);
        let Reply::WorkspaceEnd { digest: end } = ctx.observer.workspace_end(limit)? else {
            return Err(invalid(
                "workspace tool empty leaf not independently verified",
            ));
        };
        limit.verify(|| {
            let (record, sha): (Value, _) = get_json(&self.evidence, "end.json")?;
            if sha != end
                || record["exitSha256"] != exit_sha
                || record["runningSha256"] != running
                || record["observer"] != json!(ctx.observer_generation)
                || record["cliEmpty"] != true
            {
                return Err(invalid("workspace tool independently empty digest crossed"));
            }
            Ok(())
        })?;
        self.dispose(ctx, ctx.cleanup_deadline()?.min(deadline), true)?;
        let limit = SupervisorCut::new(deadline, by_ms);
        let Reply::WorkspaceSettled { digest: settled } = ctx.observer.workspace_settled(limit)?
        else {
            return Err(invalid(
                "workspace tool disposal was not independently settled",
            ));
        };
        limit.verify(|| {
            let (record, sha): (Value, _) = get_json(&self.evidence, "settled.json")?;
            if sha != settled
                || record["subject"] != self.scope.site().id
                || record["endSha256"] != end
                || record["workspace"] != json!(self.scope.workspace())
                || record["observer"] != json!(ctx.observer_generation)
                || record["leafAbsent"] != true
                || record["cliEmpty"] != true
                || record["slotIdle"] != true
            {
                return Err(invalid("workspace tool settlement bytes crossed"));
            }
            Ok(())
        })?;
        let check_settled = || {
            check(ctx)?;
            if !self.frontier.is_absent()? || !group_empty(&group)? {
                return Err(invalid("workspace tool writer reappeared after settlement"));
            }
            Ok(())
        };
        if &observe_workspace(ctx.plan)? != self.scope.workspace() {
            return Err(invalid("settled workspace backing crossed"));
        }
        check_settled()?;
        let workspace = workspace::settled_inventory(&workdir, &|| launch_clock(by_ms, deadline))?;
        check_settled()?;
        if &observe_workspace(ctx.plan)? != self.scope.workspace() {
            return Err(invalid("settled workspace backing changed during scan"));
        }
        current(ctx)?;
        Ok(OneInitToolResult {
            exit_code,
            stdout,
            stderr,
            retirement_sha256: settled,
            workspace,
        })
    }

    fn abort(&mut self, ctx: &Actuator<'_>) -> io::Result<()> {
        if !self.slot_touched {
            return Ok(());
        }
        let deadline = ctx.cleanup_deadline()?;
        ctx.cleanup(deadline)?;
        let group = ctx.selection.cli()?;
        self.cli.cutoff(&group, deadline, |_| ())?;
        if self.create_attempted && !self.frontier.is_absent()? {
            ctx.cleanup(deadline)?;
            if !self.frontier.empty()? {
                self.frontier.kill_marked_leaf()?;
            }
            while !self.frontier.empty()? {
                ctx.cleanup(deadline)?;
                runtime::tick();
            }
        }
        if let Some(waiter) = self.waiter.as_mut().filter(|_| self.init.is_some()) {
            if absent(&self.evidence, "exit.json")? {
                loop {
                    ctx.cleanup(deadline)?;
                    if waiter.collect_ready()?.is_some() {
                        break;
                    }
                    waiter.wait_tick(deadline)?;
                }
            }
            if absent(&self.evidence, "reap.json")? {
                return Err(invalid("workspace tool exact reaping unsettled"));
            }
        } else if self.create_attempted {
            return Err(invalid(
                "workspace tool Create status or wait ownership unresolved",
            ));
        }
        self.dispose(ctx, deadline, false)
    }

    /// Shared normal/abort site cleanup. Normal caller already consumed the
    /// independent empty-leaf cut; abort acts only under separate disposal.
    /// A possibly accepted Delete is never replayed.
    fn dispose(&mut self, ctx: &Actuator<'_>, deadline: Instant, normal: bool) -> io::Result<()> {
        ctx.cleanup(deadline)?;
        ctx.prepared.recheck(ctx.plan)?;
        ctx.selection.check_workspace_tool_mount(ctx.plan)?;
        let group = ctx.selection.cli()?;
        let site = self.scope.site();
        let slot = protected(site.allocation, 0o700)?;
        let state_exists = !absent(&slot, "r")?;
        if !group_empty(&group)? || (!self.frontier.is_absent()? && !self.frontier.empty()?) {
            return Err(invalid("workspace tool writer remains before cleanup"));
        }
        let state = state_exists && runtime::state_guard(site, &self.frontier, self.init.as_ref())?;
        if normal && !state {
            return Err(invalid(
                "normal workspace tool cleanup lost exact stock state",
            ));
        }
        if state {
            if std::mem::replace(&mut self.delete_attempted, true) {
                return Err(invalid("workspace tool Delete was already attempted"));
            }
            let deleted = self
                .cli
                .spawn_workspace_tool(
                    Op::Delete,
                    &group,
                    &self.scope,
                    ctx.prepared,
                    None,
                    (deadline, || ctx.cleanup(deadline)),
                )
                .and_then(|()| self.cli.wait(deadline, || ctx.cleanup(deadline)));
            if !deleted.is_ok_and(|status| status.success()) {
                ctx.cleanup(deadline)?;
                self.cli.cutoff(&group, deadline, |_| ())?;
                return Err(invalid("workspace tool ordinary Delete not confirmed"));
            }
        }
        if state_exists && runtime::state_guard(site, &self.frontier, self.init.as_ref())? {
            return Err(invalid("workspace tool state still present after disposal"));
        }
        if !self.frontier.is_absent()? {
            if !self.frontier.empty()? {
                return Err(invalid("workspace tool leaf became populated at disposal"));
            }
            ctx.cleanup(deadline)?;
            fs::remove_dir(&self.frontier.path)?;
        }
        ctx.cleanup(deadline)?;
        let bundle = protected(&site.allocation.join("b"), 0o700)?;
        if !absent(&bundle, "config.json")? {
            if get(&bundle, "config.json")? != self.scope.config() {
                return Err(invalid("workspace tool config crossed before removal"));
            }
            fs::remove_file(site.allocation.join("b/config.json"))?;
        }
        if state_exists {
            fs::remove_dir(site.allocation.join("r"))?;
        }
        remove_transient(&slot, site.allocation, "p", true)?;
        remove_transient(&slot, site.allocation, "init.pid", false)?;
        remove_transient(&slot, site.allocation, "runc.log", false)?;
        bundle.sync_all()?;
        slot.sync_all()?;
        tool::idle(ctx.plan)?;
        self.slot_touched = false;
        Ok(())
    }
}

fn remove_transient(slot: &File, path: &Path, name: &str, socket: bool) -> io::Result<()> {
    if absent(slot, name)? {
        return Ok(());
    }
    let path = path.join(name);
    let info = fs::symlink_metadata(&path)?;
    if info.uid() != 0
        || info.nlink() != 1
        || (if socket {
            !info.file_type().is_socket()
        } else {
            !info.is_file()
        })
    {
        return Err(invalid("workspace tool transient path crossed"));
    }
    fs::remove_file(path)
}

fn capture<'a>(out: &'a OutputPipe, err: &'a OutputPipe) -> io::Result<(&'a [u8], &'a [u8], bool)> {
    let (a, ao, ae) = out.observation();
    let (b, bo, be) = err.observation();
    if ao || bo || a.len().saturating_add(b.len()) > RESULT_MAX {
        return Err(invalid("workspace tool output exceeded combined bound"));
    }
    Ok((a, b, ae && be))
}
