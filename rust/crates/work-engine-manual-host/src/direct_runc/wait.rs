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
        let mut si = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        let bits = libc::WEXITED | libc::WNOHANG | if retain { libc::WNOWAIT } else { 0 };
        loop {
            // SAFETY: output buffer is writable and the exact fd is retained.
            match zero(unsafe {
                libc::waitid(
                    libc::P_PIDFD,
                    self.pidfd.as_raw_fd() as _,
                    si.as_mut_ptr(),
                    bits,
                )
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
        if pid as u32 != self.generation.pid || si.si_signo != libc::SIGCHLD {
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
    supervisor: InitGeneration,
    directory: File,
    init: Option<WaitableInit>,
    bind_spent: bool,
    collection_spent: bool,
}

impl AttemptWaitOwner {
    /// Establish BEFORE spawning Create, in a fresh single-attempt helper.
    /// Its caller must ensure no SIGCHLD auto-reap and no competing waiter.
    pub fn enter(attempt: ControlledAttemptKey, directory: File) -> io::Result<Self> {
        attempt
            .validate()
            .map_err(|_| invalid("invalid Campaign attempt"))?;
        check_directory(&directory)?;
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
        let supervisor = InitGeneration::observe(&attempt.attempt_id, pid)?;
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
        // Consume this fixed allocation before any Create. Retain the record
        // even if the helper dies with no exit record. Campaign still owns
        // one-attempt exclusion across allocations and actual effect authority.
        let bytes = serde_json::to_vec(&WaitOwnerEntry {
            schema: "work-engine.direct-runc.wait-owner.v1",
            attempt: &attempt,
            supervisor: &supervisor,
        })?;
        persist(
            &directory,
            c".wait-owner.pending",
            c"wait-owner.json",
            &bytes,
        )?;
        Ok(Self {
            attempt,
            supervisor,
            directory,
            init: None,
            bind_spent: false,
            collection_spent: false,
        })
    }

    pub(super) fn attempt(&self) -> &ControlledAttemptKey {
        &self.attempt
    }

    /// Bind after Create has returned and orphan adoption has occurred. The
    /// pidfd must come from the exact protected Create route; this checker
    /// must never use a numeric PID to open its replacement.
    pub fn bind_adopted(&mut self, expected: InitGeneration, pidfd: OwnedFd) -> io::Result<()> {
        if std::mem::replace(&mut self.bind_spent, true)
            || expected.runtime_id != self.attempt.attempt_id
        {
            return Err(invalid("init binding spent or crossed attempt"));
        }
        let fdinfo_pid = fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd()))?
            .lines()
            .find_map(|line| line.strip_prefix("Pid:")?.trim().parse::<u32>().ok());
        if fdinfo_pid != Some(expected.pid)
            || InitGeneration::observe(&expected.runtime_id, expected.pid)? != expected
        {
            return Err(invalid("pidfd and selected init generation differ"));
        }
        let init = WaitableInit {
            generation: expected,
            pidfd,
        };
        // ECHILD here is fatal even when kill/poll on the pidfd would succeed.
        let _ = init.wait(true)?;
        self.init = Some(init);
        Ok(())
    }

    /// Pre-Start check is not an effect grant. An already-exited init can
    /// still be collected, but cannot pass this check.
    pub fn check_pre_start(&self) -> io::Result<&InitGeneration> {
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
    pub fn collect_ready(&mut self) -> io::Result<Option<ExitObservation>> {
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
        let exit = ExitObservation {
            schema: "work-engine.direct-runc.init-exit.v1".into(),
            attempt: self.attempt.clone(),
            supervisor: self.supervisor.clone(),
            init: init.generation.clone(),
            si_code,
            si_status,
            cause: cause.clone(),
        };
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
    pub fn wait_tick(&self, until: Instant) -> io::Result<()> {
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
