//! Dedicated fixed observer process. Its only channel is a private socketpair
//! and the two nonblocking *read* pipe ends; no Campaign writer, workload input
//! writer, wait-owner rights, runtime command or cleanup port is passed in.
use super::archive::{self, absent, get_json, save, save_json};
use super::containment::Frontier;
use super::hosted::{Volumes, WorkspaceAccess, workspace_absent_from_view};
use super::observe::{ObserverPolicy, StdioIdentity};
use super::policy::AppArmor;
use super::receiver::{self, Frame, HeldBinding};
use super::resources::{Prepared, membership, protected};
use super::selection::{MAX_RUN_MS, Selection, group_empty, launch_clock, until_wall, wall};
use slice_campaign::controlled_builder_admission::direct_runc::DeploymentScope;
use super::{
    DirectoryIdentity, ExitCause, ExitObservation, InitGeneration, OutputPipe, invalid, within,
    zero,
};
use rustix::net::sockopt::socket_peercred;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use slice_campaign::controlled_builder_admission::direct_runc::{
    ONE_INIT_RETIREMENT_SCHEMA, Retirement, observe_selection,
};
use slice_campaign_identity::ControlledAttemptKey;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::{fs::MetadataExt, net::UnixStream, process::CommandExt};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod clock;
mod diagnostic;
mod workspace;
use clock::{AUX, ClockPin, ClockReading, CutBudget, CutDeadline};
use workspace::WorkspaceRequest;
pub(super) use clock::{SupervisorCut, cut_clock};
#[cfg(test)]
pub(super) use diagnostic::tests::{DeliveryFault, exercise_cut_refusal};
pub(super) use diagnostic::{DiagnosticChild, DiagnosticClose, diagnostic_close, run_diagnostic};

pub(super) const HOSTED_RETIREMENT: &str = "hosted-retirement.json";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HostedRetirement<'a> {
    schema: &'static str,
    attempt: &'a ControlledAttemptKey,
    observer: &'a InitGeneration,
    release_step_sha256: &'a str,
    hosted_job_sha256: &'a str,
    terminal_join_sha256: &'a str,
    receiver_sha256: &'a str,
    exit_sha256: &'a str,
    containment_sha256: &'a str,
    cleanup_sha256: &'a str,
    frozen_workspace_sha256: &'a str,
    released_volumes: &'a Volumes,
    writer_boundary: &'a workspace::WriterBoundary,
    released_tool_root: &'a super::resources::workspace_tool::ToolRoot,
}

const MESSAGE: u32 = 8192;
const CAPTURE_STDOUT: RawFd = 3;
const CAPTURE_STDERR: RawFd = 4;
const DIAGNOSTIC_STARTUP: RawFd = 5;

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Arm {
        supervisor: InitGeneration,
        attempt: ControlledAttemptKey,
        deadline_ms: u64,
        clock: ClockReading,
    },
    DiagnosticArm {
        supervisor: InitGeneration,
        selection_sha256: String,
        deadline_ms: u64,
        clock: ClockReading,
    },
    DiagnosticTerminal,
    Held {
        init: InitGeneration,
        pipes: StdioIdentity,
        cut: CutDeadline,
    },
    Ready {
        cut: CutDeadline,
    },
    Pump,
    HostedTail {
        offset: u64,
    },
    WorkspaceTool {
        request: WorkspaceRequest,
    },
    WorkspaceSeal {
        settlements_sha256: String,
        manifest_sha256: String,
    },
    Terminal {
        release: String,
    },
    Cleanup,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Reply {
    Armed {
        observer: InitGeneration,
        clock: ClockReading,
    },
    Held {
        digest: String,
    },
    Pending,
    Ready {
        digest: String,
        session: String,
    },
    DiagnosticReady {
        digest: String,
    },
    Pumped,
    HostedTail {
        offset: u64,
        len: usize,
    },
    WorkspaceArmed { digest: String },
    WorkspaceApplied { digest: String },
    WorkspaceEnd { digest: String },
    WorkspaceSettled { digest: String },
    WorkspaceSealed { digest: String },
    Terminal,
    Settled {
        digest: String,
    },
    Unavailable {
        reason: String,
    },
}

fn send<T: Serialize>(wire: &mut impl Write, message: &T) -> io::Result<()> {
    let raw = serde_json::to_vec(message)?;
    if raw.is_empty() || raw.len() > MESSAGE as usize {
        return Err(invalid("observer message exceeds bound"));
    }
    wire.write_all(&(raw.len() as u32).to_be_bytes())?;
    wire.write_all(&raw)
}

fn receive<T: DeserializeOwned>(wire: &mut impl Read) -> io::Result<T> {
    let mut prefix = [0; 4];
    wire.read_exact(&mut prefix)?;
    let len = u32::from_be_bytes(prefix);
    if !(1..=MESSAGE).contains(&len) {
        return Err(invalid("invalid observer message size"));
    }
    let mut data = vec![0; len as usize];
    wire.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}

// Refresh the remaining time per read/write so a split length or body
// cannot multiply the single request/reply budget.
struct DeadlineWire<'a>(&'a mut UnixStream, Instant);

impl DeadlineWire<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        self.1
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| invalid("observer transport deadline exceeded"))
    }
}

impl Read for DeadlineWire<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.set_read_timeout(Some(self.remaining()?))?;
        self.0.read(buf)
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[test]
    fn hosted_tail_is_exact_and_bounded_before_body_read() {
        let mut encoded = Vec::new();
        send(&mut encoded, &Reply::HostedTail { offset: 6, len: 3 }).unwrap();
        encoded.extend_from_slice(b"{}\n");
        assert_eq!(
            receive_hosted_tail(&mut encoded.as_slice(), 6).unwrap(),
            b"{}\n"
        );
        assert!(receive_hosted_tail(&mut encoded.as_slice(), 5).is_err());
        assert!(receive_hosted_tail(&mut &encoded[..encoded.len() - 1], 6).is_err());

        let mut outside = Vec::new();
        let offset = OutputPipe::HOSTED_CAP as u64;
        send(&mut outside, &Reply::HostedTail { offset, len: 1 }).unwrap();
        assert!(receive_hosted_tail(&mut outside.as_slice(), offset).is_err());
    }

    #[test]
    fn frame_budget_is_absolute_across_split_reads() {
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(&[0]).unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(40);
        let mut wire = DeadlineWire(&mut reader, deadline);
        let mut prefix = [0; 2];
        // The partial byte is accepted; waiting on the rest cannot mint
        // another phase deadline or replace the caller's elapsed check.
        assert!(wire.read_exact(&mut prefix).is_err());
        assert!(started.elapsed() < Duration::from_millis(300));
        assert!(wire.remaining().is_err());
    }
}

impl Write for DeadlineWire<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.set_write_timeout(Some(self.remaining()?))?;
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn duplicate(fd: &File) -> io::Result<OwnedFd> {
    let d = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    if d < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(d) })
}

pub(super) struct Client {
    wire: UnixStream,
    child: Child,
    closed: bool,
    armed_clock: Option<ClockPin>,
}

impl Client {
    pub(super) fn spawn(scope: DeploymentScope, stdout: OutputPipe, stderr: OutputPipe) -> io::Result<Self> {
        let mut cmd = Command::new("/proc/self/exe");
        if scope == DeploymentScope::A11h {
            cmd.args(["--scope", "a11h"]);
        }
        cmd.arg("__observe-on-private-channel").env_clear().stderr(
            super::preflight_trace::clone_log()
                .ok()
                .flatten()
                .map_or_else(Stdio::null, Stdio::from),
        );
        Self::spawn_handoff(cmd, stdout.reader(), stderr.reader())
    }

    fn spawn_handoff(cmd: Command, stdout: &File, stderr: &File) -> io::Result<Self> {
        Self::spawn_handoff_with_startup(cmd, stdout, stderr, None)
    }

    fn spawn_handoff_with_startup(
        mut cmd: Command,
        stdout: &File,
        stderr: &File,
        startup: Option<&File>,
    ) -> io::Result<Self> {
        let startup = startup.map(duplicate).transpose()?;
        let (wire, peer) = UnixStream::pair()?;
        let out = duplicate(stdout)?;
        let err = duplicate(stderr)?;
        cmd.current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::null());
        unsafe {
            cmd.pre_exec(move || {
                super::launch::cloexec_non_stdio()?;
                // Only these low copies survive this exec. The receiver must
                // restore CLOEXEC before accepting them or launching a helper.
                if libc::dup2(out.as_raw_fd(), CAPTURE_STDOUT) != CAPTURE_STDOUT
                    || libc::dup2(err.as_raw_fd(), CAPTURE_STDERR) != CAPTURE_STDERR
                {
                    return Err(io::Error::last_os_error());
                }
                if let Some(startup) = &startup {
                    if libc::dup2(startup.as_raw_fd(), DIAGNOSTIC_STARTUP) != DIAGNOSTIC_STARTUP {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        Ok(Self {
            wire,
            child,
            closed: false,
            armed_clock: None,
        })
    }

    pub(super) fn arm(
        &mut self,
        supervisor: InitGeneration,
        attempt: ControlledAttemptKey,
        deadline_ms: u64,
        deadline: Instant,
    ) -> io::Result<Reply> {
        let parent = supervisor.pid;
        self.arm_clock(parent, deadline, |clock| Request::Arm {
            supervisor,
            attempt,
            deadline_ms,
            clock,
        })
    }

    fn arm_clock(
        &mut self,
        parent: u32,
        deadline: Instant,
        request: impl FnOnce(ClockReading) -> Request,
    ) -> io::Result<Reply> {
        if self.armed_clock.is_some() {
            return Err(invalid("observer clock already armed"));
        }
        let own = ClockPin::own()?;
        let clock = own.on_same_task()?;
        let reply = self.ask(request(clock), deadline)?;
        let Reply::Armed {
            observer,
            clock: peer,
        } = &reply
        else {
            return Err(invalid("observer did not arm its clock"));
        };
        if observer.pid != self.child.id() {
            return Err(invalid("observer clock names a different child"));
        }
        own.on_same_task()?.join(parent, *peer, observer.pid)?;
        self.armed_clock = Some(own);
        Ok(reply)
    }

    pub(super) fn held(
        &mut self,
        init: InitGeneration,
        pipes: StdioIdentity,
        limit: SupervisorCut,
    ) -> io::Result<Reply> {
        self.cut(limit, |cut| Request::Held { init, pipes, cut })
    }

    pub(super) fn ready(&mut self, limit: SupervisorCut) -> io::Result<Reply> {
        self.cut(limit, |cut| Request::Ready { cut })
    }

    pub(super) fn pump(&mut self, deadline: Instant) -> io::Result<Reply> {
        self.ask(Request::Pump, deadline)
    }

    /// Read only the selected observer's attributed bytes. JSON carries the
    /// bounded length and offset; the body stays ephemeral and exact.
    pub(super) fn hosted_tail(&mut self, offset: u64, deadline: Instant) -> io::Result<Vec<u8>> {
        let by = deadline.min(Instant::now() + AUX);
        let mut wire = DeadlineWire(&mut self.wire, by);
        send(&mut wire, &Request::HostedTail { offset })?;
        let bytes = receive_hosted_tail(&mut wire, offset)?;
        within(by)?;
        Ok(bytes)
    }

    pub(super) fn workspace_arm(
        &mut self,
        intent: crate::pi_docker::coding::CodingToolIntent,
        deadline_ms: u64,
        limit: SupervisorCut,
    ) -> io::Result<Reply> {
        self.cut(limit, |cut| Request::WorkspaceTool {
            request: WorkspaceRequest::Arm { intent, deadline_ms, cut },
        })
    }

    pub(super) fn workspace_held(
        &mut self,
        init: InitGeneration,
        pipes: StdioIdentity,
        limit: SupervisorCut,
    ) -> io::Result<Reply> {
        self.cut(limit, |cut| Request::WorkspaceTool {
            request: WorkspaceRequest::Held { init, pipes, cut },
        })
    }

    pub(super) fn workspace_running(&mut self, limit: SupervisorCut) -> io::Result<Reply> {
        self.cut(limit, |cut| Request::WorkspaceTool {
            request: WorkspaceRequest::Running { cut },
        })
    }

    pub(super) fn workspace_end(&mut self, limit: SupervisorCut) -> io::Result<Reply> {
        self.cut(limit, |cut| Request::WorkspaceTool {
            request: WorkspaceRequest::End { cut },
        })
    }

    pub(super) fn workspace_settled(&mut self, limit: SupervisorCut) -> io::Result<Reply> {
        self.cut(limit, |cut| Request::WorkspaceTool {
            request: WorkspaceRequest::Settled { cut },
        })
    }

    pub(super) fn workspace_seal(
        &mut self,
        settlements_sha256: String,
        manifest_sha256: String,
        deadline: Instant,
    ) -> io::Result<Reply> {
        self.ask(Request::WorkspaceSeal { settlements_sha256, manifest_sha256 }, deadline)
    }

    pub(super) fn terminal(&mut self, release: String, deadline: Instant) -> io::Result<Reply> {
        self.ask(Request::Terminal { release }, deadline)
    }

    pub(super) fn cleanup(&mut self, deadline: Instant) -> io::Result<Reply> {
        self.ask(Request::Cleanup, deadline)
    }

    fn cut(
        &mut self,
        limit: SupervisorCut,
        request: impl FnOnce(CutDeadline) -> Request,
    ) -> io::Result<Reply> {
        self.armed_clock
            .as_ref()
            .ok_or_else(|| invalid("observer clock domain not armed"))?
            .on_same_task()?;
        cut_exchange(&mut self.wire, limit, request)
    }

    fn ask(&mut self, request: Request, deadline: Instant) -> io::Result<Reply> {
        exchange(&mut self.wire, request, deadline.min(Instant::now() + AUX))
    }

    pub(super) fn pid(&self) -> u32 {
        self.child.id()
    }

    pub(super) fn join(&mut self, deadline: Instant, terminate: bool) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        self.wire.shutdown(std::net::Shutdown::Both).ok();
        if terminate && self.child.try_wait()?.is_none() {
            self.child.kill()?;
        }
        loop {
            if let Some(exit) = self.child.try_wait()? {
                self.closed = true;
                return if terminate || exit.success() {
                    Ok(())
                } else {
                    Err(invalid("observer did not exit naturally"))
                };
            }
            within(deadline)?;
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn exchange(wire: &mut UnixStream, request: Request, reply_by: Instant) -> io::Result<Reply> {
    within(reply_by)?;
    let mut wire = DeadlineWire(wire, reply_by);
    let result = send(&mut wire, &request).and_then(|_| receive(&mut wire));
    within(reply_by)?;
    match result? {
        Reply::Unavailable { reason } => {
            Err(invalid(format!("independent observer refused: {reason}")))
        }
        reply => Ok(reply),
    }
}

fn receive_hosted_tail(wire: &mut impl Read, expected: u64) -> io::Result<Vec<u8>> {
    match receive(wire)? {
        Reply::HostedTail { offset, len }
            if offset == expected
                && offset <= OutputPipe::HOSTED_CAP as u64
                && len <= OutputPipe::HOSTED_CAP - offset as usize =>
        {
            let mut bytes = vec![0; len];
            wire.read_exact(&mut bytes)?;
            Ok(bytes)
        }
        Reply::Unavailable { reason } => {
            Err(invalid(format!("independent observer refused: {reason}")))
        }
        _ => Err(invalid(
            "observer hosted tail crossed the selected offset or bound",
        )),
    }
}

fn cut_exchange(
    wire: &mut UnixStream,
    limit: SupervisorCut,
    request: impl FnOnce(CutDeadline) -> Request,
) -> io::Result<Reply> {
    issue_cut(limit, CutDeadline::issue, request, |request, reply_by| {
        exchange(wire, request, reply_by)
    })
}

fn issue_cut(
    limit: SupervisorCut,
    encode: impl FnOnce(SupervisorCut) -> io::Result<CutDeadline>,
    request: impl FnOnce(CutDeadline) -> Request,
    transport: impl FnOnce(Request, Instant) -> io::Result<Reply>,
) -> io::Result<Reply> {
    let request = request(encode(limit)?);
    limit.check()?;
    let reply = transport(request, limit.reply_by())?;
    limit.check()?;
    Ok(reply)
}

fn cut_reply(
    wire: &mut UnixStream,
    budget: &CutBudget,
    wall_until_ms: u64,
    reply: Reply,
) -> io::Result<()> {
    cut_clock(wall_until_ms, budget.reply)?;
    send(&mut DeadlineWire(wire, budget.reply), &reply)
}

impl Drop for Client {
    fn drop(&mut self) {
        if !self.closed {
            self.wire.shutdown(std::net::Shutdown::Both).ok();
        }
    }
}

pub(super) fn run(scope: DeploymentScope) -> io::Result<()> {
    // This internal method verifies the private supervisor peer and its
    // independently selected configuration before consuming any records.
    let mut wire = unsafe { UnixStream::from_raw_fd(0) };
    // SAFETY: at this exec entry these fixed slots are the handoff's raw
    // descriptors, not owned by a Rust object. Import before logging opens
    // another fd or Prepared::open can exec a helper.
    let output = unsafe { Capture::from_handoff() };
    wire.set_write_timeout(Some(AUX))?;
    wire.set_read_timeout(Some(Duration::from_secs(245)))?;
    let _trace = super::preflight_trace::best_effort("observer");
    let result = super::preflight_trace::timing("observer.session", || observe(scope, &mut wire, output?));
    if let Err(e) = &result {
        let reason = e.to_string().chars().take(512).collect();
        let _ = send(&mut wire, &Reply::Unavailable { reason });
    }
    result
}

fn authenticated_parent(wire: &UnixStream, supervisor: &InitGeneration) -> io::Result<u32> {
    let peer = socket_peercred(wire)?;
    let parent = unsafe { libc::getppid() } as u32;
    if !peer.uid.is_root()
        || peer.pid.as_raw_nonzero().get() as u32 != parent
        || supervisor.pid != parent
        || InitGeneration::observe(&supervisor.runtime_id, parent)? != *supervisor
    {
        return Err(invalid("observer peer/generation crossed"));
    }
    Ok(parent)
}

fn observe(scope: DeploymentScope, wire: &mut UnixStream, mut output: Capture) -> io::Result<()> {
    use super::preflight_trace::{mark, timing};
    let Request::Arm {
        supervisor,
        attempt,
        deadline_ms,
        clock: supervisor_clock,
    } = receive(wire)?
    else {
        return Err(invalid("observer entry is not Arm"));
    };
    mark("observer.arm", None);
    let parent = authenticated_parent(wire, &supervisor)?;
    let (selected, doc) = observe_selection(scope).map_err(invalid)?;
    let (selection, plan) = Selection::parse_in(scope, doc.as_bytes(), &selected)?;
    if attempt != selected
        || supervisor.runtime_id != attempt.attempt_id
        || membership(parent)? != selection.placement.supervisor_cgroup
        || membership(std::process::id())? != selection.placement.supervisor_cgroup
        || deadline_ms > selection.schedule().launch_until_ms
        || wall()? < selection.schedule().start_at_ms
    {
        return Err(invalid(
            "observer peer/generation/placement/selection crossed",
        ));
    }
    let max_remaining = if scope == DeploymentScope::A11h { selection.schedule().max_run_ms } else { MAX_RUN_MS };
    let deadline = until_wall(deadline_ms, max_remaining)?;
    let mut frontier = Frontier::arm(&attempt.attempt_id, &selection.placement.workload_parent)?;
    let observer = InitGeneration::observe(&attempt.attempt_id, std::process::id())?;
    let clock_pin = ClockPin::own()?;
    let observer_clock = clock_pin.on_same_task()?;
    observer_clock.join(observer.pid, supervisor_clock, supervisor.pid)?;
    let clock_evidence =
        json!({"source":"CLOCK_MONOTONIC","supervisor":supervisor_clock,"observer":observer_clock});
    // Verify this observer's own installed executable and mapped closure.
    // The launcher cannot inject the expected digest on the private channel.
    let observer_executable = selection.observer_executable_sha256();
    if let Some(expected) = observer_executable {
        timing("observer.effective-code", || {
            super::prepare::verify_launcher(scope, expected, plan.principal())
        })?;
    }
    let prepared = timing("observer.prepared-open", || {
        Prepared::open(&plan, &selection.resources)
    })?;
    selection.check_workspace_tool_mount(&plan)?;
    let diagnostic = prepared.dir.try_clone()?;
    let volumes = plan.is_hosted().then(|| Volumes::observe(&plan, WorkspaceAccess::Writable)).transpose()?;
    let mut tools = if let Some(volumes) = &volumes {
        let holders = workspace::WriterBoundary::observe(&selection, &plan, &supervisor, &observer)?;
        workspace_absent_from_view(std::path::Path::new("/proc/1/mountinfo"), &volumes.workspace)?;
        workspace::Tools::hosted(volumes.workspace.clone(), holders)
    } else {
        workspace::Tools::default()
    };
    let hosted_spool = plan
        .is_hosted()
        .then(|| super::resources::hosted_spool(&plan))
        .transpose()?;
    if hosted_spool.is_some() {
        output.out.allow_hosted_capture()?;
    }
    let outcome = (|| {
        let aa = timing("observer.apparmor-pin", || {
            AppArmor::pin(
                "docker-default",
                &selection.resources.loaded_apparmor_sha256,
                deadline,
            )
        })?;
        let policy = ObserverPolicy {
            selected: &selection.policy,
            apparmor: &aa,
        };
        let allocation = prepared.dir.try_clone()?;
        mark("observer.arm", Some(true));
        launch_clock(deadline_ms, deadline)?;
        send(
            wire,
            &Reply::Armed {
                observer: observer.clone(),
                clock: observer_clock,
            },
        )?;
        let Request::Held { init, pipes, cut } = receive(wire)? else {
            return Err(invalid("observer expected Create-held init"));
        };
        if init.runtime_id != attempt.attempt_id || init.boot_id != supervisor.boot_id {
            return Err(invalid("observer inherited pipes or init do not match"));
        }
        clock_pin.on_same_task()?;
        let budget = cut.budget(deadline, deadline_ms)?;
        let held_cut = super::observe::Cut {
            sink: &allocation,
            observer: &observer,
            init: &init,
            pipes,
            running: false,
            deadline: budget.collect,
            wall_until_ms: deadline_ms,
        };
        let subject = super::observe::Subject::prepared(&prepared, &plan);
        let (effective, raw_held) =
            policy.attest(&subject, &mut frontier, held_cut, |ev, exact| {
                held_entry(
                    &output,
                    &prepared,
                    &plan,
                    &held_cut,
                    &clock_evidence,
                    ev,
                    exact,
                )
            })?;
        cut_clock(deadline_ms, budget.reply)?;
        let digest = save_json(
            &allocation,
            "applied-created.json",
            &json!({"attempt":attempt,"observer":observer,"applied":effective,"rawObservation":raw_held}),
        )?;
        cut_reply(wire, &budget, deadline_ms, Reply::Held { digest })?;
        let (ready_digest, session) = loop {
            let Request::Ready { cut } = receive(wire)? else {
                return Err(invalid("observer expected running Ready poll"));
            };
            clock_pin.on_same_task()?;
            let budget = cut.budget(deadline, deadline_ms)?;
            let poll = cut_clock(deadline_ms, budget.collect).and_then(|_| output.tick());
            let (raw, count, eof) = output.out.observation();
            if poll.is_ok() && !eof && raw.last() != Some(&b'\n') {
                cut_reply(wire, &budget, deadline_ms, Reply::Pending)?;
                continue;
            }
            let mut session = None;
            let (applied, raw_running) = policy.attest(
                &subject,
                &mut frontier,
                super::observe::Cut {
                    sink: &allocation,
                    observer: &observer,
                    init: &init,
                    pipes,
                    running: true,
                    deadline: budget.collect,
                    wall_until_ms: deadline_ms,
                },
                |ev, exact| {
                    ev.critical("entry.clockDomain", clock_evidence.clone());
                    if let Some(verified) = observer_executable {
                        ev.critical("entry.running.d7ObserverExecutable", json!(verified));
                    }
                    ev.critical("entry.running.stream", json!({"sha256":crate::digest(raw),"length":raw.len(),"count":count,"eof":eof}));
                    ev.guard("entry.running.poll", poll)?;
                    if !exact { return Err(invalid("running entry has no exact init generation")); }
                    if eof { return Err(invalid("receiver ended before Held")); }
                    let ready = if plan.is_hosted() { receiver::hosted_ready } else { receiver::ready };
                    session = Some(ev.guard("entry.running.marker", ready(raw, pipes.input))?);
                    Ok(())
                },
            )?;
            let session = session.ok_or_else(|| invalid("running cut has no bound marker"))?;
            cut_clock(deadline_ms, budget.reply)?;
            let digest = save_json(
                &allocation,
                "applied-ready.json",
                &json!({"attempt":attempt,"observer":observer,
            "applied":applied,"sessionId":session,"stdoutHeldSha256":crate::digest(raw),"rawObservation":raw_running}),
            )?;
            cut_reply(
                wire,
                &budget,
                deadline_ms,
                Reply::Ready {
                    digest: digest.clone(),
                    session: session.clone(),
                },
            )?;
            break (digest, session);
        };
        let release = loop {
            match receive(wire)? {
                Request::Pump if !plan.is_hosted() => {
                    output.tick()?;
                    send(wire, &Reply::Pumped)?;
                }
                Request::HostedTail { offset } if plan.is_hosted() => {
                    launch_clock(deadline_ms, deadline)?;
                    if absent(&allocation, "release-written.json")? {
                        return Err(invalid(
                            "hosted relay requested before one-use write readback",
                        ));
                    }
                    output.tick()?;
                    let (raw, _, _) = output.out.observation();
                    let tail = usize::try_from(offset)
                        .ok()
                        .and_then(|n| raw.get(n..))
                        .ok_or_else(|| invalid("hosted relay offset exceeds attributed capture"))?;
                    send(
                        wire,
                        &Reply::HostedTail {
                            offset,
                            len: tail.len(),
                        },
                    )?;
                    wire.write_all(tail)?;
                }
                Request::WorkspaceTool { request } if plan.is_hosted() => {
                    let ctx = workspace::Context {
                        selection: &selection, plan: &plan, attempt: &attempt,
                        supervisor: &supervisor, observer: &observer, receiver: &init,
                        receiver_pipes: pipes, ready_digest: &ready_digest, session: &session,
                        deadline_ms, deadline, prepared: &prepared, policy: &policy,
                        clock: &clock_pin, clock_evidence: &clock_evidence,
                    };
                    let (budget, tool_deadline_ms, reply) = tools.apply(request, &ctx)?;
                    cut_reply(wire, &budget, tool_deadline_ms, reply)?;
                }
                Request::WorkspaceSeal { settlements_sha256, manifest_sha256 } if plan.is_hosted() => {
                    let ctx = workspace::Context {
                        selection: &selection, plan: &plan, attempt: &attempt,
                        supervisor: &supervisor, observer: &observer, receiver: &init,
                        receiver_pipes: pipes, ready_digest: &ready_digest, session: &session,
                        deadline_ms, deadline, prepared: &prepared, policy: &policy,
                        clock: &clock_pin, clock_evidence: &clock_evidence,
                    };
                    let digest = tools.seal(&ctx, &settlements_sha256, manifest_sha256, &mut frontier)?;
                    send(wire, &Reply::WorkspaceSealed { digest })?;
                }
                Request::Terminal { release } if tools.idle() => break release,
                _ => {
                    return Err(invalid(
                        "observer expected post-release capture or terminal",
                    ));
                }
            }
        };
        mark("observer.terminal", None);
        let terminal_budget = Instant::now() + AUX;
        let inert_frame = if plan.is_hosted() {
            None
        } else {
            Some(Frame::new(&attempt, session.clone(), deadline_ms)?)
        };
        let first = FirstFrameCut {
            allocation: &allocation, attempt: &attempt, init: &init, session: &session,
            stdin: pipes.input, ready_digest: &ready_digest, deadline_ms,
        };
        let (binding, written, _) = first.checked_write(Some(&release))?;
        if let Some(frame) = &inert_frame {
            let raw = frame.bytes()?;
            if written["frameSha256"] != crate::digest(&raw) || written["bytes"] != raw.len() {
                return Err(invalid("terminal crosses the exact inert frame"));
            }
        }
        let (exit, exit_sha): (ExitObservation, _) = get_json(&allocation, "exit.json")?;
        let (reap, reap_sha): (Value, _) = get_json(&allocation, "reap.json")?;
        if exit.schema != "work-engine.direct-runc.init-exit.v1"
            || exit.attempt != attempt
            || exit.supervisor != supervisor
            || exit.init != init
            || exit.si_code != libc::CLD_EXITED
            || exit.si_status != 0
            || exit.cause != (ExitCause::Exited { code: 0 })
            || reap["schema"] != "work-engine.direct-runc.init-reap.v1"
            || reap["exact_exit_sha256"] != exit_sha
        {
            return Err(invalid("not natural observed exit and exact reaping"));
        }
        output.tick()?;
        let (raw, _, eof) = output.out.observation();
        let (_, _, err_eof) = output.err.observation();
        if !eof || !err_eof {
            return Err(invalid(
                "attributed output endpoints still held at exact retirement",
            ));
        }
        let retired = frontier.end()?;
        if !group_empty(&selection.cli()?)?
            || InitGeneration::observe(&init.runtime_id, init.pid).is_ok_and(|g| g == init)
        {
            return Err(invalid(
                "exact init or CLI phase is not independently retired",
            ));
        }
        let proof = if let Some(frame) = &inert_frame {
            let consumed =
                receiver::consumed(raw, pipes.input, frame, &prepared.output, plan.principal())?;
            save(&allocation, "receiver-stdout.ndjson", raw)?;
            save(&allocation, "receiver-branch.json", &consumed.branch)?;
            save(&allocation, "receiver-final.json", &consumed.final_doc)?;
            consumed.evidence
        } else {
            let spool = hosted_spool
                .as_ref()
                .ok_or_else(|| invalid("hosted spool custody missing"))?;
            if volumes.as_ref().map(|v| &v.spool) != Some(&DirectoryIdentity::observe(spool)?)
                || DirectoryIdentity::observe(spool)?
                    != DirectoryIdentity::observe(&super::resources::hosted_spool(&plan)?)?
            {
                return Err(invalid("volatile spool generation changed"));
            }
            receiver::hosted_consumed(
                raw,
                &attempt,
                &binding,
                &written,
                deadline_ms,
                spool,
                plan.principal(),
            )?
        };
        let receiver_sha = save_json(
            &allocation,
            "receiver.json",
            &json!({"attempt":attempt,"observer":observer,
        "releaseStepSha256":release,"init":init,"binding":binding,"proof":proof}),
        )?;
        let containment_sha = save_json(
            &allocation,
            "containment.json",
            &json!({"attempt":attempt,"observer":observer,"init":init,
        "end":retired,"cliEmpty":true,"pipesEof":true,"stderrEmpty":true,"exitSha256":exit_sha,"reapSha256":reap_sha}),
        )?;
        let hosted_join = if let Some(volumes) = &volumes {
            let ctx = workspace::Context {
                selection: &selection, plan: &plan, attempt: &attempt,
                supervisor: &supervisor, observer: &observer, receiver: &init,
                receiver_pipes: pipes, ready_digest: &ready_digest, session: &session,
                deadline_ms, deadline, prepared: &prepared, policy: &policy,
                clock: &clock_pin, clock_evidence: &clock_evidence,
            };
            let cleanup_until_ms = selection.schedule().cleanup_until_ms;
            let frozen = tools.freeze(&ctx, &mut frontier, cleanup_until_ms, terminal_budget)?;
            let (seal, seal_sha): (Value, _) = get_json(&allocation, "workspace-sealed.json")?;
            let (freeze, freeze_sha): (Value, _) = get_json(&allocation, "workspace-frozen.json")?;
            if frozen != freeze_sha
                || freeze["workspaceSealSha256"] != seal_sha
                || serde_json::from_value::<DirectoryIdentity>(freeze["workspace"].clone())?
                    != volumes.workspace
            {
                return Err(invalid("hosted frozen candidate crossed workspace seal or backing"));
            }
            let accounting = super::hosted::accounting::verify(
                &allocation, (&attempt.attempt_id, &attempt.operation_id), &release, &proof, &seal,
                || cut_clock(cleanup_until_ms, terminal_budget),
            )?;
            let join = save_json(
                &allocation, "hosted-terminal-join.json", &json!({
                    "schema":"work-engine.direct-runc.hosted-terminal-join.v1",
                    "attempt":attempt, "observer":observer, "releaseStepSha256":release,
                    "receiverSha256":receiver_sha, "containmentSha256":containment_sha,
                    "frozenWorkspaceSha256":frozen, "hostAccountingSha256":accounting,
                }),
            )?;
            Some((join, frozen))
        } else {
            None
        };
        if let Some(volumes) = &volumes {
            if Volumes::observe(&plan, WorkspaceAccess::Sealed)? != *volumes {
                return Err(invalid("hosted volatile identities changed before cleanup"));
            }
            cut_clock(selection.schedule().cleanup_until_ms, terminal_budget)?;
        }
        drop(prepared);
        mark("observer.terminal", Some(true));
        // Drop the spool handle before the supervisor's ordinary unmount.
        drop(hosted_spool);
        send(wire, &Reply::Terminal)?;
        if !matches!(receive::<Request>(wire)?, Request::Cleanup) {
            return Err(invalid("retirement requires separate cleanup readback"));
        }
        mark("observer.cleanup", None);
        selection.cleanup(&plan, &allocation)?;
        let cleanup_budget = Instant::now() + AUX;
        let cleanup_sha = check_cleaned(
            &selection,
            &plan,
            &allocation,
            &frontier,
            &attempt,
            &observer,
        )?;
        let digest = match (volumes.as_ref(), hosted_join) {
            (Some(volumes), Some((join, frozen))) => {
                let check = || cut_clock(selection.schedule().cleanup_until_ms, cleanup_budget);
                check()?;
                super::oci::workspace_tool::idle(&plan)?;
                let tool = selection.workspace_tool_root.as_ref()
                    .ok_or_else(|| invalid("hosted cleanup has no selected tool root"))?;
                tool.check_released(plan.deployment_scope(), plan.allocation())?;
                volumes.check_released(&plan, &allocation)?;
                tools.check_retained(&plan, &allocation, &frozen, &check)?;
                archive::checked(&allocation, "hosted-terminal-join.json", &join)?;
                selection.cleanup(&plan, &allocation)?;
                let writer_boundary = tools.rejoin_holders(&selection, &plan, &supervisor, &observer)?;
                workspace_absent_from_view(std::path::Path::new("/proc/1/mountinfo"), &volumes.workspace)?;
                check()?;
                save_json(&allocation, HOSTED_RETIREMENT, &HostedRetirement {
                    schema: "work-engine.direct-runc.hosted-retirement.v2",
                    attempt: &attempt,
                    observer: &observer,
                    release_step_sha256: &release,
                    hosted_job_sha256: selection.hosted_job_sha256()
                        .ok_or_else(|| invalid("hosted cleanup has no selected job"))?,
                    terminal_join_sha256: &join,
                    receiver_sha256: &receiver_sha,
                    exit_sha256: &exit_sha,
                    containment_sha256: &containment_sha,
                    cleanup_sha256: &cleanup_sha,
                    frozen_workspace_sha256: &frozen,
                    released_volumes: volumes,
                    writer_boundary,
                    released_tool_root: tool,
                })?
            }
            (None, None) if !plan.is_hosted() => save_json(
                &allocation,
                "direct-retirement.json",
                &Retirement {
                    schema: ONE_INIT_RETIREMENT_SCHEMA,
                    attempt,
                    release_step_sha256: release,
                    receiver_sha256: receiver_sha,
                    exit_sha256: exit_sha,
                    containment_sha256: containment_sha,
                    cleanup_sha256: cleanup_sha,
                },
            )?,
            _ => return Err(invalid("retirement proof crossed the selected route")),
        };
        mark("observer.cleanup", Some(true));
        send(wire, &Reply::Settled { digest })
    })();
    if let Err(error) = &outcome {
        // Preserve the bounded actual pipe observations even when they
        // contradict EOF, stdout framing or retirement. A failure archive
        // is evidence, never a substitute for the positive record.
        let _ = output.out.drain_tick();
        let _ = output.err.drain_tick();
        let (stdout, out_overflow, out_eof) = output.out.observation();
        let (stderr, err_overflow, err_eof) = output.err.observation();
        let (out, err, reason) = if plan.is_hosted() {
            // Provider and Pi observations may contain task or context bytes.
            // Even failure evidence must not persist their raw contents.
            (
                Some(crate::digest(stdout)),
                Some(crate::digest(stderr)),
                "hosted observer did not establish the selected cut".to_owned(),
            )
        } else {
            (
                save(&diagnostic, "failure-stdout.raw", stdout).ok(),
                save(&diagnostic, "failure-stderr.raw", stderr).ok(),
                error.to_string(),
            )
        };
        let _ = save_json(
            &diagnostic,
            "observer-failure.json",
            &json!({
                "reason":reason,
                "stdoutSha256":out, "stdoutOverflow":out_overflow, "stdoutEof":out_eof,
                "stderrSha256":err, "stderrOverflow":err_overflow, "stderrEof":err_eof,
            }),
        );
    }
    if plan.is_hosted() {
        outcome.map_err(|e| {
            io::Error::new(
                e.kind(),
                "hosted observer did not establish the selected cut",
            )
        })
    } else {
        outcome
    }
}

struct FirstFrameCut<'a> {
    allocation: &'a File,
    attempt: &'a ControlledAttemptKey,
    init: &'a InitGeneration,
    session: &'a str,
    stdin: super::InputIdentity,
    ready_digest: &'a str,
    deadline_ms: u64,
}

impl FirstFrameCut<'_> {
    fn checked_write(&self, expected: Option<&str>) -> io::Result<(HeldBinding, Value, String)> {
        let (applied_ready, applied_sha) = get_json(self.allocation, "applied-ready.json")?;
        if applied_sha != self.ready_digest {
            return Err(invalid("one-init Held cut changed before marked delivery readback"));
        }
        let binding = HeldBinding::from_checked_ready(
            self.attempt, self.init, self.session, self.stdin, self.ready_digest, &applied_ready,
        )?;
        let (intent, intent_sha): (Value, _) = get_json(self.allocation, "release-intent.json")?;
        let (dispatch, _): (Value, _) = get_json(self.allocation, "release-mark.json")?;
        let (written, write_sha): (Value, _) = get_json(self.allocation, "release-written.json")?;
        let step = dispatch["stepSha256"].as_str().filter(|sha| super::resources::is_sha(sha));
        if intent["binding"] != json!(binding)
            || intent["attemptId"] != self.attempt.attempt_id
            || intent["readySha256"] != self.ready_digest
            || intent["directStdin"] != json!(self.stdin)
            || intent["taskSha256"] != self.attempt.task_sha256
            || intent["taskByteBound"] != self.attempt.task_byte_bound
            || intent["deadlineMs"] != self.deadline_ms
            || step.is_none() || expected.is_some_and(|sha| Some(sha) != step)
            || dispatch["intentSha256"] != intent_sha
            || dispatch["attemptId"] != self.attempt.attempt_id
            || dispatch["readySha256"] != self.ready_digest
            || written["stepSha256"].as_str() != step
            || !written["frameSha256"].as_str().is_some_and(super::resources::is_sha)
            || dispatch["frameSha256"] != written["frameSha256"]
            || !written["bytes"].as_u64().is_some_and(|len| (1..=super::pipe::ATOMIC_INPUT_BYTES as u64).contains(&len))
        {
            return Err(invalid("observer readback crosses marked first frame"));
        }
        Ok((binding, written, write_sha))
    }
}

pub(super) fn check_cleaned(
    selection: &Selection,
    plan: &super::OciPlan,
    allocation: &File,
    frontier: &Frontier,
    attempt: &ControlledAttemptKey,
    observer: &InitGeneration,
) -> io::Result<String> {
    archive::expected_unmounted(plan, &selection.unmounted_root)?;
    super::resources::check_loop_inactive(plan, &selection.resources)?;
    let output = protected(&plan.allocation().join("out"), 0o700)?;
    if DirectoryIdentity::observe(&output)? != selection.resources.output
        || output.metadata()?.gid() != 0
        || !frontier.is_absent()?
        || !absent(allocation, "r")?
        || !absent(allocation, "p")?
        || !absent(allocation, "init.pid")?
        || !absent(allocation, "b/config.json")?
        || !absent(allocation, ".cleanup-abort.pending")?
        || !absent(allocation, "cleanup-abort.json")?
    {
        return Err(invalid(
            "exact workload, bundle or output cleanup was not independently observed",
        ));
    }
    match fs::symlink_metadata(&selection.placement.cli_cgroup) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
        Ok(_) => return Err(invalid("exact runtime CLI cgroup still present")),
    }
    save_json(
        allocation,
        "cleanup.json",
        &json!({"attempt":attempt,"observer":observer,"remainingRuntimeWork":false,
        "workloadAbsent":true,"cliAbsent":true,"inputClosed":true,"outputRevoked":true,
        "rootUnmounted":selection.unmounted_root,"loopInactive":true,"retainedSourceAndEvidence":true}),
    )
}

#[cfg(test)]
mod tests;

fn held_entry(
    output: &Capture,
    prepared: &Prepared,
    plan: &super::OciPlan,
    cut: &super::observe::Cut<'_>,
    clock_evidence: &Value,
    ev: &mut super::observe::Evidence,
    exact: bool,
) -> io::Result<()> {
    ev.critical("entry.clockDomain", clock_evidence.clone());
    if !exact {
        return Err(invalid("Held entry has no exact init generation"));
    }
    ev.guard(
        "entry.held.admissionClock",
        cut_clock(cut.wall_until_ms, cut.deadline),
    )?;
    let pipes = output.observe_held_pipes(&cut.pipes, ev);
    let metadata = ev.guard(
        "entry.held.stdin",
        fs::metadata(format!("/proc/{}/fd/0", cut.init.pid))
            .map(|m| (m.uid(), m.mode(), m.dev(), m.ino())),
    );
    let seal = metadata.and_then(|(uid, mode, _, _)| {
        if uid != 0 || mode & 0o7777 != 0 {
            return Err(invalid("init input is not independently observed sealed"));
        }
        Ok(())
    });
    let seal = ev.guard("entry.held.seal", seal);
    let clock = ev.guard("entry.held.clock", cut.check());
    let prepared = ev.guard("entry.held.preparation", prepared.recheck(plan));
    pipes.and(seal).and(clock).and(prepared)
}

// SAFETY: the exec child exclusively owns the installed raw slot.
unsafe fn import_handoff_fd(fd: RawFd) -> io::Result<File> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    zero(unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) })?;
    Ok(file)
}

struct Capture {
    out: OutputPipe,
    err: OutputPipe,
}
impl Capture {
    /// Import the private exec handoff once, before any observer helper can run.
    /// The caller must exclusively own any live raw descriptors in these slots.
    unsafe fn from_handoff() -> io::Result<Self> {
        // Attempt both imports before validation, so both live slots become
        // close-on-exec and owned (or closed) even when one is rejected.
        let out = unsafe { import_handoff_fd(CAPTURE_STDOUT) };
        let err = unsafe { import_handoff_fd(CAPTURE_STDERR) };
        Ok(Self {
            out: OutputPipe::from_retained_reader(out?)?,
            err: OutputPipe::from_retained_reader(err?)?,
        })
    }

    fn observe_held_pipes(
        &self,
        pipes: &StdioIdentity,
        ev: &mut super::observe::Evidence,
    ) -> io::Result<()> {
        let compared = self.check_identities(pipes, |sample| {
            ev.critical("entry.held.pipeEndpoints", sample);
        });
        ev.guard("entry.held.pipes", compared)
    }

    fn check_identities(
        &self,
        pipes: &StdioIdentity,
        record: impl FnOnce(Value),
    ) -> io::Result<()> {
        let out = self.out.identity();
        let err = self.err.identity();
        let source = |id: &io::Result<super::InputIdentity>| {
            id.as_ref().map_or_else(
                |e| json!({"error":e.to_string(),"errno":e.raw_os_error()}),
                |v| json!(v),
            )
        };
        record(json!({"requested":pipes,"retained":{"stdout":source(&out),"stderr":source(&err)}}));
        if pipes.stdout != out?
            || pipes.stderr != err?
            || pipes.stdout == pipes.stderr
            || pipes.input == pipes.stdout
            || pipes.input == pipes.stderr
        {
            return Err(invalid("observer inherited pipes or init do not match"));
        }
        Ok(())
    }

    fn tick(&mut self) -> io::Result<()> {
        self.out.drain_tick()?;
        self.err.drain_tick()?;
        let (_, a, _) = self.out.observation();
        let (err, b, _) = self.err.observation();
        if a || b || !err.is_empty() {
            return Err(invalid(
                "output exceeded capture or fixed receiver wrote stderr",
            ));
        }
        Ok(())
    }
}
