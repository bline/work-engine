use super::{invalid, zero};
use serde::{Deserialize, Serialize};
use slice_campaign_identity::ControlledAttemptKey;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::{fs::MetadataExt, process::CommandExt};
use std::process::Command;
use std::time::Instant;

const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

/// The protected launcher must place the helper outside the controller's
/// teardown *cgroup/unit* too. setsid only establishes Unix group separation.
/// No parent-death kill; no socket reconnect that can grant a new effect.
pub fn supervisor_session(command: &mut Command) -> &mut Command {
    // SAFETY: the callback runs only the async-signal-safe setsid syscall
    // before exec; it never runs code in the calling controller process.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitGeneration {
    pub runtime_id: String,
    pub boot_id: String,
    pub pid: u32,
    pub start_ticks: u64,
}

fn runtime_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl InitGeneration {
    /// A generation read is not proof of wait rights. The owner additionally
    /// checks the exact live pidfd and P_PIDFD, never opens a substitute pidfd.
    pub fn observe(runtime_id_value: &str, pid: u32) -> io::Result<Self> {
        if !runtime_id(runtime_id_value) || pid <= 1 || pid > i32::MAX as u32 {
            return Err(invalid("invalid direct init identity"));
        }
        let start_ticks = crate::proc_stat(pid)
            .and_then(|v| v.0.parse().ok())
            .filter(|v| *v > 0)
            .ok_or_else(|| invalid("exact init generation unavailable"))?;
        let boot_id = fs::read_to_string(BOOT_ID)?.trim_end().to_owned();
        Ok(Self {
            runtime_id: runtime_id_value.into(),
            boot_id,
            pid,
            start_ticks,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExitCause {
    Exited { code: i32 },
    Killed { signal: i32 },
    CoreDumped { signal: i32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitObservation {
    pub schema: String,
    pub attempt: ControlledAttemptKey,
    pub supervisor: InitGeneration,
    pub init: InitGeneration,
    // Raw waitid cause/status retained along with the interpreted form.
    pub si_code: i32,
    pub si_status: i32,
    pub cause: ExitCause,
}

struct WaitableInit {
    generation: InitGeneration,
    pidfd: OwnedFd,
}

impl WaitableInit {
    fn wait(&self, retain: bool) -> io::Result<Option<(i32, i32, ExitCause)>> {
        wait_pidfd(&self.pidfd, self.generation.pid, retain)
    }
}

fn wait_pidfd(
    pidfd: &OwnedFd,
    expected_pid: u32,
    retain: bool,
) -> io::Result<Option<(i32, i32, ExitCause)>> {
    let mut si = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    let bits = libc::WEXITED | libc::WNOHANG | if retain { libc::WNOWAIT } else { 0 };
    loop {
        // SAFETY: output buffer is writable and the exact fd is retained.
        match zero(unsafe {
            libc::waitid(libc::P_PIDFD, pidfd.as_raw_fd() as _, si.as_mut_ptr(), bits)
        }) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        }
        break;
    }
    // SAFETY: zero-initialized memory, after successful waitid; only read
    // status for an actual SIGCHLD wait event from the selected task.
    let si = unsafe { si.assume_init() };
    let pid = unsafe { si.si_pid() };
    if pid == 0 {
        return Ok(None);
    }
    if pid as u32 != expected_pid || si.si_signo != libc::SIGCHLD {
        return Err(invalid("wait returned a different init"));
    }
    let status = unsafe { si.si_status() };
    let cause = match si.si_code {
        libc::CLD_EXITED => ExitCause::Exited { code: status },
        libc::CLD_KILLED => ExitCause::Killed { signal: status },
        libc::CLD_DUMPED => ExitCause::CoreDumped { signal: status },
        _ => return Err(invalid("not an init exit event")),
    };
    Ok(Some((si.si_code, status, cause)))
}

#[derive(Serialize)]
struct WaitOwnerEntry<'a> {
    schema: &'static str,
    attempt: &'a ControlledAttemptKey,
    supervisor: &'a InitGeneration,
}

/// One attempt, one adopted init, one kernel waiter. Keep this value and the
/// retained stream endpoints in the helper (not in the controller). None of
/// these operations performs Create/Start, launches a receiver, authorizes
/// cleanup, or implies retirement of other work in the attempt's cgroup.
pub struct AttemptWaitOwner {
    attempt: ControlledAttemptKey,
    core: WaitOwnerCore,
}

impl AttemptWaitOwner {
    /// Establish BEFORE spawning Create, in a fresh single-attempt helper.
    /// Its caller must ensure no SIGCHLD auto-reap and no competing waiter.
    pub fn enter(attempt: ControlledAttemptKey, directory: File) -> io::Result<Self> {
        attempt
            .validate()
            .map_err(|_| invalid("invalid Campaign attempt"))?;
        let supervisor = WaitOwnerCore::fresh(&attempt.attempt_id, &directory)?;
        let entry = WaitOwnerEntry {
            schema: "work-engine.direct-runc.wait-owner.v1",
            attempt: &attempt,
            supervisor: &supervisor,
        };
        let core = WaitOwnerCore::claim(supervisor.clone(), directory, &entry)?;
        Ok(Self { attempt, core })
    }

    pub(super) fn attempt(&self) -> &ControlledAttemptKey {
        &self.attempt
    }

    pub fn bind_adopted(&mut self, expected: InitGeneration, pidfd: OwnedFd) -> io::Result<()> {
        self.core.bind_adopted(expected, pidfd)
    }

    pub fn check_pre_start(&self) -> io::Result<&InitGeneration> {
        self.core.check_pre_start()
    }

    pub fn collect_ready(&mut self) -> io::Result<Option<ExitObservation>> {
        self.core.collect_ready(
            |supervisor, init, si_code, si_status, cause| ExitObservation {
                schema: "work-engine.direct-runc.init-exit.v1".into(),
                attempt: self.attempt.clone(),
                supervisor: supervisor.clone(),
                init: init.clone(),
                si_code,
                si_status,
                cause,
            },
        )
    }

    pub fn wait_tick(&self, until: Instant) -> io::Result<()> {
        self.core.wait_tick(until)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DiagnosticExit {
    pub schema: String,
    pub supervisor: InitGeneration,
    pub init: InitGeneration,
    pub si_code: i32,
    pub si_status: i32,
    pub cause: ExitCause,
}

pub(super) const DIAGNOSTIC_EXIT_SCHEMA: &str = "work-engine.root-diagnostic.init-exit.v1";

pub(super) struct DiagnosticWaitOwner {
    core: WaitOwnerCore,
    // Connection authentication is not generation or wait-rights proof.
    pending: Option<OwnedFd>,
}

impl DiagnosticWaitOwner {
    pub(super) fn enter(id: &str, directory: File) -> io::Result<Self> {
        let supervisor = WaitOwnerCore::fresh(id, &directory)?;
        let entry = serde_json::json!({
            "schema":"work-engine.root-diagnostic.wait-owner.v1", "supervisor":supervisor
        });
        Ok(Self {
            core: WaitOwnerCore::claim(supervisor, directory, &entry)?,
            pending: None,
        })
    }

    #[cfg(test)]
    pub(super) fn inert(supervisor: InitGeneration, directory: File) -> Self {
        Self {
            core: WaitOwnerCore::claim(supervisor, directory, &"inert wait owner").unwrap(),
            pending: None,
        }
    }

    #[cfg(test)]
    pub(super) fn inert_pending_fd(&self) -> Option<i32> {
        self.pending.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub(super) fn received(&mut self, pidfd: OwnedFd) {
        // The sole Create/accept call supplies this slot once.
        assert!(self.pending.is_none() && !self.core.bind_spent);
        self.pending = Some(pidfd);
    }

    pub(super) fn bind_received(&mut self, init: InitGeneration) -> io::Result<()> {
        self.bind_received_with(init, validate_wait_rights)
    }

    pub(super) fn bind_received_with(
        &mut self,
        init: InitGeneration,
        validate: impl FnOnce(&InitGeneration, &OwnedFd) -> io::Result<()>,
    ) -> io::Result<()> {
        let pending = self
            .pending
            .as_ref()
            .ok_or_else(|| invalid("no received diagnostic pidfd"))?;
        self.core.begin_bind(&init)?;
        validate(&init, pending)?;
        self.core.init = Some(WaitableInit {
            generation: init,
            pidfd: self.pending.take().expect("validated received pidfd"),
        });
        Ok(())
    }

    pub(super) fn check_pre_start(&self) -> io::Result<&InitGeneration> {
        self.core.check_pre_start()
    }

    pub(super) fn collect_ready(&mut self) -> io::Result<Option<DiagnosticExit>> {
        self.core.collect_ready(
            |supervisor, init, si_code, si_status, cause| DiagnosticExit {
                schema: DIAGNOSTIC_EXIT_SCHEMA.into(),
                supervisor: supervisor.clone(),
                init: init.clone(),
                si_code,
                si_status,
                cause,
            },
        )
    }

    pub(super) fn wait_tick(&self, until: Instant) -> io::Result<()> {
        self.core.wait_tick(until)
    }
}

pub(super) const WORKSPACE_EXIT_SCHEMA: &str = "work-engine.direct-runc.workspace-tool-exit.v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkspaceExit {
    pub(super) schema: String,
    pub(super) supervisor: InitGeneration,
    pub(super) init: InitGeneration,
    pub(super) si_code: i32,
    pub(super) si_status: i32,
    pub(super) cause: ExitCause,
}

impl WorkspaceExit {
    pub(super) fn ordinary_code(&self) -> io::Result<u8> {
        let code = u8::try_from(self.si_status).map_err(invalid)?;
        if self.schema != WORKSPACE_EXIT_SCHEMA || self.si_code != libc::CLD_EXITED
            || self.cause != (ExitCause::Exited { code: self.si_status })
        {
            return Err(invalid("workspace tool did not exit ordinarily"));
        }
        Ok(code)
    }
}

/// Wait ownership is per tool subject and on the existing supervisor. Its
/// evidence directory and consumed pidfd are never the receiver's wait slot.
pub(super) struct WorkspaceWaitOwner(WaitOwnerCore);

impl WorkspaceWaitOwner {
    pub(super) fn enter(id: &str, directory: File) -> io::Result<Self> {
        let supervisor = WaitOwnerCore::fresh(id, &directory)?;
        let entry = serde_json::json!({
            "schema":"work-engine.direct-runc.workspace-tool-wait-owner.v1", "supervisor":supervisor,
        });
        Ok(Self(WaitOwnerCore::claim(supervisor, directory, &entry)?))
    }

    pub(super) fn bind(&mut self, expected: InitGeneration, pidfd: OwnedFd) -> io::Result<()> {
        self.0.bind_adopted(expected, pidfd)
    }

    pub(super) fn check_pre_start(&self) -> io::Result<&InitGeneration> {
        self.0.check_pre_start()
    }

    pub(super) fn collect_ready(&mut self) -> io::Result<Option<WorkspaceExit>> {
        self.0.collect_ready(|supervisor, init, si_code, si_status, cause| WorkspaceExit {
            schema: WORKSPACE_EXIT_SCHEMA.into(),
            supervisor: supervisor.clone(),
            init: init.clone(),
            si_code,
            si_status,
            cause,
        })
    }

    pub(super) fn wait_tick(&self, until: Instant) -> io::Result<()> {
        self.0.wait_tick(until)
    }
}

fn validate_wait_rights(expected: &InitGeneration, pidfd: &OwnedFd) -> io::Result<()> {
    prove_wait_rights(
        expected,
        pidfd,
        || {
            Ok(
                fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd()))?
                    .lines()
                    .find_map(|line| line.strip_prefix("Pid:")?.trim().parse::<u32>().ok()),
            )
        },
        || InitGeneration::observe(&expected.runtime_id, expected.pid),
        |fd, pid| wait_pidfd(fd, pid, true).map(|_| ()),
    )
}

pub(super) fn prove_wait_rights(
    expected: &InitGeneration,
    pidfd: &OwnedFd,
    pid: impl FnOnce() -> io::Result<Option<u32>>,
    generation: impl FnOnce() -> io::Result<InitGeneration>,
    wait_retain: impl FnOnce(&OwnedFd, u32) -> io::Result<()>,
) -> io::Result<()> {
    if pid()? != Some(expected.pid) || generation()? != *expected {
        return Err(invalid("pidfd and selected init generation differ"));
    }
    // ECHILD is fatal even if poll or signal on the pidfd would succeed.
    wait_retain(pidfd, expected.pid)
}

struct WaitOwnerCore {
    supervisor: InitGeneration,
    directory: File,
    init: Option<WaitableInit>,
    bind_spent: bool,
    collection_spent: bool,
}

impl WaitOwnerCore {
    fn fresh(id: &str, directory: &File) -> io::Result<InitGeneration> {
        check_directory(directory)?;
        let pid = std::process::id();
        // SAFETY: queries the current process, then configures subreaping.
        if unsafe { libc::getsid(0) } != pid as i32 {
            return Err(invalid("wait owner is not a separately lived session"));
        }
        if fs::read_dir("/proc/self/task")?.count() != 1 {
            return Err(invalid(
                "wait owner is not a dedicated single-threaded helper",
            ));
        }
        let mut handler = std::mem::MaybeUninit::<libc::sigaction>::uninit();
        // SAFETY: read only the helper's SIGCHLD disposition.
        zero(unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), handler.as_mut_ptr()) })?;
        let handler = unsafe { handler.assume_init() };
        if handler.sa_sigaction != libc::SIG_DFL || handler.sa_flags & libc::SA_NOCLDWAIT != 0 {
            return Err(invalid(
                "wait owner has a competing or auto-reaping SIGCHLD disposition",
            ));
        }
        zero(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) })?;
        let supervisor = InitGeneration::observe(id, pid)?;
        for name in [
            c"wait-owner.json",
            c".wait-owner.pending",
            c"exit.json",
            c"reap.json",
            c".exit.pending",
            c".reap.pending",
        ] {
            let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: bounded dir-relative lookup; do not follow symlinks.
            if unsafe {
                libc::fstatat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    st.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } == 0
            {
                return Err(invalid("attempt already has wait evidence; never rearm"));
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::NotFound {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(supervisor)
    }

    fn claim(
        supervisor: InitGeneration,
        directory: File,
        entry: &impl Serialize,
    ) -> io::Result<Self> {
        let bytes = serde_json::to_vec(entry)?;
        persist(
            &directory,
            c".wait-owner.pending",
            c"wait-owner.json",
            &bytes,
        )?;
        Ok(Self {
            supervisor,
            directory,
            init: None,
            bind_spent: false,
            collection_spent: false,
        })
    }

    /// Bind after Create has returned and orphan adoption has occurred. The
    /// pidfd must come from the exact protected Create route; this checker
    /// must never use a numeric PID to open its replacement.
    fn bind_adopted(&mut self, expected: InitGeneration, pidfd: OwnedFd) -> io::Result<()> {
        self.begin_bind(&expected)?;
        validate_wait_rights(&expected, &pidfd)?;
        self.init = Some(WaitableInit {
            generation: expected,
            pidfd,
        });
        Ok(())
    }

    fn begin_bind(&mut self, expected: &InitGeneration) -> io::Result<()> {
        if std::mem::replace(&mut self.bind_spent, true)
            || expected.runtime_id != self.supervisor.runtime_id
        {
            return Err(invalid("init binding spent or crossed attempt"));
        }
        Ok(())
    }

    /// Pre-Start check is not an effect grant. An already-exited init can
    /// still be collected, but cannot pass this check.
    fn check_pre_start(&self) -> io::Result<&InitGeneration> {
        let init = self
            .init
            .as_ref()
            .ok_or_else(|| invalid("no exact init wait rights"))?;
        if init.wait(true)?.is_some() || self.collection_spent {
            return Err(invalid("adopted init already terminal"));
        }
        Ok(&init.generation)
    }

    /// Run between bounded stream ticks; exact status is persisted before the
    /// sole consuming wait. A persistence/ack error is no success, no retry,
    /// and by design does NOT reap before sync of the exit record completes.
    fn collect_ready<T: Serialize>(
        &mut self,
        project: impl FnOnce(&InitGeneration, &InitGeneration, i32, i32, ExitCause) -> T,
    ) -> io::Result<Option<T>> {
        if self.collection_spent {
            return Err(invalid("wait collection already spent"));
        }
        let init = self
            .init
            .as_ref()
            .ok_or_else(|| invalid("no exact init wait rights"))?;
        let Some((si_code, si_status, cause)) = init.wait(true)? else {
            return Ok(None);
        };
        self.collection_spent = true;
        let exit = project(
            &self.supervisor,
            &init.generation,
            si_code,
            si_status,
            cause.clone(),
        );
        let bytes = serde_json::to_vec(&exit)?;
        persist(&self.directory, c".exit.pending", c"exit.json", &bytes)?;
        if init.wait(false)? != Some((si_code, si_status, cause)) {
            return Err(invalid("consuming wait differs from durable exit"));
        }
        persist(
            &self.directory,
            c".reap.pending",
            c"reap.json",
            &serde_json::to_vec(&serde_json::json!({
                "schema": "work-engine.direct-runc.init-reap.v1",
                "exact_exit_sha256": crate::digest(&bytes),
            }))?,
        )?;
        Ok(Some(exit))
    }

    /// Bounded wait for the next collection tick. Returns on PIDFD readiness
    /// or the tick bound; does not consume status or hide an unknown result.
    fn wait_tick(&self, until: Instant) -> io::Result<()> {
        let init = self
            .init
            .as_ref()
            .ok_or_else(|| invalid("no exact init wait rights"))?;
        let mut pollfd = libc::pollfd {
            fd: init.pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = until
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(20) as i32;
        // SAFETY: the fd and poll structure are live for exactly this call.
        if unsafe { libc::poll(&raw mut pollfd, 1, millis) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        Ok(())
    }
}

fn check_directory(dir: &File) -> io::Result<()> {
    let m = dir.metadata()?;
    // SAFETY: reads only current effective credentials.
    if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7077 != 0 {
        return Err(invalid(
            "wait evidence directory is not private Host custody",
        ));
    }
    Ok(())
}

pub(super) fn persist(
    dir: &File,
    temp: &std::ffi::CStr,
    final_name: &std::ffi::CStr,
    bytes: &[u8],
) -> io::Result<()> {
    check_directory(dir)?;
    // SAFETY: fixed single-component paths under the retained directory, no
    // replacement or symlink traversal. Success transfers a new descriptor.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            temp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    use std::os::fd::FromRawFd;
    let mut f = unsafe { File::from_raw_fd(fd) };
    f.write_all(bytes)?;
    f.sync_all()?;
    zero(unsafe {
        libc::renameat2(
            dir.as_fd().as_raw_fd(),
            temp.as_ptr(),
            dir.as_fd().as_raw_fd(),
            final_name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    })?;
    dir.sync_all()
}
