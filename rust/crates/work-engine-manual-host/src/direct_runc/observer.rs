//! Dedicated fixed observer process. Its only channel is a private socketpair
//! and the two nonblocking *read* pipe ends; no Campaign writer, workload input
//! writer, wait-owner rights, runtime command or cleanup port is passed in.
use super::archive::{self, absent, get_json, save, save_json};
use super::containment::Frontier;
use super::observe::{ObserverPolicy, StdioIdentity};
use super::policy::AppArmor;
use super::receiver::{self, Frame};
use super::resources::{Prepared, membership, protected};
use super::selection::{MAX_RUN_MS, Selection, group_empty, launch_clock, until_wall, wall};
use super::{
    DirectoryIdentity, ExitCause, ExitObservation, InitGeneration, OutputPipe, invalid, within,
    zero,
};
use rustix::net::sockopt::socket_peercred;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use slice_campaign::controlled_builder_admission::direct_runc::{Retirement, observe_selection};
use slice_campaign_identity::ControlledAttemptKey;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::{fs::MetadataExt, net::UnixStream, process::CommandExt};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const MESSAGE: u32 = 8192;
const AUX: Duration = Duration::from_secs(3);

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Arm {
        supervisor: InitGeneration,
        attempt: ControlledAttemptKey,
        deadline_ms: u64,
    },
    Held {
        init: InitGeneration,
        pipes: StdioIdentity,
    },
    Ready,
    Pump,
    Terminal {
        frame: Frame,
        release: String,
    },
    Cleanup,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Reply {
    Armed { observer: InitGeneration },
    Held { digest: String },
    Pending,
    Ready { digest: String, session: String },
    Pumped,
    Terminal,
    Settled { digest: String },
    Unavailable { reason: String },
}

fn send<T: Serialize>(wire: &mut UnixStream, message: &T) -> io::Result<()> {
    let raw = serde_json::to_vec(message)?;
    if raw.is_empty() || raw.len() > MESSAGE as usize {
        return Err(invalid("observer message exceeds bound"));
    }
    wire.write_all(&(raw.len() as u32).to_be_bytes())?;
    wire.write_all(&raw)
}

fn receive<T: DeserializeOwned>(wire: &mut UnixStream) -> io::Result<T> {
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
}

impl Client {
    pub(super) fn spawn(stdout: OutputPipe, stderr: OutputPipe) -> io::Result<Self> {
        let (wire, peer) = UnixStream::pair()?;
        let out = duplicate(stdout.reader())?;
        let err = duplicate(stderr.reader())?;
        let stdio = Stdio::from(OwnedFd::from(peer));
        let mut cmd = Command::new("/proc/self/exe");
        cmd.arg("__observe-on-private-channel")
            .env_clear()
            .current_dir("/")
            .stdin(stdio)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(out.as_raw_fd(), 3) != 3 || libc::dup2(err.as_raw_fd(), 4) != 4 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        Ok(Self {
            wire,
            child,
            closed: false,
        })
    }

    pub(super) fn ask(&mut self, request: Request, deadline: Instant) -> io::Result<Reply> {
        within(deadline)?;
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(AUX)
            .max(Duration::from_millis(1));
        self.wire.set_read_timeout(Some(timeout))?;
        self.wire.set_write_timeout(Some(timeout))?;
        let result = send(&mut self.wire, &request).and_then(|_| receive(&mut self.wire));
        within(deadline)?;
        match result? {
            Reply::Unavailable { reason } => {
                Err(invalid(format!("independent observer refused: {reason}")))
            }
            reply => Ok(reply),
        }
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

impl Drop for Client {
    fn drop(&mut self) {
        if !self.closed {
            self.wire.shutdown(std::net::Shutdown::Both).ok();
        }
    }
}

pub(super) fn run() -> io::Result<()> {
    // This internal method verifies the private supervisor peer and its
    // independently selected configuration before consuming any records.
    let mut wire = unsafe { UnixStream::from_raw_fd(0) };
    wire.set_write_timeout(Some(AUX))?;
    wire.set_read_timeout(Some(Duration::from_secs(245)))?;
    let result = observe(&mut wire);
    if let Err(e) = &result {
        let reason = e.to_string().chars().take(512).collect();
        let _ = send(&mut wire, &Reply::Unavailable { reason });
    }
    result
}

fn observe(wire: &mut UnixStream) -> io::Result<()> {
    let Request::Arm {
        supervisor,
        attempt,
        deadline_ms,
    } = receive(wire)?
    else {
        return Err(invalid("observer entry is not Arm"));
    };
    let peer = socket_peercred(&*wire)?;
    let (selected, doc) = observe_selection().map_err(invalid)?;
    let (selection, plan) = Selection::parse(doc.as_bytes(), &selected)?;
    let parent = unsafe { libc::getppid() } as u32;
    if attempt != selected
        || supervisor.runtime_id != attempt.attempt_id
        || !peer.uid.is_root()
        || peer.pid.as_raw_nonzero().get() as u32 != parent
        || supervisor.pid != parent
        || InitGeneration::observe(&attempt.attempt_id, parent)? != supervisor
        || membership(parent)? != selection.placement.supervisor_cgroup
        || membership(std::process::id())? != selection.placement.supervisor_cgroup
        || deadline_ms > selection.schedule().launch_until_ms
        || wall()? < selection.schedule().start_at_ms
    {
        return Err(invalid(
            "observer peer/generation/placement/selection crossed",
        ));
    }
    let deadline = until_wall(deadline_ms, MAX_RUN_MS)?;
    let mut frontier = Frontier::arm(&attempt.attempt_id, &selection.placement.workload_parent)?;
    let observer = InitGeneration::observe(&attempt.attempt_id, std::process::id())?;
    let prepared = Prepared::open(&plan, &selection.resources)?;
    let out = OutputPipe::from_retained_reader(unsafe { File::from_raw_fd(3) })?;
    let err = OutputPipe::from_retained_reader(unsafe { File::from_raw_fd(4) })?;
    // Read-only readers; nothing is inherited from this process again.
    for fd in [out.reader(), err.reader()] {
        zero(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    let mut output = Capture { out, err };
    let diagnostic = prepared.dir.try_clone()?;
    let outcome = (|| {
        let aa = AppArmor::pin(
            "docker-default",
            &selection.resources.loaded_apparmor_sha256,
            deadline,
        )?;
        let policy = ObserverPolicy {
            selected: &selection.policy,
            apparmor: &aa,
        };
        let allocation = prepared.dir.try_clone()?;
        send(
            wire,
            &Reply::Armed {
                observer: observer.clone(),
            },
        )?;
        let Request::Held { init, pipes } = receive(wire)? else {
            return Err(invalid("observer expected Create-held init"));
        };
        if init.runtime_id != attempt.attempt_id
            || init.boot_id != supervisor.boot_id
            || pipes.stdout != output.out.identity()?
            || pipes.stderr != output.err.identity()?
            || pipes.stdout == pipes.stderr
            || pipes.input == pipes.stdout
            || pipes.input == pipes.stderr
        {
            return Err(invalid("observer inherited pipes or init do not match"));
        }
        let m = fs::metadata(format!("/proc/{}/fd/0", init.pid))?;
        if m.uid() != 0 || m.mode() & 0o7777 != 0 {
            return Err(invalid("init input is not independently observed sealed"));
        }
        launch_clock(deadline_ms, deadline)?;
        prepared.recheck(&plan)?;
        let effective = policy.attest(&prepared, &mut frontier, &init, pipes, false, deadline)?;
        let digest = save_json(
            &allocation,
            "applied-created.json",
            &json!({"attempt":attempt,"observer":observer,"applied":effective}),
        )?;
        send(wire, &Reply::Held { digest })?;
        let (ready_digest, session) = loop {
            if !matches!(receive::<Request>(wire)?, Request::Ready) {
                return Err(invalid("observer expected running Ready poll"));
            }
            launch_clock(deadline_ms, deadline)?;
            output.tick()?;
            let (raw, _, eof) = output.out.observation();
            if eof {
                return Err(invalid("receiver ended before Held"));
            }
            if raw.last() != Some(&b'\n') {
                send(wire, &Reply::Pending)?;
                continue;
            }
            let session = receiver::ready(raw, pipes.input)?;
            let applied = policy.attest(&prepared, &mut frontier, &init, pipes, true, deadline)?;
            let digest = save_json(
                &allocation,
                "applied-ready.json",
                &json!({"attempt":attempt,"observer":observer,
            "applied":applied,"sessionId":session,"stdoutHeldSha256":crate::digest(raw)}),
            )?;
            send(
                wire,
                &Reply::Ready {
                    digest: digest.clone(),
                    session: session.clone(),
                },
            )?;
            break (digest, session);
        };
        let (frame, release) = loop {
            match receive(wire)? {
                Request::Pump => {
                    output.tick()?;
                    send(wire, &Reply::Pumped)?;
                }
                Request::Terminal { frame, release } => break (frame, release),
                _ => {
                    return Err(invalid(
                        "observer expected post-release capture or terminal",
                    ));
                }
            }
        };
        let frame_bytes = Frame::new(&attempt, session, deadline_ms)?.bytes()?;
        let frame_sha = crate::digest(&frame_bytes);
        let (dispatch, _): (Value, _) = get_json(&allocation, "release-mark.json")?;
        let (written, _): (Value, _) = get_json(&allocation, "release-written.json")?;
        if frame_bytes != frame.bytes()?
            || !super::resources::is_sha(&release)
            || dispatch["attemptId"] != attempt.attempt_id
            || dispatch["stepSha256"] != release
            || dispatch["frameSha256"] != frame_sha
            || dispatch["readySha256"] != ready_digest
            || written["stepSha256"] != release
            || written["frameSha256"] != frame_sha
            || written["bytes"] != frame_bytes.len()
        {
            return Err(invalid("terminal crosses marked first frame"));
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
        let consumed =
            receiver::consumed(raw, pipes.input, &frame, &prepared.output, plan.principal())?;
        save(&allocation, "receiver-stdout.ndjson", raw)?;
        save(&allocation, "receiver-branch.json", &consumed.branch)?;
        save(&allocation, "receiver-final.json", &consumed.final_doc)?;
        save(&allocation, "receiver-frame.ndjson", &frame_bytes)?;
        let receiver_sha = save_json(
            &allocation,
            "receiver.json",
            &json!({"attempt":attempt,"observer":observer,
        "releaseStepSha256":release,"init":init,"proof":consumed.evidence}),
        )?;
        let containment_sha = save_json(
            &allocation,
            "containment.json",
            &json!({"attempt":attempt,"observer":observer,"init":init,
        "end":retired,"cliEmpty":true,"pipesEof":true,"stderrEmpty":true,"exitSha256":exit_sha,"reapSha256":reap_sha}),
        )?;
        drop(prepared);
        send(wire, &Reply::Terminal)?;
        if !matches!(receive::<Request>(wire)?, Request::Cleanup) {
            return Err(invalid("retirement requires separate cleanup readback"));
        }
        selection.cleanup(&plan, &allocation)?;
        let cleanup_sha = check_cleaned(
            &selection,
            &plan,
            &allocation,
            &frontier,
            &attempt,
            &observer,
        )?;
        let digest = save_json(
            &allocation,
            "direct-retirement.json",
            &Retirement {
                schema: 1,
                attempt,
                release_step_sha256: release,
                receiver_sha256: receiver_sha,
                exit_sha256: exit_sha,
                containment_sha256: containment_sha,
                cleanup_sha256: cleanup_sha,
            },
        )?;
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
        let out = save(&diagnostic, "failure-stdout.raw", stdout);
        let err = save(&diagnostic, "failure-stderr.raw", stderr);
        let _ = save_json(
            &diagnostic,
            "observer-failure.json",
            &json!({
                "reason":error.to_string(),
                "stdoutSha256":out.ok(), "stdoutOverflow":out_overflow, "stdoutEof":out_eof,
                "stderrSha256":err.ok(), "stderrOverflow":err_overflow, "stderrEof":err_eof,
            }),
        );
    }
    outcome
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

struct Capture {
    out: OutputPipe,
    err: OutputPipe,
}
impl Capture {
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
