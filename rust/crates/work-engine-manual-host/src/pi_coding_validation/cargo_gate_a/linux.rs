//! Default-unselected Linux Gate A runner. Only the owner-selected Cargo runtime
//! image (a protected, measured `/usr` tree), sealed source and two bounded
//! writable tmpfs mounts are visible. Never fall back to host Cargo.
use super::*;
use std::ffi::CString;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Child;
use std::time::{Duration, Instant};

const BWRAP: &str = "/usr/bin/bwrap";
const LOG_LIMIT: usize = 8 * 1024 * 1024;
const TIME_LIMIT_SECS: u64 = 900;

#[cfg(feature = "direct-runc-experiment")]
#[path = "../gate_b_sandbox.rs"]
mod gate_b_sandbox;

#[cfg(feature = "direct-runc-experiment")]
pub use gate_b_sandbox::effect_entry as hosted_gate_b_effect_entry;

/// Independent runtime input pins, not a caller-supplied command or a result.
/// The runtime directory supplies `/usr/bin/cargo`, the loader/libs, offline
/// dependencies and the rest of the exact toolchain closure as regular files.
/// An incompatible image or unsupported kernel fails closed.
pub struct LinuxCargoRunner {
    runtime: PathBuf,
    runner_sha256: String,
    toolchain_sha256: String,
    #[cfg(test)]
    fixture_runtime_uid: Option<u32>,
    logs: Option<[Vec<u8>; 2]>,
    last_terminal: Option<Terminal>,
    spent: bool,
}

impl LinuxCargoRunner {
    pub fn new(runtime: PathBuf, runner_sha256: String, toolchain_sha256: String) -> Result<Self> {
        sha256_hex(&runner_sha256)?;
        sha256_hex(&toolchain_sha256)?;
        let runner = Self {
            runtime,
            runner_sha256,
            toolchain_sha256,
            #[cfg(test)]
            fixture_runtime_uid: None,
            logs: None,
            last_terminal: None,
            spent: false,
        };
        runner.verify_runtime()?;
        Ok(runner)
    }

    fn verify_runtime(&self) -> Result<()> {
        let executable = Path::new(BWRAP);
        protected(executable, false, 0)?;
        if crate::file_digest_within(executable, None, 16 * 1024 * 1024)? != self.runner_sha256 {
            return refuse("Gate A launcher differs from the pinned bwrap executable");
        }
        let uid = 0;
        #[cfg(test)]
        let uid = self.fixture_runtime_uid.unwrap_or(uid);
        protected(&self.runtime, true, uid)?;
        if !self.runtime.join("bin/cargo").is_file()
            || runtime_digest(&self.runtime, uid)? != self.toolchain_sha256
        {
            return refuse("Gate A runtime closure differs from the measured toolchain");
        }
        Ok(())
    }

    fn command(&self, plan: &CargoGateAPlan) -> Result<Command> {
        if plan.policy.toolchain_sha256 != self.toolchain_sha256
            || !(1..=TIME_LIMIT_SECS).contains(&plan.policy.timeout_seconds)
            || [&plan.source_root, &plan.build_output].iter().any(|path| {
                path.to_str().is_none()
                    || path.components().count() < 3
                    || ["/usr", "/bin", "/lib", "/lib64", "/proc", "/dev", "/tmp"]
                        .iter()
                        .any(|reserved| path.starts_with(reserved))
            })
            || self.runtime.starts_with(&plan.source_root)
            || plan.source_root.starts_with(&self.runtime)
        {
            return refuse("Gate A inputs overlap the sandbox or differ from the pinned policy");
        }
        // In this sandbox, the original absolute output path denotes a fresh
        // namespace-local volume, never a writable bind of a host directory.
        let mut cmd = Command::new(BWRAP);
        cmd.args([
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--assert-userns-disabled",
            "--cap-drop",
            "ALL",
            "--die-with-parent",
            "--new-session",
            "--ro-bind",
        ])
        .arg(&self.runtime)
        .args([
            "/usr",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
            // Git shell-command controls in the sealed test suite require
            // /bin/sh. Bind no host shell or other /bin content.
            "--dir",
            "/bin",
            "--symlink",
            "../usr/bin/sh",
            "/bin/sh",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--remount-ro",
            "/proc",
            "--size",
            "134217728",
            "--tmpfs",
            "/tmp",
            "--ro-bind",
        ])
        .arg(&plan.source_root)
        .arg(&plan.source_root)
        .args(["--size", "2147483648", "--tmpfs"])
        .arg(&plan.build_output)
        .args(["--remount-ro", "/"])
        .arg("--chdir")
        .arg(&plan.source_root)
        .arg("--clearenv");
        for (key, value) in plan.env() {
            cmd.args(["--setenv", &key, &value]);
        }
        cmd.args(["--", "/usr/bin/cargo"])
            .args(&plan.policy.argv[1..])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        restrict_exec(&mut cmd);
        Ok(cmd)
    }

    fn execute(&mut self, plan: &CargoGateAPlan) -> Result<(Terminal, bool)> {
        if std::mem::replace(&mut self.spent, true) {
            return refuse("Gate A runner already spent");
        }
        let uid = unsafe { libc::geteuid() };
        custody_dir(&plan.source_root, uid)?;
        check_topology(&plan.source_root, Some(uid))?;
        if plan.source_root.join(".cargo").exists()
            || plan
                .sealed
                .files
                .keys()
                .any(|p| p.split('/').any(|c| c == ".cargo"))
        {
            return refuse("Gate A does not consume candidate Cargo configuration");
        }
        self.verify_runtime()?;
        let mut command = self.command(plan)?;
        let mut child = command.spawn()?;
        let mut logs = [Vec::new(), Vec::new()];
        let outcome = observe(
            &mut child,
            Duration::from_secs(plan.policy.timeout_seconds),
            &mut logs,
        );
        self.logs = Some(logs);
        match outcome {
            Ok(terminal) => {
                let passed = terminal == (Terminal::Exited { code: 0 });
                Ok((terminal, passed))
            }
            Err(error) => {
                // A timeout, unbounded output or broken observation never
                // becomes success. Stop the sandbox and collect its supervisor.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                if error.kind() == io::ErrorKind::TimedOut {
                    Ok((Terminal::TimedOut, false))
                } else {
                    Err(error.into())
                }
            }
        }
    }
}

impl CargoGateRunner for LinuxCargoRunner {
    fn identity(&self) -> String {
        self.runner_sha256.clone()
    }

    fn run_once(&mut self, plan: &CargoGateAPlan) -> RunObservation {
        self.logs = None;
        let (terminal, source_read_only) = self.execute(plan).unwrap_or_else(|e| {
            (
                Terminal::Unknown {
                    reason: e.to_string(),
                },
                false,
            )
        });
        self.last_terminal = Some(terminal.clone());
        let logs = self.logs.as_ref();
        RunObservation {
            argv: plan.policy.argv.clone(),
            env: plan.env(),
            source_root: plan.source_root.clone(),
            source_read_only,
            build_output: plan.build_output.clone(),
            terminal,
            stdout_sha256: digest(logs.map_or(&[], |l| l[0].as_slice())),
            stderr_sha256: digest(logs.map_or(&[], |l| l[1].as_slice())),
        }
    }
}

/// Run from a keeper's retained frozen-source bundle and independently pinned
/// tree. Materialize only into the Host's own attempt directory. Never mount a
/// Builder checkout or adopt a store left by an interrupted attempt. The
/// caller must bind these pins to this attempt after writer settlement; a
/// bundle by itself is not evidence that settlement occurred.
pub fn run_linux_and_archive(
    attempt: AttemptPins,
    policy: CargoPolicy,
    baseline: (&File, &str),
    frozen: (&File, &str, &str),
    runner: &mut LinuxCargoRunner,
    attempt_dir: &Path,
) -> Result<CheckedGateA> {
    let uid = unsafe { libc::geteuid() };
    custody_dir(attempt_dir, uid)?;
    if attempt_dir.file_name().and_then(|n| n.to_str()) != Some(&attempt.attempt_id) {
        return refuse("Gate A result custody is not exact-attempt bound");
    }
    policy.validate()?;
    let store = GitObjectStore::create_from_baseline_bundle(
        &attempt_dir.join("objects.git"),
        &attempt,
        baseline.0,
        baseline.1,
    )?;
    let source = attempt_dir.join("source");
    store.materialize_frozen_tree(frozen.0, frozen.1, frozen.2, &source)?;
    let output = attempt_dir.join("output");
    fs::DirBuilder::new().mode(0o700).create(&output)?;
    let plan = CargoGateAPlan::new(attempt, policy, &source, &output, &store)?;
    if plan.sealed.tree != frozen.2 {
        return refuse("materialized Gate A inventory differs from the frozen tree");
    }
    archive_run(plan, runner, attempt_dir)
}

#[cfg(feature = "direct-runc-experiment")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostedGateASelection {
    schema: u32,
    policy: CargoPolicy,
    runtime: PathBuf,
    baseline_bundle: PathBuf,
    baseline_bundle_sha256: String,
}

#[cfg(feature = "direct-runc-experiment")]
impl HostedGateASelection {
    fn parse(document: &str, policy_sha256: &str) -> Result<Self> {
        let selected: Self = serde_json::from_str(document)?;
        selected.policy.validate()?;
        sha256_hex(&selected.baseline_bundle_sha256)?;
        if selected.schema != 1
            || selected.policy.digest()? != policy_sha256
            || selected.policy.timeout_seconds > TIME_LIMIT_SECS
            || [&selected.baseline_bundle, &selected.runtime]
                .iter()
                .any(|path| {
                    !path.is_absolute()
                        || *path == Path::new("/")
                        || !path
                            .components()
                            .skip(1)
                            .all(|c| matches!(c, Component::Normal(_)))
                        || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
                })
        {
            return refuse(
                "hosted Gate A document differs from the protected policy or input form",
            );
        }
        Ok(selected)
    }
}

#[cfg(feature = "direct-runc-experiment")]
fn open_hosted_baseline(path: &Path) -> Result<File> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Refused("hosted Gate A baseline ancestry absent".into()))?;
    protected(parent, true, 0)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let m = file.metadata()?;
    if !m.is_file()
        || m.uid() != 0
        || m.mode() & 0o7022 != 0
        || m.nlink() != 1
        || !(1..=64 * 1024 * 1024).contains(&m.len())
    {
        return refuse("hosted Gate A baseline is not a protected bounded regular file");
    }
    Ok(file)
}

/// A11 entry for the owner-selected post-retirement candidate. The caller
/// cannot supply the policy, baseline, runner or attempt. No active workspace,
/// provider credentials, export selection, or second reservation is used.
#[cfg(feature = "direct-runc-experiment")]
pub fn run_hosted_and_archive(
    owner: &slice_campaign::controlled_builder_admission::ControlledSelectionOwner,
) -> Result<CheckedGateA> {
    let (document, policy_sha256) = owner
        .hosted_gate_a_document()
        .map_err(|e| Error::Refused(e.to_string()))?;
    let selected = HostedGateASelection::parse(document, policy_sha256)?;
    if owner.is_a11h_direct_origin()
        && (selected.runtime.as_os_str() != "/var/lib/work-engine/a11h-gate-a/runtime"
            || selected.baseline_bundle.as_os_str() != "/var/lib/work-engine/a11h-gate-a/baseline.bundle")
    {
        return refuse("Gate A inputs cross A11h deployment scope");
    }
    let baseline = open_hosted_baseline(&selected.baseline_bundle)?;
    let mut runner = LinuxCargoRunner::new(
        selected.runtime,
        selected.policy.runner_sha256.clone(),
        selected.policy.toolchain_sha256.clone(),
    )?;
    let (attempt, frozen, projection, attempt_dir) = owner
        .reserve_hosted_gate_a(policy_sha256)
        .map_err(|e| Error::Refused(e.to_string()))?
        .into_parts();
    let plan = prepare_hosted(
        attempt,
        selected.policy,
        (&baseline, &selected.baseline_bundle_sha256),
        (&frozen, &projection),
        &attempt_dir,
    )?;
    archive_run(plan, &mut runner, &attempt_dir)
}

#[cfg(feature = "direct-runc-experiment")]
fn prepare_hosted(
    attempt: AttemptPins,
    policy: CargoPolicy,
    baseline: (&File, &str),
    frozen: (&File, &str),
    attempt_dir: &Path,
) -> Result<CargoGateAPlan> {
    let uid = unsafe { libc::geteuid() };
    custody_dir(attempt_dir, uid)?;
    if attempt_dir.file_name().and_then(|n| n.to_str()) != Some(&attempt.attempt_id) {
        return refuse("hosted Gate A custody is not exact-attempt bound");
    }
    policy.validate()?;
    crate::direct_runc::copy_frozen_for_gate_a(frozen.0, frozen.1, attempt_dir)?;
    let store = GitObjectStore::create_from_baseline_bundle(
        &attempt_dir.join("objects.git"),
        &attempt,
        baseline.0,
        baseline.1,
    )?;
    let output = attempt_dir.join("output");
    fs::DirBuilder::new().mode(0o700).create(&output)?;
    let plan = CargoGateAPlan::new(
        attempt,
        policy,
        &attempt_dir.join("source"),
        &output,
        &store,
    )?;
    if inventory_digest(&plan.sealed.files)? != frozen.1 {
        return refuse("Gate A Git tree differs from the observer's frozen projection");
    }
    Ok(plan)
}

/// Keep exact streams outside the sandbox. The durable intent precedes launch.
/// Any interrupted archive remains evidence of an unresolved run, not a retry.
fn archive_run(
    plan: CargoGateAPlan,
    runner: &mut LinuxCargoRunner,
    attempt_dir: &Path,
) -> Result<CheckedGateA> {
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(attempt_dir)?;
    let write = |name: &str, bytes: &[u8]| write_member(&dir, name, bytes);
    write(
        "gate-a-intent.json",
        &serde_json::to_vec(&json!({
            "attempt": plan.attempt, "tree": plan.sealed.tree, "policy_sha256": plan.policy_sha256,
        }))?,
    )?;
    runner.logs = None;
    runner.last_terminal = None;
    let result = run_and_check(plan, runner);
    let [stdout, stderr] = runner.logs.take().unwrap_or_default();
    write("gate-a-stdout", &stdout)?;
    write("gate-a-stderr", &stderr)?;
    let terminal = match runner.last_terminal.take() {
        Some(Terminal::Exited { code }) => json!({"kind":"exited","code":code}),
        Some(Terminal::Signaled { signal }) => json!({"kind":"signaled","signal":signal}),
        Some(Terminal::TimedOut) => json!({"kind":"timed_out"}),
        Some(Terminal::Unknown { .. }) => json!({"kind":"unknown"}),
        None => json!({"kind":"not_started"}),
    };
    write(
        "gate-a-terminal.json",
        &serde_json::to_vec(&json!({
            "terminal": terminal, "checked_gate_a_sha256": result.as_ref().ok().map(CheckedGateA::digest),
            "stdout_sha256": digest(&stdout), "stderr_sha256": digest(&stderr),
        }))?,
    )?;
    let checked = result?;
    write("gate-a-result.json", checked.record())?;
    Ok(checked)
}

fn write_member(dir: &File, name: &str, bytes: &[u8]) -> Result<()> {
    let name = CString::new(name).map_err(io::Error::other)?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(bytes)?;
    file.sync_all()?;
    dir.sync_all()?;
    Ok(())
}

use std::fs::File;

fn protected(path: &Path, directory: bool, uid: u32) -> Result<()> {
    if !path.is_absolute() || fs::canonicalize(path)? != path {
        return refuse("Gate A runtime path not canonical");
    }
    for (i, p) in path.ancestors().enumerate() {
        let m = fs::symlink_metadata(p)?;
        let kind = if i == 0 && !directory {
            m.is_file() && m.nlink() == 1 && m.mode() & 0o111 != 0
        } else {
            m.is_dir()
        };
        if !kind || (m.uid() != 0 && m.uid() != uid) || m.mode() & 0o7022 != 0 {
            return refuse("Gate A runtime path is not root-owned and protected");
        }
    }
    Ok(())
}

fn custody_dir(path: &Path, uid: u32) -> Result<()> {
    if !path.is_absolute() || fs::canonicalize(path)? != path {
        return refuse("Gate A custody path not canonical");
    }
    for (i, dir) in path.ancestors().enumerate() {
        let m = fs::symlink_metadata(dir)?;
        if !m.is_dir()
            || (m.uid() != uid && m.uid() != 0)
            || m.mode() & 0o022 != 0
            || (i == 0 && (m.uid() != uid || m.mode() & 0o077 != 0))
        {
            return refuse("Gate A custody path is not private and owner anchored");
        }
    }
    Ok(())
}

fn mount_id(path: &Path) -> Result<u64> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let mut stat: libc::statx = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_MNT_ID,
            &mut stat,
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    if stat.stx_mask & libc::STATX_MNT_ID == 0 {
        return refuse("Gate A mount identity unknown");
    }
    Ok(stat.stx_mnt_id)
}

fn check_topology(root: &Path, uid: Option<u32>) -> Result<()> {
    walk_topology(root, uid, |_, _| Ok(()))
}

// Rust compiler/LLVM artifacts can exceed the candidate per-file limit.
// Hash the same file projection incrementally, without loading the whole
// runtime into memory or widening candidate-file limits.
fn runtime_digest(root: &Path, uid: u32) -> Result<String> {
    const RUNTIME_FILE_CAP: u64 = 512 * 1024 * 1024;
    const RUNTIME_TOTAL_CAP: u64 = 4 * 1024 * 1024 * 1024;
    let mut files = BTreeMap::new();
    let mut total = 0u64;
    walk_topology(root, Some(uid), |path, meta| {
        total = total.saturating_add(meta.len());
        if meta.len() > RUNTIME_FILE_CAP || total > RUNTIME_TOTAL_CAP {
            return refuse("Gate A runtime exceeds the measured closure bound");
        }
        let name = path
            .strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(|| Error::Refused("runtime path not UTF-8".into()))?;
        relative_path(name)?;
        let sha = crate::file_digest_within(path, None, RUNTIME_FILE_CAP)?;
        if fs::symlink_metadata(path)?.len() != meta.len() {
            return refuse("runtime member changed while measuring");
        }
        let mode = if meta.mode() & 0o111 != 0 {
            "100755"
        } else {
            "100644"
        };
        files.insert(name.to_owned(), (mode, sha, meta.len()));
        Ok(())
    })?;
    Ok(digest(&serde_json::to_vec(&files)?))
}

fn walk_topology(
    root: &Path,
    uid: Option<u32>,
    mut file: impl FnMut(&Path, &fs::Metadata) -> Result<()>,
) -> Result<()> {
    let mount = mount_id(root)?;
    let mut pending = vec![root.to_path_buf()];
    let mut count = 0;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let m = fs::symlink_metadata(&path)?;
            count += 1;
            if count > MAX_FILES
                || mount_id(&path)? != mount
                || uid.is_some_and(|u| m.uid() != u)
                || m.mode() & 0o7022 != 0
            {
                return refuse("Gate A tree has mutable or unmeasured topology");
            }
            if m.is_dir() {
                pending.push(path);
            } else if !m.is_file() || m.nlink() != 1 {
                return refuse("Gate A tree contains a hard link or special object");
            } else {
                file(&path, &m)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "linux/tests.rs"]
mod tests;

fn restrict_exec(command: &mut Command) {
    // SAFETY: only async-signal-safe syscalls affecting the new child are used.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn observe(child: &mut Child, timeout: Duration, logs: &mut [Vec<u8>; 2]) -> io::Result<Terminal> {
    observe_bounded(child, timeout, [LOG_LIMIT; 2], logs)
}

fn observe_bounded(
    child: &mut Child,
    timeout: Duration,
    limits: [usize; 2],
    logs: &mut [Vec<u8>; 2],
) -> io::Result<Terminal> {
    let mut out = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no Gate A stdout"))?;
    let mut err = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("no Gate A stderr"))?;
    let mut fds = [out.as_raw_fd(), err.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    for p in &fds {
        nonblocking(p.fd)?;
    }
    let mut buf = [0u8; 16384];
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if fds.iter().all(|p| p.fd == -1)
            && let Some(status) = child.try_wait()?
        {
            let terminal = if let Some(code) = status.code() {
                Terminal::Exited { code }
            } else if let Some(signal) = status.signal() {
                Terminal::Signaled { signal }
            } else {
                return Err(io::Error::other("no Gate A terminal status"));
            };
            return Ok(terminal);
        }
        let poll = unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                fds.len() as _,
                remaining.as_millis().clamp(1, 25) as i32,
            )
        };
        if poll < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        for (i, stream) in [&mut out as &mut dyn Read, &mut err]
            .into_iter()
            .enumerate()
        {
            if fds[i].fd < 0 || fds[i].revents == 0 {
                continue;
            }
            match stream.read(&mut buf) {
                Ok(0) => fds[i].fd = -1,
                Ok(n) if n <= limits[i].saturating_sub(logs[i].len()) => {
                    logs[i].extend(&buf[..n]);
                }
                Ok(_) => return Err(io::Error::other("sandbox stream exceeds bound")),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e),
            }
        }
    }
}
