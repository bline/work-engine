//! Sole effect port for the pinned stock CLI. Never accepts an operation,
//! executable, cgroup path or environment from a run request.
use super::archive::{absent, get, save_json};
use super::containment::Frontier;
use super::resources::{Placement, Prepared, fd_path, open, read_limit};
use super::selection::{Selection, group_empty, wall};
use super::{DirectoryIdentity, InitGeneration, OciPlan, invalid, within, zero};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::{
    fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    net::{UnixListener, UnixStream},
    process::CommandExt,
};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(super) enum Op {
    Create,
    Start,
    Delete,
}

/// Fixed stock-runc bundle, state, log and pidfd names for one subject.
#[derive(Clone, Copy)]
pub(super) struct Site<'a> {
    pub(super) allocation: &'a Path,
    pub(super) id: &'a str,
}

impl Site<'_> {
    pub(super) fn arguments(self, op: Op) -> Vec<String> {
        let mut argv = vec![
            "--root".into(),
            self.allocation.join("r").to_string_lossy().into_owned(),
            "--log".into(),
            self.allocation.join("runc.log").to_string_lossy().into_owned(),
            "--log-format".into(),
            "json".into(),
            match op {
                Op::Create => "create",
                Op::Start => "start",
                Op::Delete => "delete",
            }
            .into(),
        ];
        if matches!(op, Op::Create) {
            argv.extend([
                "--bundle".into(),
                self.allocation.join("b").to_string_lossy().into_owned(),
                "--pidfd-socket".into(),
                self.allocation.join("p").to_string_lossy().into_owned(),
                "--pid-file".into(),
                self.allocation.join("init.pid").to_string_lossy().into_owned(),
            ]);
        }
        argv.push(self.id.to_owned());
        argv
    }
}

pub(super) struct CreateEndpoints {
    stdio: (Stdio, Stdio, Stdio),
    relay: Option<super::pipe::RelayReadEnd>,
}

impl From<(Stdio, Stdio, Stdio)> for CreateEndpoints {
    fn from(stdio: (Stdio, Stdio, Stdio)) -> Self {
        Self { stdio, relay: None }
    }
}

impl CreateEndpoints {
    pub(super) fn with_relay(mut self, relay: super::pipe::RelayReadEnd) -> Self {
        self.relay = Some(relay);
        self
    }
}

pub(super) struct Cli {
    child: Option<Child>,
}

impl Cli {
    pub(super) fn new() -> Self {
        Self { child: None }
    }

    pub(super) fn spawn(
        &mut self,
        op: Op,
        group: &File,
        plan: &OciPlan,
        prepared: &Prepared,
        endpoints: Option<CreateEndpoints>,
        budget: (Instant, impl FnOnce() -> io::Result<()>),
    ) -> io::Result<()> {
        let site = plan.runtime_site();
        let require_create_window = || plan.require_create_window(wall()?).map(|_| ());
        self.spawn_site(op, group, site, prepared, endpoints, budget,
            plan.is_hosted(), require_create_window)
    }

    pub(super) fn spawn_workspace_tool(
        &mut self,
        op: Op,
        group: &File,
        scope: &super::oci::workspace_tool::Scope,
        prepared: &Prepared,
        endpoints: Option<(Stdio, Stdio, Stdio)>,
        budget: (Instant, impl FnOnce() -> io::Result<()>),
    ) -> io::Result<()> {
        let check_window = || {
            if wall()? >= scope.deadline_ms() {
                return Err(invalid("workspace tool effect deadline closed"));
            }
            Ok(())
        };
        let (deadline, recheck_effect_gate) = budget;
        let gate = || {
            recheck_effect_gate()?;
            // Delete is disposal only. It is governed by a separate cleanup
            // deadline/authority, not the deadline for new writer effects.
            if !matches!(op, Op::Delete) { check_window()?; }
            Ok(())
        };
        self.spawn_site(op, group, scope.site(), prepared, endpoints.map(Into::into),
            (deadline, gate), false, check_window)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_site(
        &mut self,
        op: Op,
        group: &File,
        site: Site<'_>,
        prepared: &Prepared,
        endpoints: Option<CreateEndpoints>,
        budget: (Instant, impl FnOnce() -> io::Result<()>),
        hosted_relay: bool,
        require_create_window: impl Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        if self.child.is_some() || endpoints.is_some() != matches!(op, Op::Create) {
            return Err(invalid("overlapping or crossed runtime CLI operation"));
        }
        if !group_empty(group)? {
            return Err(invalid("private runtime CLI cgroup was not empty"));
        }
        let join = control(group, "cgroup.procs")?;
        let (deadline, recheck_effect_gate) = budget;
        prepared.closure.recheck_until(deadline)?;
        let endpoints = endpoints.unwrap_or_else(||
            (Stdio::null(), Stdio::null(), Stdio::null()).into());
        if endpoints.relay.is_some() != (matches!(op, Op::Create) && hosted_relay) {
            return Err(invalid("Create relay does not match the closed payload"));
        }
        // The target FD3 is deliberately replaced in the child. Keep the
        // exec path stable even if the world's original fd 3 was this memfd.
        let runtime = if endpoints.relay.is_some() {
            let fd = unsafe { libc::fcntl(prepared.runtime.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 4) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Some(unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) })
        } else {
            None
        };
        if matches!(op, Op::Create) { require_create_window()?; }
        let mut argv = site.arguments(op);
        if endpoints.relay.is_some() {
            let id = argv.pop().ok_or_else(|| invalid("missing Create identity"))?;
            argv.extend(["--preserve-fds".into(), "1".into(), id]);
        }
        let mut cmd = Command::new(fd_path(runtime.as_ref().unwrap_or(&prepared.runtime)));
        let CreateEndpoints { stdio: (input, output, error), relay } = endpoints;
        cmd.args(argv)
            .env_clear()
            .current_dir("/")
            .stdin(input)
            .stdout(output)
            .stderr(error);
        // Move the CLI and any pre-cgroup helpers out of the supervisor's own
        // leaf *before* exec. This exact separate leaf is empty/killable even
        // when a CLI loses its reply before the OCI init was bound.
        unsafe {
            cmd.pre_exec(move || {
                super::launch::cloexec_non_stdio()?;
                if libc::write(join.as_raw_fd(), b"0".as_ptr().cast(), 1) != 1 {
                    return Err(io::Error::last_os_error());
                }
                if let Some(reader) = &relay {
                    reader.install_in_create_child()?;
                }
                Ok(())
            });
        }
        recheck_effect_gate()?;
        if matches!(op, Op::Create) {
            // Recheck eligibility after the helper and final placement/clock
            // gate, not at Python dispatch or before a potentially slow probe.
            require_create_window()?;
        }
        self.child = Some(cmd.spawn()?);
        Ok(())
    }

    pub(super) fn pid(&self) -> io::Result<u32> {
        self.child
            .as_ref()
            .map(Child::id)
            .ok_or_else(|| invalid("no exact in-flight CLI"))
    }

    pub(super) fn wait(
        &mut self,
        deadline: Instant,
        mut gate: impl FnMut() -> io::Result<()>,
    ) -> io::Result<ExitStatus> {
        loop {
            within(deadline)?;
            gate()?;
            let child = self
                .child
                .as_mut()
                .ok_or_else(|| invalid("no exact CLI to reap"))?;
            if let Some(status) = child.try_wait()? {
                self.child = None;
                return Ok(status);
            }
            tick();
        }
    }

    pub(super) fn cutoff(
        &mut self,
        group: &File,
        deadline: Instant,
        settled: impl FnOnce(ExitStatus),
    ) -> io::Result<()> {
        if !group_empty(group)? {
            control(group, "cgroup.kill")?.write_all(b"1")?;
        }
        if let Some(child) = self.child.as_mut() {
            // No numeric PID lookup. In this port the original CLI Child
            // has not been reaped anywhere else; the CLI group kill above
            // also catches exact helpers that were still pre-containment.
            child.kill()?;
            settled(self.wait(deadline, || Ok(()))?);
        }
        while !group_empty(group)? {
            within(deadline)?;
            tick();
        }
        Ok(())
    }
}

pub(super) fn control(dir: &File, name: &str) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(fd_path(dir).join(name))
}

pub(super) fn tick() {
    std::thread::sleep(Duration::from_millis(4));
}

fn ready<F: AsRawFd>(
    fd: &F,
    deadline: Instant,
    mut gate: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    loop {
        within(deadline)?;
        gate()?;
        let mut poll = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let n = unsafe { libc::poll(&raw mut poll, 1, 10) };
        if n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(io::Error::last_os_error());
        }
        if n > 0 {
            if poll.revents & libc::POLLIN != 0 {
                return Ok(());
            }
            return Err(invalid("stock pidfd channel stopped before read"));
        }
    }
}

/// Read exactly one arrival before any `try_wait` can reap the Create peer.
/// After this call the listener is never used again and cannot grant a retry.
pub(super) fn accept_pidfd(
    listener: UnixListener,
    cli: &Cli,
    deadline: Instant,
    mut gate: impl FnMut() -> io::Result<()>,
) -> io::Result<std::os::fd::OwnedFd> {
    ready(&listener, deadline, &mut gate)?;
    let (stream, _): (UnixStream, _) = listener.accept()?;
    drop(listener);
    ready(&stream, deadline, &mut gate)?;
    super::receive_standard_pidfd(stream, cli.pid()?, unsafe { libc::geteuid() }, unsafe {
        libc::getegid()
    })
}

pub(super) fn read_init(plan: &OciPlan) -> io::Result<InitGeneration> {
    read_site_init(plan.runtime_site())
}

pub(super) fn read_site_init(site: Site<'_>) -> io::Result<InitGeneration> {
    let f = open(&site.allocation.join("init.pid"), false)?;
    let m = f.metadata()?;
    if !m.is_file() || m.uid() != 0 || m.nlink() != 1 || m.mode() & 0o7022 != 0 {
        return Err(invalid("stock pidfile is not protected"));
    }
    let raw = read_limit(f, 24)?;
    let raw = std::str::from_utf8(&raw).map_err(invalid)?;
    let raw = raw.strip_suffix('\n').unwrap_or(raw);
    let pid: u32 = raw.parse().map_err(invalid)?;
    if raw != pid.to_string() {
        return Err(invalid("noncanonical stock PID file"));
    }
    InitGeneration::observe(site.id, pid)
}

pub(super) fn state_guard(
    site: Site<'_>,
    frontier: &Frontier,
    init: Option<&InitGeneration>,
) -> io::Result<bool> {
    let root = super::resources::protected(&site.allocation.join("r"), 0o700)?;
    let mut inventory = fs::read_dir(fd_path(&root))?;
    let Some(exact) = inventory.next().transpose()? else {
        return Ok(false);
    };
    if exact.file_name() != site.id
        || !exact.file_type()?.is_dir()
        || inventory.next().is_some()
    {
        return Err(invalid("unexpected runtime state inventory; refuse delete"));
    }
    let state_dir =
        super::resources::protected(&site.allocation.join("r").join(site.id), 0o700)?;
    let state = open(&fd_path(&state_dir).join("state.json"), false)?;
    let m = state.metadata()?;
    if !m.is_file() || m.uid() != 0 || m.nlink() != 1 || m.mode() & 0o7022 != 0 {
        return Err(invalid("unprotected stock state"));
    }
    let doc: Value = serde_json::from_slice(&read_limit(state, 512 * 1024)?)?;
    let config = &doc["config"];
    if doc["id"] != site.id
        || doc["cgroup_paths"] != json!({"":frontier.path})
        || doc["rootless"] == true
        || !doc["intel_rdt_path"].as_str().unwrap_or("").is_empty()
        || !doc["intel_rdt_mon_path"].as_str().unwrap_or("").is_empty()
        || config["rootfs"] != json!(site.allocation.join("b/rootfs"))
        || !config["hooks"].as_object().is_none_or(|h| h.is_empty())
        || !config["intel_rdt"].is_null()
        || init.is_some_and(|g| {
            doc["init_process_pid"] != g.pid || doc["init_process_start"] != g.start_ticks
        })
    {
        return Err(invalid(
            "stock state scope does not select exact cleanup frontier",
        ));
    }
    Ok(true)
}

pub(super) enum DisposalScope<'a> {
    Governed {
        selection: &'a Selection,
        placement: &'a Placement,
    },
    Diagnostic {
        custody: &'a super::diagnostic::custody::Custody,
        supervisor: &'a InitGeneration,
    },
}

pub(super) struct Disposal<'a> {
    pub scope: DisposalScope<'a>,
    pub plan: &'a OciPlan,
    pub deadline: Instant,
}

impl Disposal<'_> {
    pub(super) fn gate(&self, dir: &File) -> io::Result<()> {
        match &self.scope {
            DisposalScope::Governed {
                selection,
                placement,
            } if !self.plan.is_diagnostic() => {
                selection.cleanup_clock(self.deadline)?;
                selection.cleanup(self.plan, dir)?;
                placement.survivor()
            }
            DisposalScope::Diagnostic {
                custody,
                supervisor,
            } if std::ptr::eq(&custody.plan, self.plan) => {
                custody.cleanup(supervisor, dir, self.deadline)
            }
            _ => Err(invalid("cleanup scope crossed the runtime plan")),
        }
    }

    fn cli(&self) -> io::Result<File> {
        match &self.scope {
            DisposalScope::Governed { selection, .. } => selection.cli(),
            DisposalScope::Diagnostic { custody, .. } => custody.cli(),
        }
    }

    fn cli_path(&self) -> std::path::PathBuf {
        match &self.scope {
            DisposalScope::Governed { selection, .. } => selection.placement.cli_cgroup.clone(),
            DisposalScope::Diagnostic { custody, .. } => custody.cli_path(),
        }
    }

    fn pins(&self) -> (&super::ResourcePins, &DirectoryIdentity) {
        match &self.scope {
            DisposalScope::Governed { selection, .. } => {
                (&selection.resources, &selection.unmounted_root)
            }
            DisposalScope::Diagnostic { custody, .. } => {
                (custody.resources(), custody.unmounted_root())
            }
        }
    }

    pub(super) fn cutoff(
        &self,
        cli: &mut Cli,
        frontier: &mut Frontier,
        dir: &File,
    ) -> io::Result<()> {
        self.cutoff_with_cli_settlement(cli, frontier, dir, |_| ())
    }

    // The diagnostic owner may account for an already received transfer
    // once exact CLI settlement is observed, before workload cutoff.
    // This notification is not the normal command result or an effect grant.
    pub(super) fn cutoff_with_cli_settlement(
        &self,
        cli: &mut Cli,
        frontier: &mut Frontier,
        dir: &File,
        settled: impl FnOnce(ExitStatus),
    ) -> io::Result<()> {
        self.gate(dir)?;
        let group = self.cli()?;
        cli.cutoff(&group, self.deadline, settled)?;
        self.gate(dir)?;
        if !frontier.is_absent()? {
            if !frontier.empty()? {
                frontier.kill_marked_leaf()?;
            }
            while !frontier.empty()? {
                self.gate(dir)?;
                tick();
            }
        }
        Ok(())
    }

    pub(super) fn finish(
        &self,
        cli: &mut Cli,
        frontier: &mut Frontier,
        prepared: Prepared,
        init: Option<&InitGeneration>,
    ) -> io::Result<()> {
        let dir = prepared.dir.try_clone()?;
        self.gate(&dir)?;
        if !group_empty(&self.cli()?)? || (!frontier.is_absent()? && !frontier.empty()?) {
            return Err(invalid("resources still live before disposal"));
        }
        // Before disturbing stock state or removing any named resource, bind
        // the exact still-visible root, output, backing and runtime custody.
        prepared.recheck(self.plan)?;
        if state_guard(self.plan.runtime_site(), frontier, init)? {
            self.gate(&dir)?;
            let deletion = cli
                .spawn(
                    Op::Delete,
                    &self.cli()?,
                    self.plan,
                    &prepared,
                    None,
                    (self.deadline, || self.gate(&dir)),
                )
                .and_then(|()| cli.wait(self.deadline, || self.gate(&dir)));
            match deletion {
                Ok(status) if status.success() => (),
                unsuccessful => {
                    // Never replay Delete. Before returning a partial result,
                    // make one separately authorized cutoff of the exact CLI
                    // leaf if the disposal lease still permits it.
                    let cutoff = self.cutoff(cli, frontier, &dir);
                    return Err(invalid(format!(
                        "exact non-force runc delete unconfirmed: {unsuccessful:?}; cutoff: {cutoff:?}"
                    )));
                }
            }
        }
        if !frontier.is_absent()? {
            // Empty, exact and no stock state remains. An interrupted Create
            // can leave just this named leaf. Never delete parent/descendants.
            if state_guard(self.plan.runtime_site(), frontier, init)? || !frontier.empty()? {
                return Err(invalid("live state after attempted disposal"));
            }
            self.gate(&dir)?;
            fs::remove_dir(&frontier.path)?;
        }
        let group = self.cli()?;
        if !frontier.is_absent()?
            || !group_empty(&group)?
            || state_guard(self.plan.runtime_site(), frontier, init)?
        {
            return Err(invalid("runtime/workload/CLI did not become empty"));
        }
        self.gate(&dir)?;
        fs::remove_dir(self.cli_path())?;
        let a = self.plan.allocation();
        fs::remove_dir(a.join("r"))?;
        if !absent(&dir, "p")? {
            let s = fs::symlink_metadata(a.join("p"))?;
            if !s.file_type().is_socket() || s.uid() != 0 {
                return Err(invalid("protected pidfd listener replaced"));
            }
            fs::remove_file(a.join("p"))?;
        }
        if !absent(&dir, "init.pid")? {
            let p = open(&a.join("init.pid"), false)?.metadata()?;
            if !p.is_file() || p.nlink() != 1 || p.uid() != 0 {
                return Err(invalid("protected pidfile replaced"));
            }
            fs::remove_file(a.join("init.pid"))?;
        }
        let (resources, unmounted) = self.pins();
        if DirectoryIdentity::observe(&prepared.output)? != resources.output {
            return Err(invalid("output lease identity changed before revocation"));
        }
        let output = prepared.output.try_clone()?;
        self.gate(&dir)?;
        super::preflight_trace::timing("cleanup.mount-release", || {
            prepared.finish_mount_release(self.plan)
        })?;
        super::archive::expected_unmounted(self.plan, unmounted)?;
        super::resources::check_loop_inactive(self.plan, resources)?;
        self.gate(&dir)?;
        zero(unsafe { libc::fchown(output.as_raw_fd(), 0, 0) })?;
        super::preflight_trace::timing("cleanup.output-sync", || output.sync_all())?;
        let bundle = super::resources::protected(&a.join("b"), 0o700)?;
        if get(&bundle, "config.json")? != self.plan.config().0 {
            return Err(invalid("closed OCI config changed before removal"));
        }
        self.gate(&dir)?;
        fs::remove_file(a.join("b/config.json"))?;
        super::preflight_trace::timing("cleanup.bundle-and-directory-sync", || {
            bundle.sync_all()?;
            dir.sync_all()
        })
    }
}

pub(super) fn summarize_abort(
    dir: &File,
    error: &io::Error,
    disposal: &io::Result<()>,
) -> io::Result<String> {
    save_json(
        dir,
        "cleanup-abort.json",
        &json!({"classification":"committed-unresolved/not-natural",
        "reason":error.to_string(),"cleanupEffectConfirmed":disposal.is_ok(),
        "cleanupError":disposal.as_ref().err().map(ToString::to_string)}),
    )
}
