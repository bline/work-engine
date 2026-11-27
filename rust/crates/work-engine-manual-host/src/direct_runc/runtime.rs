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
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(super) enum Op {
    Create,
    Start,
    Delete,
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
        selected: &Selection,
        plan: &OciPlan,
        prepared: &Prepared,
        endpoints: Option<(Stdio, Stdio, Stdio)>,
    ) -> io::Result<()> {
        if self.child.is_some() || endpoints.is_some() != matches!(op, Op::Create) {
            return Err(invalid("overlapping or crossed runtime CLI operation"));
        }
        let group = selected.cli()?;
        if !group_empty(&group)? {
            return Err(invalid("private runtime CLI cgroup was not empty"));
        }
        let join = control(&group, "cgroup.procs")?;
        let argv = match op {
            Op::Create => plan.create_arguments(wall()?)?,
            Op::Start => plan.command_arguments("start"),
            Op::Delete => plan.command_arguments("delete"),
        };
        prepared.closure.recheck()?;
        let mut cmd = Command::new(fd_path(&prepared.runtime));
        let (input, output, error) =
            endpoints.unwrap_or_else(|| (Stdio::null(), Stdio::null(), Stdio::null()));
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
                if libc::write(join.as_raw_fd(), b"0".as_ptr().cast(), 1) != 1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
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

    pub(super) fn cutoff(&mut self, group: &File, deadline: Instant) -> io::Result<()> {
        if !group_empty(group)? {
            control(group, "cgroup.kill")?.write_all(b"1")?;
        }
        if let Some(child) = self.child.as_mut() {
            // No numeric PID lookup. In this port the original CLI Child
            // has not been reaped anywhere else; the CLI group kill above
            // also catches exact helpers that were still pre-containment.
            child.kill()?;
            let _ = self.wait(deadline, || Ok(()))?;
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
    let f = open(&plan.allocation().join("init.pid"), false)?;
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
    InitGeneration::observe(plan.attempt_id(), pid)
}

fn state_guard(
    plan: &OciPlan,
    frontier: &Frontier,
    init: Option<&InitGeneration>,
) -> io::Result<bool> {
    let root = super::resources::protected(&plan.allocation().join("r"), 0o700)?;
    let mut inventory = fs::read_dir(fd_path(&root))?;
    let Some(exact) = inventory.next().transpose()? else {
        return Ok(false);
    };
    if exact.file_name() != plan.attempt_id()
        || !exact.file_type()?.is_dir()
        || inventory.next().is_some()
    {
        return Err(invalid("unexpected runtime state inventory; refuse delete"));
    }
    let state_dir =
        super::resources::protected(&plan.allocation().join("r").join(plan.attempt_id()), 0o700)?;
    let state = open(&fd_path(&state_dir).join("state.json"), false)?;
    let m = state.metadata()?;
    if !m.is_file() || m.uid() != 0 || m.nlink() != 1 || m.mode() & 0o7022 != 0 {
        return Err(invalid("unprotected stock state"));
    }
    let doc: Value = serde_json::from_slice(&read_limit(state, 512 * 1024)?)?;
    let config = &doc["config"];
    if doc["id"] != plan.attempt_id()
        || doc["cgroup_paths"] != json!({"":frontier.path})
        || doc["rootless"] == true
        || !doc["intel_rdt_path"].as_str().unwrap_or("").is_empty()
        || !doc["intel_rdt_mon_path"].as_str().unwrap_or("").is_empty()
        || config["rootfs"] != json!(plan.allocation().join("b/rootfs"))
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

pub(super) struct Disposal<'a> {
    pub selection: &'a Selection,
    pub plan: &'a OciPlan,
    pub placement: &'a Placement,
    pub deadline: Instant,
}

impl Disposal<'_> {
    fn gate(&self, dir: &File) -> io::Result<()> {
        self.selection.cleanup_clock(self.deadline)?;
        self.selection.cleanup(self.plan, dir)?;
        self.placement.survivor()
    }

    pub(super) fn cutoff(
        &self,
        cli: &mut Cli,
        frontier: &mut Frontier,
        dir: &File,
    ) -> io::Result<()> {
        self.gate(dir)?;
        let group = self.selection.cli()?;
        cli.cutoff(&group, self.deadline)?;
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
        if !group_empty(&self.selection.cli()?)? || (!frontier.is_absent()? && !frontier.empty()?) {
            return Err(invalid("resources still live before disposal"));
        }
        // Before disturbing stock state or removing any named resource, bind
        // the exact still-visible root, output, backing and runtime custody.
        prepared.recheck(self.plan)?;
        if state_guard(self.plan, frontier, init)? {
            self.gate(&dir)?;
            let deletion = cli
                .spawn(Op::Delete, self.selection, self.plan, &prepared, None)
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
            if state_guard(self.plan, frontier, init)? || !frontier.empty()? {
                return Err(invalid("live state after attempted disposal"));
            }
            self.gate(&dir)?;
            fs::remove_dir(&frontier.path)?;
        }
        let group = self.selection.cli()?;
        if !frontier.is_absent()?
            || !group_empty(&group)?
            || state_guard(self.plan, frontier, init)?
        {
            return Err(invalid("runtime/workload/CLI did not become empty"));
        }
        self.gate(&dir)?;
        fs::remove_dir(&self.selection.placement.cli_cgroup)?;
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
        if DirectoryIdentity::observe(&prepared.output)? != self.selection.resources.output {
            return Err(invalid("output lease identity changed before revocation"));
        }
        let output = prepared.output.try_clone()?;
        self.gate(&dir)?;
        prepared.finish_mount_release(self.plan)?;
        super::archive::expected_unmounted(self.plan, &self.selection.unmounted_root)?;
        super::resources::check_loop_inactive(self.plan, &self.selection.resources)?;
        self.gate(&dir)?;
        zero(unsafe { libc::fchown(output.as_raw_fd(), 0, 0) })?;
        output.sync_all()?;
        let bundle = super::resources::protected(&a.join("b"), 0o700)?;
        if get(&bundle, "config.json")? != self.plan.config().0 {
            return Err(invalid("closed OCI config changed before removal"));
        }
        self.gate(&dir)?;
        fs::remove_file(a.join("b/config.json"))?;
        bundle.sync_all()?;
        dir.sync_all()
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
