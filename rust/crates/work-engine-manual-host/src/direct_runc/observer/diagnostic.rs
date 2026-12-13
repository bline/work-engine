//! A distinct child session on the shared private observer wire. No receiver
//! frame or Campaign identity crosses this route.
use super::super::{
    cut::PERSISTED_REASON_CHARS,
    diagnostic::custody::Custody,
    observe::{Cut, Subject, diagnostic_causes},
    wait::{DIAGNOSTIC_EXIT_SCHEMA, DiagnosticExit},
};
use super::*;

const READY: &[u8] = b"WE_ROOT_CANARY_READY\n";

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
enum Force {
    NotNeeded,
    // Passive-only verification ended without observing an exit.
    NotRequested,
    RefusedBeforeIssue { reason: String },
    Attempted { error: Option<String> },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::direct_runc) struct DiagnosticClose {
    pub reaped: bool,
    pub zero_exit: bool,
    exit: Option<String>,
    passive_error: Option<String>,
    force: Force,
    final_reap_error: Option<String>,
}

pub(in crate::direct_runc) trait DiagnosticChild {
    fn close_wire(&mut self);
    fn poll_exit(&mut self) -> io::Result<Option<std::process::ExitStatus>>;
    fn signal(&mut self) -> io::Result<()>;
}

impl DiagnosticChild for Client {
    fn close_wire(&mut self) {
        self.wire.shutdown(std::net::Shutdown::Both).ok();
    }

    fn poll_exit(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        // Child::try_wait returns the cached status after a reap.
        let status = self.child.try_wait()?;
        self.closed |= status.is_some();
        Ok(status)
    }

    fn signal(&mut self) -> io::Result<()> {
        self.child.kill()
    }
}

fn passive(child: &mut impl DiagnosticChild, by: Instant) -> io::Result<std::process::ExitStatus> {
    loop {
        if let Some(exit) = child.poll_exit()? {
            return Ok(exit);
        }
        within(by)?;
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub(in crate::direct_runc) fn diagnostic_close(
    child: &mut impl DiagnosticChild,
    cleanup_by: Instant,
    authorize_force: Option<impl FnOnce(Instant) -> io::Result<()>>,
) -> DiagnosticClose {
    child.close_wire();
    let passive_by = if authorize_force.is_some() {
        cleanup_by.min(Instant::now() + Duration::from_millis(300))
    } else {
        cleanup_by
    };
    let mut reaped = passive(child, passive_by);
    let mut close = DiagnosticClose {
        reaped: false,
        zero_exit: false,
        exit: None,
        passive_error: None,
        force: if reaped.is_ok() {
            Force::NotNeeded
        } else {
            Force::NotRequested
        },
        final_reap_error: None,
    };
    if let Err(e) = &reaped {
        close.passive_error = Some(e.to_string());
        if let Some(check) = authorize_force {
            let by = cleanup_by.min(Instant::now() + Duration::from_secs(2));
            // Recheck the original outstanding Child before entering the issue
            // edge. A failed target check is not permission to send a signal.
            match child.poll_exit() {
                Ok(Some(exit)) => {
                    reaped = Ok(exit);
                    close.force = Force::NotNeeded;
                }
                Ok(None) => match check(by) {
                    Ok(()) => {
                        close.force = Force::Attempted {
                            error: child.signal().err().map(|e| e.to_string()),
                        };
                        reaped = passive(child, by);
                        close.final_reap_error = reaped.as_ref().err().map(ToString::to_string);
                    }
                    Err(e) => {
                        close.force = Force::RefusedBeforeIssue {
                            reason: e.to_string(),
                        };
                    }
                },
                Err(e) => {
                    close.force = Force::RefusedBeforeIssue {
                        reason: e.to_string(),
                    };
                }
            }
        }
    }
    if let Ok(exit) = reaped {
        close.reaped = true;
        close.zero_exit = exit.success();
        close.exit = Some(exit.to_string());
    }
    close
}

impl Client {
    pub(in crate::direct_runc) fn close_diagnostic(
        &mut self,
        cleanup_by: Instant,
        check: impl FnOnce(Instant) -> io::Result<()>,
    ) -> DiagnosticClose {
        diagnostic_close(self, cleanup_by, Some(check))
    }

    pub(in crate::direct_runc) fn spawn_diagnostic(
        stdout: OutputPipe,
        stderr: OutputPipe,
        startup: &File,
    ) -> io::Result<Self> {
        let mut cmd = Command::new("/proc/self/exe");
        cmd.arg("__observe-diagnostic-on-private-channel")
            .env_clear()
            .stderr(Stdio::null());
        Self::spawn_handoff_with_startup(cmd, stdout.reader(), stderr.reader(), Some(startup))
    }

    pub(in crate::direct_runc) fn arm_diagnostic(
        &mut self,
        supervisor: InitGeneration,
        selection_sha256: String,
        deadline_ms: u64,
        deadline: Instant,
    ) -> io::Result<Reply> {
        self.arm_clock(supervisor.pid, deadline, |clock| Request::DiagnosticArm {
            supervisor,
            selection_sha256,
            deadline_ms,
            clock,
        })
    }

    pub(in crate::direct_runc) fn diagnostic_held(
        &mut self,
        init: InitGeneration,
        pipes: StdioIdentity,
        limit: SupervisorCut,
    ) -> io::Result<Reply> {
        self.diagnostic_cut(limit, |cut| Request::Held { init, pipes, cut })
    }

    pub(in crate::direct_runc) fn diagnostic_ready(
        &mut self,
        limit: SupervisorCut,
    ) -> io::Result<Reply> {
        self.diagnostic_cut(limit, |cut| Request::Ready { cut })
    }

    fn diagnostic_cut(
        &mut self,
        limit: SupervisorCut,
        request: impl FnOnce(CutDeadline) -> Request,
    ) -> io::Result<Reply> {
        let pin = self
            .armed_clock
            .as_ref()
            .ok_or_else(|| invalid("observer clock domain not armed"))
            .and_then(ClockPin::on_same_task);
        pin.map_err(child_unknown)?;
        diagnostic_cut_exchange(&mut self.wire, limit, request)
    }

    pub(in crate::direct_runc) fn diagnostic_terminal(
        &mut self,
        deadline: Instant,
    ) -> io::Result<Reply> {
        self.ask(Request::DiagnosticTerminal, deadline)
    }
}

const CHILD_PREFIX: &str = "independent observer refused: ";

fn child_unknown(e: io::Error) -> io::Error {
    invalid(format!(
        "observer transport/admission: child detail not received/unknown; {e}"
    ))
}

fn diagnostic_cut_exchange(
    wire: &mut UnixStream,
    limit: SupervisorCut,
    request: impl FnOnce(CutDeadline) -> Request,
) -> io::Result<Reply> {
    let reply = issue_cut(limit, CutDeadline::issue, request, |request, reply_by| {
        let mut wire = DeadlineWire(wire, reply_by);
        send(&mut wire, &request)?;
        receive(&mut wire)
    })
    .map_err(child_unknown)?;
    // Interpret a negative reply only after the same post-transport clock
    // check as a positive one; a late frame cannot supply refusal facts.
    match reply {
        Reply::Unavailable { reason } => Err(invalid(format!("{CHILD_PREFIX}{reason}"))),
        reply => Ok(reply),
    }
}

pub(in crate::direct_runc) fn run_diagnostic() -> io::Result<()> {
    // Validate/import only the fixed slots before any operation opens new fds.
    let wire = unsafe { import_handoff_fd(0) };
    let output = unsafe { Capture::from_handoff() };
    let startup = unsafe { import_handoff_fd(DIAGNOSTIC_STARTUP) };
    let mut wire = UnixStream::from(OwnedFd::from(wire?));
    wire.set_write_timeout(Some(AUX))?;
    wire.set_read_timeout(Some(Duration::from_secs(245)))?;
    let mut refusal = RefusalContext::default();
    let result = (|| session(&mut wire, output?, startup?, &mut refusal))();
    result.map_err(|e| {
        let summary = refusal.compact(&e);
        match refusal.deliver(&mut wire, &e) {
            Ok(()) => invalid(format!("{e}; {summary}")),
            Err(delivery) => invalid(format!(
                "{e}; {summary}; observer unavailability reply not delivered: {delivery}"
            )),
        }
    })
}

#[derive(Default)]
enum RefusalRoute {
    #[default]
    Auxiliary,
    CutNotAdmitted,
    Cut {
        reply_by: Instant,
        wall_by: u64,
    },
}

struct RefusalContext {
    phase: &'static str,
    route: RefusalRoute,
    archive: FailureArchive,
}

impl Default for RefusalContext {
    fn default() -> Self {
        Self {
            phase: "arm",
            route: RefusalRoute::Auxiliary,
            archive: FailureArchive::default(),
        }
    }
}

impl RefusalContext {
    fn awaiting_cut(&mut self, phase: &'static str) {
        self.phase = phase;
        self.route = RefusalRoute::CutNotAdmitted;
    }

    fn budget(
        &mut self,
        cut: CutDeadline,
        deadline: Instant,
        wall_by: u64,
    ) -> io::Result<CutBudget> {
        let budget = cut.budget(deadline, wall_by)?;
        self.route = RefusalRoute::Cut {
            reply_by: budget.reply,
            wall_by,
        };
        Ok(budget)
    }

    fn deliver(&self, wire: &mut UnixStream, reason: &io::Error) -> io::Result<()> {
        let message = Reply::Unavailable {
            reason: self.compact(reason),
        };
        match self.route {
            RefusalRoute::Auxiliary => send(wire, &message),
            RefusalRoute::CutNotAdmitted => Err(invalid("no admitted cut reply deadline")),
            RefusalRoute::Cut { reply_by, wall_by } => {
                cut_clock(wall_by, reply_by)?;
                send(&mut DeadlineWire(wire, reply_by), &message)?;
                cut_clock(wall_by, reply_by)
            }
        }
    }

    fn compact(&self, reason: &io::Error) -> String {
        let causes = diagnostic_causes(reason);
        let mut rendered = format!("phase={}; causes=", self.phase);
        let mut detail = Vec::new();
        for (n, (name, text)) in causes.iter().enumerate() {
            if n > 0 {
                rendered.push(',');
            }
            rendered.push_str(name);
            detail.push(text.as_str());
        }
        for (label, status) in self.archive.slots() {
            rendered.push_str(&format!("; {label}={}", status.label()));
            if let FailureStep::Failed(e) = status {
                detail.push(e);
            }
        }
        // Details are positional in the order of the causes and failed steps
        // above. Reserve their delimiters and allocate equally; labels and
        // statuses cannot be displaced by any variable text.
        let max = PERSISTED_REASON_CHARS - CHILD_PREFIX.chars().count();
        rendered.push_str("; details=");
        let each = (max - rendered.chars().count() - 2 * detail.len()) / detail.len();
        for text in detail {
            rendered.push('[');
            let mut chars = text.chars();
            for c in chars.by_ref().take(each.saturating_sub(1)) {
                rendered.push(if matches!(c, '[' | ']') { '?' } else { c });
            }
            if chars.next().is_some() {
                rendered.push('…');
            }
            rendered.push(']');
        }
        // At most six serialized bytes per character (JSON escape); the
        // existing send also checks the exact encoded frame before writing.
        debug_assert!(rendered.chars().count() <= max);
        rendered
    }
}

fn marker(raw: &[u8], eof: bool) -> io::Result<bool> {
    if eof || !READY.starts_with(raw) {
        return Err(invalid("not the exact held canary readiness line"));
    }
    Ok(raw == READY)
}

fn session(
    wire: &mut UnixStream,
    mut output: Capture,
    startup: File,
    refusal: &mut RefusalContext,
) -> io::Result<()> {
    let Request::DiagnosticArm {
        supervisor,
        selection_sha256,
        deadline_ms,
        clock: supervisor_clock,
    } = receive(wire)?
    else {
        return Err(invalid("diagnostic observer expected its private Arm"));
    };
    let parent = authenticated_parent(wire, &supervisor)?;
    super::super::prepare::diagnostic_host_context()?;
    super::super::diagnostic::custody::require_same_executable(parent)?;
    let custody = Custody::open(&supervisor.runtime_id, &selection_sha256)?;
    let policy_pin = custody.gate(&supervisor)?;
    if !(custody.schedule.start_at_ms..=custody.schedule.launch_until_ms).contains(&deadline_ms)
        || wall()? < custody.schedule.start_at_ms
    {
        return Err(invalid(
            "diagnostic observer outside selected launch window",
        ));
    }
    let deadline = until_wall(deadline_ms, MAX_RUN_MS)?;
    let plan = &custody.plan;
    let mut frontier = Frontier::arm_diagnostic(plan.attempt_id(), custody.workload_parent())?;
    let observer = InitGeneration::observe(plan.attempt_id(), std::process::id())?;
    let clock_pin = ClockPin::own()?;
    let observer_clock = clock_pin.on_same_task()?;
    observer_clock.join(observer.pid, supervisor_clock, supervisor.pid)?;
    let clock_evidence = json!({"source":"CLOCK_MONOTONIC","supervisor":supervisor_clock,
        "observer":observer_clock});
    let allocation = custody.archive()?;
    let (wait_owner, _) = get_json::<Value>(&allocation, "wait-owner.json")?;
    if wait_owner
        != json!({
            "schema":"work-engine.root-diagnostic.wait-owner.v1", "supervisor":supervisor
        })
    {
        return Err(invalid(
            "diagnostic Arm has no exact protected supervisor wait owner",
        ));
    }
    let result = (|| {
        let prepared = Prepared::open_diagnostic(plan, custody.resources(), Some(startup))?;
        let subject = Subject::diagnostic(
            &prepared.root,
            &prepared.output,
            &prepared.runtime,
            &prepared.closure,
            plan.principal(),
        )?;
        let aa = AppArmor::pin(
            "docker-default",
            &custody.resources().loaded_apparmor_sha256,
            deadline,
        )?;
        let policy = ObserverPolicy {
            selected: &policy_pin,
            apparmor: &aa,
        };
        launch_clock(deadline_ms, deadline)?;
        send(
            wire,
            &Reply::Armed {
                observer: observer.clone(),
                clock: observer_clock,
            },
        )?;

        refusal.awaiting_cut("held");
        let Request::Held { init, pipes, cut } = receive(wire)? else {
            return Err(invalid("diagnostic observer expected Create-held init"));
        };
        clock_pin.on_same_task()?;
        let budget = refusal.budget(cut, deadline, deadline_ms)?;
        if init.runtime_id != plan.attempt_id()
            || init.boot_id != supervisor.boot_id
            || init.pid == supervisor.pid
            || init.pid == observer.pid
        {
            return Err(invalid("Held identity crosses diagnostic scratch"));
        }
        let request = Cut {
            sink: &allocation,
            observer: &observer,
            init: &init,
            pipes,
            running: false,
            deadline: budget.collect,
            wall_until_ms: deadline_ms,
        };
        let (effective, raw_held) =
            policy.attest(&subject, &mut frontier, request, |ev, exact| {
                held_entry(
                    &output,
                    &prepared,
                    plan,
                    &request,
                    &clock_evidence,
                    ev,
                    exact,
                )?;
                ev.guard("entry.held.diagnosticScope", custody.gate(&supervisor))?;
                request.check()
            })?;
        cut_clock(deadline_ms, budget.reply)?;
        let digest = save_json(
            &allocation,
            "applied-created.json",
            &json!({
                "diagnosticId":plan.attempt_id(), "observer":observer,
                "applied":effective, "rawObservation":raw_held
            }),
        )?;
        cut_reply(wire, &budget, deadline_ms, Reply::Held { digest })?;

        loop {
            refusal.awaiting_cut("running");
            let Request::Ready { cut } = receive(wire)? else {
                return Err(invalid("diagnostic observer expected Running cut"));
            };
            clock_pin.on_same_task()?;
            let budget = refusal.budget(cut, deadline, deadline_ms)?;
            let poll = cut_clock(deadline_ms, budget.collect).and_then(|_| output.tick());
            let (raw, overflow, eof) = output.out.observation();
            let readiness = marker(raw, eof);
            if poll.is_ok() && matches!(readiness, Ok(false)) {
                cut_reply(wire, &budget, deadline_ms, Reply::Pending)?;
                continue;
            }
            let request = Cut {
                sink: &allocation,
                observer: &observer,
                init: &init,
                pipes,
                running: true,
                deadline: budget.collect,
                wall_until_ms: deadline_ms,
            };
            let (applied, raw_running) =
                policy.attest(&subject, &mut frontier, request, |ev, exact| {
                    ev.critical("entry.clockDomain", clock_evidence.clone());
                    ev.critical(
                        "entry.running.stream",
                        json!({"sha256":crate::digest(raw),
                    "length":raw.len(),"overflow":overflow,"eof":eof}),
                    );
                    ev.guard("entry.running.poll", poll)?;
                    if !exact {
                        return Err(invalid("running entry has no exact init generation"));
                    }
                    if !ev.guard("entry.running.marker", readiness)? {
                        return Err(invalid("running entry missing exact constant marker"));
                    }
                    ev.guard("entry.running.diagnosticScope", custody.gate(&supervisor))?;
                    request.check()
                })?;
            cut_clock(deadline_ms, budget.reply)?;
            let digest = save_json(
                &allocation,
                "applied-ready.json",
                &json!({
                    "diagnosticId":plan.attempt_id(), "observer":observer, "applied":applied,
                    "stdoutHeldSha256":crate::digest(raw), "rawObservation":raw_running
                }),
            )?;
            cut_reply(
                wire,
                &budget,
                deadline_ms,
                Reply::DiagnosticReady { digest },
            )?;
            break;
        }

        refusal.phase = "retirement";
        refusal.route = RefusalRoute::Auxiliary;
        loop {
            match receive(wire)? {
                Request::Pump => {
                    output.tick()?;
                    send(wire, &Reply::Pumped)?;
                }
                Request::DiagnosticTerminal => break,
                _ => return Err(invalid("diagnostic requires exact EOF retirement protocol")),
            }
        }
        let (exit, exit_sha): (DiagnosticExit, _) = get_json(&allocation, "exit.json")?;
        let (reap, reap_sha): (Value, _) = get_json(&allocation, "reap.json")?;
        if exit.schema != DIAGNOSTIC_EXIT_SCHEMA
            || exit.supervisor != supervisor
            || exit.init != init
            || exit.si_code != libc::CLD_EXITED
            || exit.si_status != 0
            || exit.cause != (ExitCause::Exited { code: 0 })
            || reap["schema"] != "work-engine.direct-runc.init-reap.v1"
            || reap["exact_exit_sha256"] != exit_sha
        {
            return Err(invalid("no retained and reaped natural diagnostic exit"));
        }
        output.tick()?;
        let (out, false, true) = output.out.observation() else {
            return Err(invalid("diagnostic stdout lacks exact EOF"));
        };
        let (err, false, true) = output.err.observation() else {
            return Err(invalid("diagnostic stderr lacks exact EOF"));
        };
        if out != READY
            || !err.is_empty()
            || !group_empty(&custody.cli()?)?
            || InitGeneration::observe(plan.attempt_id(), init.pid).is_ok_and(|g| g == init)
        {
            return Err(invalid("diagnostic streams or exact tasks not retired"));
        }
        let end = frontier.end()?;
        let stdout = save(&allocation, "diagnostic-stdout.raw", out)?;
        save_json(
            &allocation,
            "diagnostic-terminal.json",
            &json!({
                "observer":observer,"init":init,"exitSha256":exit_sha,"reapSha256":reap_sha,
                "stdoutSha256":stdout,"stdoutEof":true,"stderrEof":true,"stderrLength":0,"end":end
            }),
        )?;
        drop(prepared);
        send(wire, &Reply::Terminal)
    })();
    result.inspect_err(|reason| {
        refusal.archive = archive_failure(&allocation, &mut output, reason, OutputPipe::drain_tick);
    })
}

#[derive(Default)]
enum FailureStep {
    #[default]
    NotAttempted,
    Completed,
    Failed(String),
}

impl FailureStep {
    fn from_result<T>(result: &io::Result<T>) -> Self {
        match result {
            Ok(_) => Self::Completed,
            Err(e) => Self::Failed(e.to_string()),
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::NotAttempted => "not-attempted",
            Self::Completed => "completed",
            Self::Failed(_) => "failed",
        }
    }

    fn error(&self) -> Option<&str> {
        match self {
            Self::Failed(e) => Some(e),
            _ => None,
        }
    }
}

#[derive(Default)]
struct FailureArchive {
    reads: [FailureStep; 2],
    raw: [FailureStep; 2],
    summary: FailureStep,
}

const RAW_MEMBERS: [&str; 2] = ["failure-stdout.raw", "failure-stderr.raw"];
const FAILURE_SUMMARY: &str = "observer-failure.json";

impl FailureArchive {
    fn slots(&self) -> [(&str, &FailureStep); 5] {
        [
            ("stdout-read", &self.reads[0]),
            ("stderr-read", &self.reads[1]),
            (RAW_MEMBERS[0], &self.raw[0]),
            (RAW_MEMBERS[1], &self.raw[1]),
            (FAILURE_SUMMARY, &self.summary),
        ]
    }
}

fn archive_failure(
    sink: &File,
    output: &mut Capture,
    reason: &io::Error,
    mut drain: impl FnMut(&mut OutputPipe) -> io::Result<()>,
) -> FailureArchive {
    let observed = [drain(&mut output.out), drain(&mut output.err)];
    let mut archive = FailureArchive::default();
    let mut streams = serde_json::Map::new();
    for (i, (label, pipe)) in [("stdout", &output.out), ("stderr", &output.err)]
        .into_iter()
        .enumerate()
    {
        let (bytes, overflow, eof) = pipe.observation();
        let saved = save(sink, RAW_MEMBERS[i], bytes);
        archive.reads[i] = FailureStep::from_result(&observed[i]);
        archive.raw[i] = FailureStep::from_result(&saved);
        streams.insert(
            label.into(),
            json!({
                "sha256":saved.ok(),"eof":eof,"overflow":overflow,"length":bytes.len(),
                "read":archive.reads[i].label(),"readError":archive.reads[i].error(),
                "archive":archive.raw[i].label(),"archiveError":archive.raw[i].error(),
            }),
        );
    }
    archive.summary = FailureStep::from_result(&save_json(
        sink,
        FAILURE_SUMMARY,
        &json!({"reason":reason.to_string(),"causes":diagnostic_causes(reason),"streams":streams}),
    ));
    archive
}

#[cfg(test)]
pub(in crate::direct_runc) mod tests {
    use super::*;
    use crate::direct_runc::cut::require_cut;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::direct_runc) enum DeliveryFault {
        None,
        Broken,
        Late,
    }

    pub(in crate::direct_runc) fn exercise_cut_refusal(
        cut: &Cut<'_>,
        tmp: &tempfile::TempDir,
        reason: &io::Error,
        fault: DeliveryFault,
    ) {
        let sink = cut.sink;
        let unavailable_name = "running-observation-unavailable.json";
        let collide_supervisor = fault == DeliveryFault::Late;
        let collide_both_streams = fault == DeliveryFault::None;
        for (name, collision) in [
            (RAW_MEMBERS[0], true),
            (RAW_MEMBERS[1], collide_both_streams),
            (FAILURE_SUMMARY, true),
            (unavailable_name, collide_supervisor),
        ] {
            if collision {
                save(sink, name, b"collision sentinel").unwrap();
            }
        }
        let (out, out_writer) = OutputPipe::new().unwrap();
        let (err, err_writer) = OutputPipe::new().unwrap();
        drop((out_writer, err_writer));
        let mut output = Capture { out, err };
        let mut reads = 0;
        let archive = archive_failure(sink, &mut output, reason, |pipe| {
            reads += 1;
            pipe.drain_tick()?;
            Err(invalid(format!(
                "stream {reads}: {}",
                "\u{0000}\\\"⛔".repeat(2000)
            )))
        });
        assert_eq!(reads, 2);
        let must_send = [
            "phase=running",
            "observed-running.json",
            "cut-scope",
            "scan-stopped",
            "detach",
            "stdout-read=failed",
            "stderr-read=failed",
            "failure-stdout.raw=failed",
            if collide_both_streams {
                "failure-stderr.raw=failed"
            } else {
                "failure-stderr.raw=completed"
            },
            "observer-failure.json=failed",
            "…",
        ];

        let (mut parent, mut child) = UnixStream::pair().unwrap();
        let result = std::thread::scope(|thread| {
            let receiver = thread.spawn(move || {
                let Request::Ready { cut: deadline } = receive(&mut child).unwrap() else {
                    panic!("unexpected cut request")
                };
                let mut refusal = RefusalContext {
                    archive,
                    ..RefusalContext::default()
                };
                refusal.awaiting_cut("running");
                refusal
                    .budget(deadline, cut.deadline, cut.wall_until_ms)
                    .unwrap();
                if fault == DeliveryFault::Late {
                    // Inject passage beyond the admitted cut deadline at the
                    // delivery edge, not a synthesized supervisor error.
                    let RefusalRoute::Cut { reply_by, .. } = &mut refusal.route else {
                        unreachable!()
                    };
                    *reply_by = Instant::now();
                }
                if fault == DeliveryFault::Broken {
                    child.shutdown(std::net::Shutdown::Write).unwrap();
                }
                let compact = refusal.compact(reason);
                assert!(reason.to_string().len() > MESSAGE as usize);
                assert!((CHILD_PREFIX.len() + compact.chars().count()) <= PERSISTED_REASON_CHARS);
                for label in must_send {
                    assert!(compact.contains(label), "{label}: {compact}");
                }
                let frame = serde_json::to_vec(&Reply::Unavailable { reason: compact }).unwrap();
                assert!(frame.len() <= MESSAGE as usize);
                refusal.deliver(&mut child, reason)
            });
            let result = require_cut(sink, "running", cut.init, cut.observer, || {
                diagnostic_cut_exchange(
                    &mut parent,
                    SupervisorCut::new(cut.deadline, cut.wall_until_ms),
                    |cut| Request::Ready { cut },
                )
            });
            let delivery = receiver.join().unwrap();
            assert_eq!(delivery.is_ok(), fault == DeliveryFault::None);
            result
        });
        let returned = result
            .err()
            .expect("no positive cut after diagnostic refusal")
            .to_string();
        assert_eq!(
            returned.contains("child detail not received/unknown"),
            fault != DeliveryFault::None
        );
        assert_eq!(
            returned.contains("supervisor unavailability archive failed"),
            collide_supervisor
        );
        if fault == DeliveryFault::Broken || fault == DeliveryFault::Late {
            assert!(
                !returned.contains("detach") && !returned.contains(FAILURE_SUMMARY),
                "{returned}"
            );
        }
        let read = |name| fs::read(tmp.path().join(name)).unwrap();
        assert_eq!(read(RAW_MEMBERS[0]), b"collision sentinel");
        assert_eq!(read(FAILURE_SUMMARY), b"collision sentinel");
        if !collide_both_streams {
            assert!(
                read(RAW_MEMBERS[1]).is_empty(),
                "protected partial preserved"
            );
        }
        if collide_supervisor {
            assert_eq!(read(unavailable_name), b"collision sentinel");
        } else {
            let saved: Value = serde_json::from_slice(&read(unavailable_name)).unwrap();
            assert_eq!(saved["phase"], "running");
            assert_eq!(saved["init"], json!(cut.init));
            assert_eq!(saved["observer"], json!(cut.observer));
            assert_eq!(saved["detach"], "not-inferred");
            assert_eq!(saved["positiveCutConsumed"], false);
            assert_eq!(saved["reason"]["error"], returned);
            if fault == DeliveryFault::None {
                for label in must_send {
                    assert!(returned.contains(label), "{label}: {returned}");
                }
            }
        }
        assert!(!tmp.path().join("applied-ready.json").exists());
    }

    #[test]
    fn early_diagnostic_refusal_marks_archive_and_streams_unattempted_on_actual_wire() {
        let (mut producer, mut consumer) = UnixStream::pair().unwrap();
        let refusal = RefusalContext::default();
        let reason = invalid(format!(
            "early authentication refused; {}",
            "\u{0001}\\\"💥".repeat(2000)
        ));
        refusal.deliver(&mut producer, &reason).unwrap();
        let reply = receive(&mut consumer).unwrap();
        let Reply::Unavailable { reason } = reply else {
            panic!("not a refusal")
        };
        assert!(reason.starts_with("phase=arm; causes=primary"));
        for name in [
            "stdout-read",
            "stderr-read",
            RAW_MEMBERS[0],
            RAW_MEMBERS[1],
            FAILURE_SUMMARY,
        ] {
            assert!(
                reason.contains(&format!("{name}=not-attempted")),
                "{reason}"
            );
        }
        assert!(reason.contains("…"));
        assert!(CHILD_PREFIX.len() + reason.chars().count() <= PERSISTED_REASON_CHARS);
    }

    #[test]
    fn constant_marker_accepts_only_exact_open_line() {
        assert!(!marker(b"", false).unwrap());
        assert!(!marker(&READY[..3], false).unwrap());
        assert!(marker(READY, false).unwrap());
        assert!(marker(READY, true).is_err());
        assert!(marker(b"WE_ROOT_CANARY_READY\nextra", false).is_err());
        assert!(marker(b"{\"sessionId\":\"receiver\"}\n", false).is_err());
    }
}
