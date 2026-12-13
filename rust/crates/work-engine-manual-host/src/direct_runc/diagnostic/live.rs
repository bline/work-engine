//! Composition of the fixed diagnostic transaction. The private entry
//! supplies only an exact selector for independently approved custody.
use super::super::{
    ExitCause, InitGeneration, InputPipe, OutputPipe, archive,
    containment::Frontier,
    invalid, launch,
    observe::{StdioIdentity, stdio},
    observer::{Client, DiagnosticChild, DiagnosticClose, Reply, SupervisorCut, diagnostic_close},
    pipe::UnwrittenInput,
    resources::Prepared,
    runtime::{self, Cli, Disposal as ExactDisposal, DisposalScope, Op},
    selection::{group_empty, launch_clock, until_wall, wall},
    wait::DiagnosticWaitOwner,
};
use super::{
    Disposal, Disposition, Fixture, Phase, Readback, Retirement, custody::Custody, export,
};
use serde::Serialize;
use serde_json::json;
use std::{
    fs::{self, File},
    io,
    os::{
        fd::OwnedFd,
        unix::{net::UnixListener, process::ExitStatusExt},
    },
    process::{ExitStatus, Stdio},
    time::Instant,
};

// The approval/reference gates must refuse *before* root-session setup, a
// reservation change, or any archive/effect mutation. This expects the future
// approved administrator to have already placed a fresh dedicated supervisor.
#[derive(Debug)]
pub(super) struct TransactionReport {
    pub outcome: io::Result<()>,
    pub evidence: io::Result<export::Evidence>,
}

pub(super) fn transaction(id: &str, selection_sha256: &str) -> io::Result<TransactionReport> {
    super::custody::check_selector(id, selection_sha256)?;
    launch::host_boundary()?;
    super::super::prepare::diagnostic_host_context()?;
    let custody = Custody::open(id, selection_sha256)?;
    let plan = &custody.plan;
    let supervisor = InitGeneration::observe(plan.attempt_id(), std::process::id())?;
    let wall_by = custody.schedule.launch_deadline(wall()?)?;
    let until = until_wall(wall_by, custody.schedule.max_run_ms)?;
    let gate = || live_gate(&custody, &supervisor, wall_by, until);
    gate()?;
    let prepared = Prepared::open_diagnostic(plan, custody.resources(), None)?;
    let evidence = custody.archive()?;
    let mut frontier = Frontier::arm_diagnostic(plan.attempt_id(), custody.workload_parent())?;
    custody.fresh(&prepared, &evidence)?;
    super::super::prepare::diagnostic_principal_readback(plan.principal())?;
    if !frontier.is_absent()? {
        return Err(invalid("diagnostic workload frontier already exists"));
    }
    let cleanup_by = until_wall(
        custody.schedule.cleanup_until_ms,
        custody.schedule.cleanup_until_ms - custody.schedule.start_at_ms,
    )?;
    custody.cleanup(&supervisor, &prepared.dir, cleanup_by)?;

    gate()?;
    // Persist the one owner before any stock Create. A partial prepare or
    // failed observer Arm is not permission to retry or remove a fresh root.
    let waiter = DiagnosticWaitOwner::enter(plan.attempt_id(), evidence.try_clone()?)?;
    let mut entered = false;
    let mut setup_close = None;
    let outcome = (|| {
        prepared.archive_prepared_mount(plan, &evidence)?;
        archive::save(&evidence, "config.selected.json", plan.config().0)?;
        let mut input = InputPipe::new()?;
        let (out, out_writer) = OutputPipe::new()?;
        let (err, err_writer) = OutputPipe::new()?;
        let pipes = StdioIdentity {
            input: input.identity_for_observer(),
            stdout: out.identity()?,
            stderr: err.identity()?,
            relay: None,
        };
        let endpoints = (input.take_create_stdin()?, out_writer, err_writer);
        gate()?;
        let mut observer = Client::spawn_diagnostic(out, err, &prepared.runtime)?;
        let armed = (|| {
            let generation = InitGeneration::observe(plan.attempt_id(), observer.pid())?;
            let reply = observer.arm_diagnostic(
                supervisor.clone(),
                selection_sha256.to_owned(),
                wall_by,
                until,
            )?;
            let Reply::Armed {
                observer: bound, ..
            } = reply
            else {
                return Err(reply_error("diagnostic observer Arm refused", reply));
            };
            if generation != bound || supervisor.boot_id != bound.boot_id {
                return Err(invalid(
                    "diagnostic observer Arm returned another generation",
                ));
            }
            gate()?;
            Ok(bound)
        })();
        let observer_generation = arm_or_close(armed, &mut setup_close, || {
            observer.close_diagnostic(cleanup_by, |by| {
                custody.cleanup(&supervisor, &prepared.dir, by)
            })
        })?;
        let fixture = Live {
            custody: &custody,
            supervisor: supervisor.clone(),
            observer_generation,
            evidence: &evidence,
            prepared: Some(prepared),
            cli: Cli::new(),
            frontier: &mut frontier,
            observer,
            waiter,
            input: Some(input),
            sealed: None,
            endpoints: Some(endpoints),
            pipes,
            init: None,
            exited: false,
            runtime_scope_staged: false,
            create_edge_spent: false,
            create_accounting: CreateAccounting::default(),
            observer_close: None,
            until,
            wall_by,
            cleanup_by,
        };
        entered = true;
        super::run(fixture, &evidence, until, wall_by, Readback::Protected)
    })();
    let outcome = outcome.map_err(|reason| {
        if entered {
            return reason;
        }
        let archive = archive::save_json(
            &evidence,
            "diagnostic-setup-refused.json",
            &json!({
                "reason":reason.to_string(), "createAdmitted":false,
                "observerClosure":setup_close,"detachInferred":false,
                "scopedDisposal":"not-entered; retain prepared scratch and evidence"
            }),
        );
        match archive {
            Ok(_) => reason,
            Err(write) => invalid(format!(
                "{reason}; diagnostic setup refusal archive failed: {write}"
            )),
        }
    });
    // Export is independent of success. Keep the original disposition even
    // when archive readback failed, and available readback on refusal.
    Ok(TransactionReport {
        outcome,
        evidence: export::read(&custody, &evidence),
    })
}

fn arm_or_close(
    armed: io::Result<InitGeneration>,
    setup_close: &mut Option<DiagnosticClose>,
    close: impl FnOnce() -> DiagnosticClose,
) -> io::Result<InitGeneration> {
    armed.map_err(|reason| {
        let closed = close();
        let message = invalid(format!("{reason}; observer closure: {}", json!(closed)));
        *setup_close = Some(closed);
        message
    })
}

fn live_gate(
    c: &Custody,
    supervisor: &InitGeneration,
    wall_by: u64,
    until: Instant,
) -> io::Result<()> {
    launch_clock(wall_by, until)?;
    c.gate(supervisor)?;
    launch_clock(wall_by, until)
}

fn reply_error(prefix: &str, reply: Reply) -> io::Error {
    match reply {
        Reply::Unavailable { reason } => invalid(format!("{prefix}: {reason}")),
        _ => invalid(prefix),
    }
}

struct Live<'a> {
    custody: &'a Custody,
    supervisor: InitGeneration,
    observer_generation: InitGeneration,
    evidence: &'a File,
    prepared: Option<Prepared>,
    cli: Cli,
    frontier: &'a mut Frontier,
    observer: Client,
    waiter: DiagnosticWaitOwner,
    input: Option<InputPipe>,
    sealed: Option<UnwrittenInput>,
    endpoints: Option<(Stdio, Stdio, Stdio)>,
    pipes: StdioIdentity,
    init: Option<InitGeneration>,
    exited: bool,
    runtime_scope_staged: bool,
    create_edge_spent: bool,
    create_accounting: CreateAccounting,
    observer_close: Option<DiagnosticClose>,
    until: Instant,
    wall_by: u64,
    cleanup_by: Instant,
}

#[derive(Debug, Serialize)]
struct CliStatus {
    code: Option<i32>,
    signal: Option<i32>,
    raw: i32,
    success: bool,
}

impl From<ExitStatus> for CliStatus {
    fn from(status: ExitStatus) -> Self {
        Self {
            code: status.code(),
            signal: status.signal(),
            raw: status.into_raw(),
            success: status.success(),
        }
    }
}

#[derive(Default, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
enum Bind {
    #[default]
    NoTransfer,
    Pending {
        reason: String,
    },
    Validated {
        init: InitGeneration,
    },
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateAccounting {
    normal_status: Option<CliStatus>,
    wait_error: Option<String>,
    create_status_write: Option<Result<(), String>>,
    cli_group: Option<Result<bool, String>>,
    scoped_cutoff_status: Option<CliStatus>,
    bind: Bind,
}

impl CreateAccounting {
    #[allow(clippy::too_many_arguments)]
    fn post_accept(
        &mut self,
        waiter: &mut DiagnosticWaitOwner,
        bound_init: &mut Option<InitGeneration>,
        pidfd: OwnedFd,
        sink: &File,
        wait: impl FnOnce() -> io::Result<ExitStatus>,
        group: impl FnOnce() -> io::Result<bool>,
        read_init: impl FnOnce() -> io::Result<InitGeneration>,
        bind: impl FnOnce(&mut DiagnosticWaitOwner, InitGeneration) -> io::Result<()>,
    ) -> io::Result<InitGeneration> {
        waiter.received(pidfd);
        let status = match wait() {
            Ok(status) => CliStatus::from(status),
            Err(e) => {
                self.wait_error = Some(e.to_string());
                self.bind = Bind::Pending {
                    reason: "normal Create CLI settlement not observed".into(),
                };
                return Err(invalid(format!(
                    "Create CLI wait refused: {e}; original transfer retained, wait binding unestablished"
                )));
            }
        };
        let success = status.success;
        self.normal_status = Some(status);
        let write = archive::save_json(sink, "diagnostic-create-cli.json", &self.normal_status);
        self.create_status_write = Some(write.as_ref().map(|_| ()).map_err(ToString::to_string));
        let group = group();
        self.cli_group = Some(group.as_ref().copied().map_err(ToString::to_string));

        // Account safely for the same transfer even on nonzero settlement or
        // a write collision. Neither a saved status nor an empty CLI group
        // is the proof of generation/adoption/wait rights.
        let binding = self.prove_binding(waiter, bound_init, read_init, bind);
        let mut refused = Vec::new();
        if !success {
            refused.push(format!(
                "Create CLI status not successful: {:?}",
                self.normal_status
            ));
        }
        if let Err(e) = write {
            refused.push(format!("diagnostic-create-cli.json archive failed: {e}"));
        }
        match group {
            Ok(true) => (),
            Ok(false) => refused.push("Create CLI group not empty".into()),
            Err(e) => refused.push(format!("Create CLI group check refused: {e}")),
        }
        if refused.is_empty() {
            binding
        } else {
            if let Err(e) = binding {
                refused.push(e.to_string());
            }
            Err(invalid(refused.join("; ")))
        }
    }

    fn prove_binding(
        &mut self,
        waiter: &mut DiagnosticWaitOwner,
        bound_init: &mut Option<InitGeneration>,
        read_init: impl FnOnce() -> io::Result<InitGeneration>,
        bind: impl FnOnce(&mut DiagnosticWaitOwner, InitGeneration) -> io::Result<()>,
    ) -> io::Result<InitGeneration> {
        match read_init().and_then(|init| {
            bind(waiter, init.clone())?;
            Ok(init)
        }) {
            Ok(init) => {
                self.bind = Bind::Validated { init: init.clone() };
                *bound_init = Some(init.clone());
                Ok(init)
            }
            Err(e) => {
                self.bind = Bind::Pending {
                    reason: e.to_string(),
                };
                Err(invalid(format!(
                    "original Create transfer retained, wait binding unestablished: {e}"
                )))
            }
        }
    }

    fn at_cutoff_settlement(
        &mut self,
        status: ExitStatus,
        waiter: &mut DiagnosticWaitOwner,
        bound_init: &mut Option<InitGeneration>,
        read_init: impl FnOnce() -> io::Result<InitGeneration>,
        bind: impl FnOnce(&mut DiagnosticWaitOwner, InitGeneration) -> io::Result<()>,
    ) {
        // Never program a normal Create status from containment. An earlier
        // attempted bind is not repeated; only the pending wait-error branch
        // can now have its first independent proof of settlement.
        if self.wait_error.is_some() {
            self.scoped_cutoff_status = Some(status.into());
            let _ = self.prove_binding(waiter, bound_init, read_init, bind);
        }
    }
}

impl Fixture for Live<'_> {
    fn preflight(&mut self) -> io::Result<InitGeneration> {
        // No new setup effects; only an exact, already armed observer enters
        // the owner. A failed currentness recheck is conservatively recorded
        // by Create after the owner has assumed the one staged scope.
        Ok(self.observer_generation.clone())
    }

    fn create(&mut self) -> io::Result<InitGeneration> {
        let plan = &self.custody.plan;
        let p = self
            .prepared
            .as_ref()
            .ok_or_else(|| invalid("no diagnostic prepared custody"))?;
        let c = self.custody;
        let supervisor = &self.supervisor;
        let (wall_by, until) = (self.wall_by, self.until);
        let gate = || live_gate(c, supervisor, wall_by, until);
        gate()?;
        p.recheck(plan)?;
        plan.require_create_window(wall()?)?;
        if !self.frontier.is_absent()? {
            return Err(invalid(
                "diagnostic workload frontier not absent before setup",
            ));
        }
        archive::save(&p.bundle, "config.json", plan.config().0)?;
        fs::create_dir(plan.allocation().join("r"))?;
        self.runtime_scope_staged = true;
        let listener = UnixListener::bind(plan.allocation().join("p"))?;
        listener.set_nonblocking(true)?;
        p.dir.sync_all()?;
        let endpoints = self
            .endpoints
            .take()
            .ok_or_else(|| invalid("Create endpoints already spent"))?;
        let create_edge_spent = &mut self.create_edge_spent;
        let at_create = || {
            gate()?;
            c.cleanup(supervisor, &p.dir, self.cleanup_by)?;
            p.recheck(plan)?;
            if !self.frontier.is_absent()? {
                return Err(invalid("diagnostic cgroup appeared before actual Create"));
            }
            gate()?;
            // The next step may dispatch Create; never infer no-init from a
            // missing reply, state file or empty cgroup after this point.
            *create_edge_spent = true;
            Ok(())
        };
        self.cli.spawn(
            Op::Create,
            &c.cli()?,
            plan,
            p,
            Some(endpoints.into()),
            (until, at_create),
        )?;
        let pidfd = runtime::accept_pidfd(listener, &self.cli, until, gate)?;
        let init = self.create_accounting.post_accept(
            &mut self.waiter,
            &mut self.init,
            pidfd,
            self.evidence,
            || self.cli.wait(until, gate),
            || group_empty(&c.cli()?),
            || runtime::read_init(plan),
            DiagnosticWaitOwner::bind_received,
        )?;
        let mut reached = launch::preheld_reached(&init, self.pipes.input);
        let seal = (|| {
            let leaf = self
                .frontier
                .bind_live(&init)
                .and_then(super::super::DirectoryIdentity::observe);
            let seen = launch::after_preheld_leaf(leaf, &mut reached, |reached| {
                launch::held_stdin(init.pid, 0, self.pipes.input, reached)
            })?;
            if self.waiter.check_pre_start()? != &init {
                return Err(invalid(
                    "sealed diagnostic pipe crosses the exact Held init",
                ));
            }
            gate()?;
            self.input
                .take()
                .ok_or_else(|| invalid("diagnostic stdin already spent"))?
                .seal_unwritten(seen, plan.principal())
        })();
        self.sealed = Some(seal.map_err(|e| launch::preheld_failure(self.evidence, reached, e))?);
        Ok(init)
    }

    fn observe(
        &mut self,
        phase: Phase,
        init: &InitGeneration,
        limit: SupervisorCut,
    ) -> io::Result<String> {
        match phase {
            Phase::Held => {
                let reply = self
                    .observer
                    .diagnostic_held(init.clone(), self.pipes, limit)?;
                match reply {
                    Reply::Held { digest } => Ok(digest),
                    _ => Err(reply_error("independent diagnostic Held refused", reply)),
                }
            }
            Phase::Running => loop {
                limit.check()?;
                if self.waiter.check_pre_start()? != init {
                    return Err(invalid("Running no longer identifies the original init"));
                }
                let reply = self.observer.diagnostic_ready(limit)?;
                match reply {
                    Reply::Pending => runtime::tick(),
                    Reply::DiagnosticReady { digest } => break Ok(digest),
                    _ => break Err(reply_error("independent diagnostic Running refused", reply)),
                }
            },
        }
    }

    #[cfg(test)]
    fn read_member(&self, _: &str) -> io::Result<Vec<u8>> {
        Err(invalid(
            "production readback cannot substitute scripted bytes",
        ))
    }

    fn start(&mut self, init: &InitGeneration) -> io::Result<()> {
        let p = self
            .prepared
            .as_ref()
            .ok_or_else(|| invalid("no diagnostic prepared custody"))?;
        let c = self.custody;
        let plan = &c.plan;
        let supervisor = &self.supervisor;
        let (wall_by, until) = (self.wall_by, self.until);
        let gate = || live_gate(c, supervisor, wall_by, until);
        let at_start = || {
            gate()?;
            c.cleanup(supervisor, &p.dir, self.cleanup_by)?;
            p.recheck(plan)?;
            if self.waiter.check_pre_start()? != init || self.init.as_ref() != Some(init) {
                return Err(invalid("adopted diagnostic init changed before Start"));
            }
            self.frontier.live(init)?;
            self.sealed
                .as_ref()
                .ok_or_else(|| invalid("no sealed diagnostic stdin"))?
                .recheck(self.pipes.input)?;
            for (fd, access, expected) in [
                (0, libc::O_RDONLY, self.pipes.input),
                (1, libc::O_WRONLY, self.pipes.stdout),
                (2, libc::O_WRONLY, self.pipes.stderr),
            ] {
                if stdio(init.pid, fd, access as u32)? != expected {
                    return Err(invalid("diagnostic stdio changed at Start edge"));
                }
            }
            gate()
        };
        self.cli
            .spawn(Op::Start, &c.cli()?, plan, p, None, (until, at_start))?;
        let status = self.cli.wait(until, gate)?;
        archive::save_json(
            self.evidence,
            "diagnostic-start-cli.json",
            &json!({
                "code":status.code(), "success":status.success()
            }),
        )?;
        if !status.success() || !group_empty(&c.cli()?)? {
            return Err(invalid(
                "diagnostic one Start or CLI retirement unconfirmed",
            ));
        }
        Ok(())
    }

    fn dispose(&mut self, mode: Disposal) -> Disposition {
        self.endpoints.take();
        let mut d = retire_or_contain(self, mode, Self::natural, Self::contain, Self::finish);
        d.observer_close = self.observer_close.take();
        d.create_accounting = Some(std::mem::take(&mut self.create_accounting));
        d.init_reap_confirmed = self.exited;
        // The original pending descriptor, if unpromoted, remains in the
        // waiter through publication and is closed at terminal fixture drop.
        d
    }
}

pub(super) fn retire_or_contain<S>(
    state: &mut S,
    mode: Disposal,
    natural: impl FnOnce(&mut S) -> io::Result<()>,
    contain: impl FnOnce(&mut S) -> io::Result<()>,
    finish: impl FnOnce(&mut S) -> io::Result<()>,
) -> Disposition {
    let retirement = if mode == Disposal::Retire {
        match natural(state) {
            Ok(()) => {
                return Disposition {
                    retirement: Retirement::Passed,
                    cleanup: finish(state).into(),
                    ..Disposition::default()
                };
            }
            Err(e) => Retirement::Refused {
                reason: e.to_string(),
            },
        }
    } else {
        Retirement::NotAttempted
    };
    Disposition {
        retirement,
        cleanup: contain(state).into(),
        contained: true,
        ..Disposition::default()
    }
}

fn contain_scope<S>(
    state: &mut S,
    close: impl FnOnce(&mut S) -> bool,
    cutoff: impl FnOnce(&mut S) -> io::Result<()>,
    finish: impl FnOnce(&mut S) -> io::Result<()>,
) -> io::Result<()> {
    let closed = close(state);
    // Workload/CLI containment retains its independent admission even when
    // observer closure is unproved. Do not finish/unmount on that basis.
    cutoff(state)?;
    if !closed {
        return Err(invalid(
            "observer descriptor custody not proven closed; preserve mount",
        ));
    }
    finish(state)
}

fn verify_observer_retirement(
    observer: &mut impl DiagnosticChild,
    by: Instant,
    observed: &mut Option<DiagnosticClose>,
) -> io::Result<()> {
    let close = diagnostic_close(observer, by, None::<fn(Instant) -> io::Result<()>>);
    let result = if close.reaped && close.zero_exit {
        Ok(())
    } else {
        Err(invalid(format!(
            "observer did not exit naturally: {}",
            json!(close)
        )))
    };
    *observed = Some(close);
    result
}

fn close_observer_for_containment(
    observed: &mut Option<DiagnosticClose>,
    close: impl FnOnce() -> DiagnosticClose,
) -> bool {
    // An exit already observed during verification (even nonzero) proves
    // closure. An unsuccessful wait does not; retain the later close result.
    if observed.as_ref().is_some_and(|close| close.reaped) {
        return true;
    }
    let close = close();
    let reaped = close.reaped;
    *observed = Some(close);
    reaped
}

impl Live<'_> {
    fn natural(&mut self) -> io::Result<()> {
        launch_clock(self.wall_by, self.until)?;
        self.sealed
            .take()
            .ok_or_else(|| invalid("no unwritten input to close"))?
            .recheck(self.pipes.input)?;
        // The temporary unwritten end above has dropped. No write port exists.
        archive::save_json(
            self.evidence,
            "diagnostic-eof.json",
            &json!({
                "init":self.init,"stdin":self.pipes.input,"bytesWritten":0,"writerClosed":true
            }),
        )?;
        loop {
            launch_clock(self.wall_by, self.until)?;
            let reply = self.observer.pump(self.until)?;
            if !matches!(reply, Reply::Pumped) {
                return Err(reply_error("bounded capture failed", reply));
            }
            if let Some(exit) = self.waiter.collect_ready()? {
                self.exited = true;
                if exit.cause != (ExitCause::Exited { code: 0 }) {
                    return Err(invalid("diagnostic init did not exit naturally with zero"));
                }
                break;
            }
            self.waiter.wait_tick(self.until)?;
        }
        let reply = self.observer.diagnostic_terminal(self.cleanup_by)?;
        if !matches!(reply, Reply::Terminal) {
            return Err(reply_error("diagnostic terminal proof refused", reply));
        }
        verify_observer_retirement(
            &mut self.observer,
            self.cleanup_by,
            &mut self.observer_close,
        )
    }

    fn contain(&mut self) -> io::Result<()> {
        self.input.take();
        self.sealed.take();
        contain_scope(
            self,
            |s| {
                close_observer_for_containment(&mut s.observer_close, || {
                    s.observer.close_diagnostic(s.cleanup_by, |by| {
                        let p = s.prepared.as_ref().ok_or_else(|| {
                            invalid("no exact prepared observer cleanup ownership")
                        })?;
                        s.custody.cleanup(&s.supervisor, &p.dir, by)
                    })
                })
            },
            Self::cutoff_and_account,
            Self::finish,
        )
    }

    fn cutoff_and_account(&mut self) -> io::Result<()> {
        let c = self.custody;
        let p = self
            .prepared
            .as_ref()
            .ok_or_else(|| invalid("no exact prepared cleanup ownership"))?;
        if !self.runtime_scope_staged {
            return Err(invalid(
                "no fully staged runtime scope; retain partially prepared evidence",
            ));
        }
        let supervisor = &self.supervisor;
        let by = self.cleanup_by;
        let disposal = ExactDisposal {
            scope: DisposalScope::Diagnostic {
                custody: c,
                supervisor,
            },
            plan: &c.plan,
            deadline: by,
        };
        disposal.cutoff_with_cli_settlement(&mut self.cli, self.frontier, &p.dir, |status| {
            self.create_accounting.at_cutoff_settlement(
                status,
                &mut self.waiter,
                &mut self.init,
                || {
                    c.cleanup(supervisor, &p.dir, by)?;
                    runtime::read_init(&c.plan)
                },
                DiagnosticWaitOwner::bind_received,
            );
        })?;
        if self.create_edge_spent && self.init.is_none() {
            return Err(invalid(
                "possible Create without original waitable init; retain scratch after scoped cutoff",
            ));
        }
        if self.init.is_some() && !self.exited {
            loop {
                c.cleanup(supervisor, &p.dir, by)?;
                if self.waiter.collect_ready()?.is_some() {
                    self.exited = true;
                    break;
                }
                self.waiter.wait_tick(by)?;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        let c = self.custody;
        let p = self
            .prepared
            .take()
            .ok_or_else(|| invalid("diagnostic exact finish already spent"))?;
        let dir = p.dir.try_clone()?;
        let disposal = ExactDisposal {
            scope: DisposalScope::Diagnostic {
                custody: c,
                supervisor: &self.supervisor,
            },
            plan: &c.plan,
            deadline: self.cleanup_by,
        };
        disposal.finish(&mut self.cli, self.frontier, p, self.init.as_ref())?;
        c.cleanup(&self.supervisor, &dir, self.cleanup_by)?;
        if !self.frontier.is_absent()? || !archive::absent(&dir, "r")? {
            return Err(invalid("diagnostic exact finish not observed"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod repair_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn transaction_refuses_a_missing_approval_before_host_custody_or_effects() {
        let err = super::transaction(&"a".repeat(64), "").unwrap_err();
        assert!(
            err.to_string()
                .contains("expected exact diagnostic id and approval digest")
        );
    }
}
