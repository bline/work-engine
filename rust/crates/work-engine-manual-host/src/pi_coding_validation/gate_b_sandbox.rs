//! Gate B outer launcher mechanics, not selection or case evidence. The
//! export effect owner must authorize each phase; a retained build does not
//! select executable bytes. Only an independent realized-link decision can.
use super::*;

#[path = "gate_b_sandbox/selection.rs"]
mod selection;
use selection::{CheckedHarness, Selection};
use slice_campaign::controlled_builder_admission::{
    ControlledSelectionOwner, HostedGateBDisposition, HostedGateBPhase,
};
use slice_campaign::subject_binding::CheckedControlledExport;

#[path = "gate_b_sandbox/keeper.rs"]
mod keeper;

/// The only verbs of the dedicated downstream adapter. No caller-supplied
/// path, attempt, selected executable, bytes or provider configuration.
pub fn effect_entry(args: impl Iterator<Item = std::ffi::OsString>) -> Result<String> {
    let args: Vec<_> = args.take(4).collect();
    let (scope, args) = crate::direct_runc::deployment_args(&args).map_err(|e| Error::Refused(e.to_string()))?;
    let operation = match args {
        [verb] if verb == "prepare-integrity" => keeper::prepare_integrity,
        [verb] if verb == "build" => keeper::build,
        [verb] if verb == "run" => keeper::run,
        _ => return refuse("Gate B effect adapter is disabled without one fixed phase verb"),
    };
    crate::direct_runc::host_boundary()?;
    exact_effect_parent()?;
    let owner =
        slice_campaign::controlled_builder_admission::direct_runc::Owner::open_export_owner(scope)
            .map_err(|e| Error::Refused(e.to_string()))?;
    operation(&owner)
}

const ARTIFACT_LIMIT: usize = 64 * 1024 * 1024;
const TERMINAL_LIMIT: usize = 1024 * 1024;
const DIAGNOSTIC_LIMIT: usize = 8 * 1024 * 1024;
const CANDIDATE: &str = "/gate-b/candidate";
const EVALUATOR: &str = "/gate-b/evaluator";
const LINKED: &str = "/gate-b/validated_bundle";
const BUILD_WORKER: &str = "/gate-b/build-worker";
const CAPTURE_WORKER: &str = "/gate-b/capture-worker";
const INSIDE_ID: &str = "65534";

pub(super) struct Runtime<'a> {
    pub tree: &'a Path,
    pub tree_sha256: &'a str,
    pub launcher_sha256: &'a str,
}

pub(super) struct FilePin<'a> {
    pub path: &'a Path,
    pub sha256: &'a str,
}

enum PhaseInput<'a> {
    Build,
    Run { linked: FilePin<'a> },
}

pub(super) enum Phase<'a> {
    Build {
        evaluator: &'a Path,
        evaluator_sha256: &'a str,
        worker: FilePin<'a>,
    },
    Run {
        // Must be selected and measured independently by the caller, not
        // just an ELF marker/hash from the adjacent build stream.
        linked: FilePin<'a>,
        worker: FilePin<'a>,
    },
}

pub(super) struct SettledStreams {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub(super) struct Prepared {
    command: Command,
    limit: usize,
    timeout: Duration,
}

pub(super) struct Launched {
    child: Child,
    limit: usize,
    deadline: Instant,
}

// Read-only measurement, before taking the Campaign owner cut. Protected
// runtime files and the root-owned stage must remain non-writable by
// other principals through spawn. Campaign repeats the exact export join.
pub(super) fn prepare(
    runtime: &Runtime<'_>,
    candidate: &Path,
    phase: Phase<'_>,
) -> Result<Prepared> {
    verify_inputs(runtime, candidate, &phase)?;
    let (limit, timeout) = match &phase {
        Phase::Build { .. } => (ARTIFACT_LIMIT, Duration::from_secs(900)),
        Phase::Run { .. } => (TERMINAL_LIMIT, Duration::from_secs(150)),
    };
    Ok(Prepared {
        command: command(runtime.tree, candidate, &phase),
        limit,
        timeout,
    })
}

fn start_current(
    owner: &ControlledSelectionOwner,
    selected: &Selection,
    export: &CheckedControlledExport,
    stage: &Path,
    input: PhaseInput<'_>,
    disposition: &HostedGateBDisposition,
) -> Result<(Launched, String)> {
    let selected_phase = match &input {
        PhaseInput::Build => HostedGateBPhase::Build,
        PhaseInput::Run { .. } => HostedGateBPhase::Run,
    };
    let (runtime, phase) = selected.phase(input);
    let prepared = prepare(&runtime, stage, phase)?;
    let (launched, intent_sha256) = owner
        .start_hosted_gate_b_phase(
            selected_phase,
            &selected.sha256,
            disposition,
            export,
            stage,
            |fence| prepared.spawn(selected.execution_uid, selected.execution_gid, fence),
        )
        .map_err(|e| Error::Refused(e.to_string()))?;
    Ok((launched?, intent_sha256))
}

impl Prepared {
    // Only in the current Campaign cut, after no-replace intent sync.
    fn spawn(mut self, uid: u32, gid: u32, fence: &File) -> Result<Launched> {
        exact_effect_parent()?;
        let fence_fd = fence.as_raw_fd();
        require_cloexec(fence_fd)?;
        let parent = unsafe { libc::getpid() };
        // Command's fork/exec error pipe returns only when exec commits or
        // fails. Independently the child still holds the kernel flock until
        // CLOEXEC, so parent death cannot unlock a pending exec. This clone
        // of the open description never survives into launcher userspace.
        // SAFETY: only immediate process-local syscalls, no Rust allocation.
        unsafe {
            self.command.pre_exec(move || {
                require_cloexec(fence_fd)?;
                become_launcher(uid, gid)?;
                arm_parent_death(parent)
            });
        }
        let deadline = Instant::now() + self.timeout;
        let child = self.command.spawn()?;
        Ok(Launched {
            child,
            limit: self.limit,
            deadline,
        })
    }
}

impl Launched {
    // Outside the Campaign cut; elapsed time includes spawn and handoff.
    pub(super) fn settle(mut self) -> Result<SettledStreams> {
        collect(
            &mut self.child,
            self.deadline.saturating_duration_since(Instant::now()),
            self.limit,
        )
    }
}

fn disjoint(paths: &[&Path]) -> Result<()> {
    for (index, &path) in paths.iter().enumerate() {
        if !path.is_absolute()
            || path == Path::new("/")
            || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
            || path.starts_with("/proc")
            || path.starts_with("/sys")
            || path.starts_with("/dev")
            || paths[index + 1..]
                .iter()
                .any(|p| p.starts_with(path) || path.starts_with(p))
        {
            return refuse("Gate B host inputs are not disjoint canonical file paths");
        }
    }
    Ok(())
}

fn exact_effect_parent() -> Result<()> {
    let pid = unsafe { libc::getpid() };
    if unsafe {
        libc::getuid() != 0
            || libc::geteuid() != 0
            || libc::getgid() != 0
            || libc::getegid() != 0
            || libc::getsid(0) != pid
    } {
        return refuse("Gate B requires a dedicated root-owned session");
    }
    let mut state = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    if unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), state.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let state = unsafe { state.assume_init() };
    if state.sa_flags & libc::SA_NOCLDWAIT != 0 || state.sa_sigaction != libc::SIG_DFL {
        return refuse("Gate B adapter cannot own the exact launcher wait");
    }
    Ok(())
}

fn require_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if fd <= 2 || flags < 0 || flags & libc::FD_CLOEXEC == 0 {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    Ok(())
}

fn become_launcher(uid: u32, gid: u32) -> io::Result<()> {
    #[repr(C)]
    struct CapHeader {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let cap_version_3 = CapHeader {
        version: 0x2008_0522,
        pid: 0,
    };
    let empty = [const {
        CapData {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        }
    }; 2];
    if [0, u32::MAX].contains(&uid) || [0, u32::MAX].contains(&gid) {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    if unsafe {
        libc::prctl(libc::PR_SET_KEEPCAPS, 0, 0, 0, 0) != 0
            || libc::prctl(
                libc::PR_CAP_AMBIENT,
                libc::PR_CAP_AMBIENT_CLEAR_ALL,
                0,
                0,
                0,
            ) != 0
            || libc::setgroups(0, std::ptr::null()) != 0
            || libc::syscall(libc::SYS_setresgid, gid, gid, gid) != 0
            || libc::syscall(libc::SYS_setresuid, uid, uid, uid) != 0
            || libc::syscall(libc::SYS_capset, &cap_version_3, empty.as_ptr()) != 0
    } {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn arm_parent_death(parent: libc::pid_t) -> io::Result<()> {
    // Linux clears PDEATHSIG on a credential change. Set it only after the
    // final credential transition, and refuse reparenting before registration.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::getppid() } != parent {
        return Err(io::Error::from_raw_os_error(libc::ECHILD));
    }
    Ok(())
}

fn verify_inputs(runtime: &Runtime<'_>, candidate: &Path, phase: &Phase<'_>) -> Result<()> {
    exact_effect_parent()?;
    let (extra, worker) = match phase {
        Phase::Build {
            evaluator, worker, ..
        } => (*evaluator, worker),
        Phase::Run { linked, worker } => (linked.path, worker),
    };
    let launcher = Path::new(BWRAP);
    disjoint(&[runtime.tree, candidate, extra, worker.path, launcher])?;
    verify_binary(
        &FilePin {
            path: launcher,
            sha256: runtime.launcher_sha256,
        },
        0,
        16 * 1024 * 1024,
    )?;
    verify_binary(worker, 0, ARTIFACT_LIMIT as u64)?;
    verify_tree(runtime.tree, runtime.tree_sha256)?;
    protected(candidate, true, 0)?;
    check_topology(candidate, Some(0))?;
    match phase {
        Phase::Build {
            evaluator,
            evaluator_sha256,
            ..
        } => {
            verify_tree(evaluator, evaluator_sha256)?;
            if !runtime.tree.join("bin/cargo").is_file()
                || !runtime.tree.join("bin/rustc").is_file()
                || !runtime.tree.join("vendor").is_dir()
            {
                return refuse("Gate B selected build runtime is incomplete");
            }
        }
        Phase::Run { linked, .. } => {
            verify_binary(linked, 0, ARTIFACT_LIMIT as u64)?;
            if !runtime.tree.join("bin/git").is_file()
                || ["vendor", "bin/cargo", "bin/rustc"]
                    .iter()
                    .any(|p| runtime.tree.join(p).exists())
            {
                return refuse("Gate B selected run runtime lacks Git or includes build inputs");
            }
        }
    }
    Ok(())
}

fn verify_binary(pin: &FilePin<'_>, uid: u32, max: u64) -> Result<()> {
    sha256_hex(pin.sha256)?;
    protected(pin.path, false, uid)?;
    if crate::file_digest_within(pin.path, None, max)? != pin.sha256 {
        return refuse("Gate B executable differs from its selection");
    }
    Ok(())
}

fn verify_tree(path: &Path, sha: &str) -> Result<()> {
    sha256_hex(sha)?;
    protected(path, true, 0)?;
    if runtime_digest(path, 0)? != sha {
        return refuse("Gate B protected tree differs from its measurement");
    }
    Ok(())
}

fn command(runtime: &Path, candidate: &Path, phase: &Phase<'_>) -> Command {
    let mut cmd = Command::new(BWRAP);
    cmd.args([
        "--unshare-user",
        "--unshare-ipc",
        "--unshare-pid",
        "--unshare-net",
        "--unshare-uts",
        "--unshare-cgroup",
        "--disable-userns",
        "--assert-userns-disabled",
        "--uid",
        INSIDE_ID,
        "--gid",
        INSIDE_ID,
        "--cap-drop",
        "ALL",
        "--as-pid-1",
        "--die-with-parent",
        "--new-session",
        "--hostname",
        "gate-b",
        "--clearenv",
        "--ro-bind",
    ])
    .arg(runtime)
    .args([
        "/usr",
        "--symlink",
        "usr/lib",
        "/lib",
        "--symlink",
        "usr/lib64",
        "/lib64",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--remount-ro",
        "/proc",
        "--dir",
        "/gate-b",
        "--ro-bind",
    ])
    .arg(candidate)
    .arg(CANDIDATE);
    let (worker, entry) = match phase {
        Phase::Build {
            evaluator, worker, ..
        } => {
            cmd.arg("--ro-bind").arg(evaluator).arg(EVALUATOR);
            tmpfs(&mut cmd, "/tmp", "134217728");
            tmpfs(&mut cmd, "/target", "2147483648");
            (worker, BUILD_WORKER)
        }
        Phase::Run { linked, worker } => {
            cmd.arg("--ro-bind").arg(linked.path).arg(LINKED);
            tmpfs(&mut cmd, "/scratch", "134217728");
            (worker, CAPTURE_WORKER)
        }
    };
    cmd.arg("--ro-bind")
        .arg(worker.path)
        .args([
            entry,
            "--remount-ro",
            "/",
            "--chdir",
            "/gate-b",
            "--",
            entry,
        ])
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    restrict_exec(&mut cmd);
    cmd
}

fn tmpfs(cmd: &mut Command, dest: &str, limit: &str) {
    // The mapped non-root worker can write only into these bounded volumes.
    cmd.args(["--size", limit, "--tmpfs", dest, "--chmod", "01777", dest]);
}

fn collect(child: &mut Child, timeout: Duration, limit: usize) -> Result<SettledStreams> {
    let mut streams = [Vec::new(), Vec::new()];
    match observe_bounded(child, timeout, [limit, DIAGNOSTIC_LIMIT], &mut streams) {
        Ok(Terminal::Exited { code: 0 }) if !streams[0].is_empty() => {
            let [stdout, stderr] = streams;
            Ok(SettledStreams { stdout, stderr })
        }
        Ok(_) => refuse("Gate B launcher did not settle with ordinary zero and nonempty output"),
        Err(observation) => {
            // The exact launcher is the only process signaled. The selected
            // bwrap must kill the PID 1 worker on loss of its parent, which
            // tears down the PID namespace. This is failure cleanup only:
            // it does not itself supply evidence of namespace settlement.
            let _ = child.kill();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => return Err(observation.into()),
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    _ => return refuse("Gate B launcher cleanup unknown after failed observation"),
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "gate_b_sandbox/tests.rs"]
mod tests;
