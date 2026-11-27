use super::archive::{self, absent, save, save_json};
use super::containment::Frontier;
use super::observe::{StdioIdentity, stdio};
use super::observer::{self, Client, Reply, Request};
use super::prepare;
use super::receiver::Frame;
use super::resources::{Placement, Prepared, is_sha, membership};
use super::runtime::{self, Cli, Disposal, Op};
use super::selection::{MAX_RUN_MS, Selection, group_empty, launch_clock, until_wall, wall};
use super::{
    AttemptWaitOwner, ExitCause, InitGeneration, InputPipe, OciPlan, OutputPipe, invalid, within,
    zero,
};
use serde_json::json;
use slice_campaign::controlled_builder_admission::direct_runc::{
    self as campaign, Execution, Owner,
};
use slice_campaign_identity::ControlledAttemptKey;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::net::UnixListener;
use std::process::Stdio;
use std::time::{Duration, Instant};

/// Fixed private operational entry. No environment or request can enable it;
/// `run` needs the protected selection, exact currently live Campaign and
/// admin grant. There is no fallback to a Docker/Server or production path.
/// No arguments is always a refusal and does not open either owner.
pub fn entry(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let args: Vec<_> = args.take(4).collect();
    match args.as_slice() {
        [verb] if verb == "__observe-on-private-channel" => observer::run(),
        [verb, path, hash] if verb == "prepare-host" => prepare::prepare(
            std::path::Path::new(path),
            hash.to_str()
                .ok_or_else(|| invalid("not a request digest"))?,
        ),
        [verb, attempt, hash] if verb == "__prepare-custody" => prepare::keeper(
            attempt
                .to_str()
                .ok_or_else(|| invalid("not an attempt identity"))?,
            hash.to_str()
                .ok_or_else(|| invalid("not a custody intent digest"))?,
        ),
        [verb] if verb == "prepare-campaign" => {
            let fresh = campaign::prepare_campaign().map_err(invalid)?;
            println!(
                "{}",
                serde_json::to_string(
                    &json!({"reference":fresh.reference(),"receipt":fresh.receipt()})
                )?
            );
            Ok(())
        }
        [verb, root, approval] if verb == "coordinates" => {
            let (id, op) = campaign::coordinates(
                root.to_str().ok_or_else(|| invalid("invalid root id"))?,
                approval
                    .to_str()
                    .ok_or_else(|| invalid("invalid approval id"))?,
            )
            .map_err(invalid)?;
            println!(
                "{}",
                json!({"attempt_id":id,"operation_id":op,"task_sha256":crate::digest(super::receiver::PROMPT.as_bytes()),"task_byte_bound":super::receiver::PROMPT.len()})
            );
            Ok(())
        }
        [verb] if verb == "readback" => {
            let (revoked, history, progress) = campaign::readback().map_err(invalid)?;
            println!("administrative_revocation_present={revoked}\n{history:?}\n{progress:?}");
            Ok(())
        }
        [verb] if verb == "revoke" => campaign::revoke().map_err(invalid),
        [verb] if verb == "run" => run(),
        _ => Err(invalid(
            "disabled by default; no recognized explicit direct-runc experiment operation",
        )),
    }
}

fn host_boundary() -> io::Result<()> {
    if !cfg!(target_arch = "x86_64")
        || unsafe { libc::geteuid() } != 0
        || unsafe { libc::getegid() } != 0
        || unsafe { libc::getsid(0) } != std::process::id() as i32
    {
        return Err(invalid(
            "run requires the protected x86_64 root session owner",
        ));
    }
    // Fresh dedicated helper, no unintended caller file descriptors passed
    // to runtime, runc init or observer. The observation channel passes only
    // its protected socket and known stdout/stderr read ends explicitly.
    zero(unsafe { libc::syscall(libc::SYS_close_range, 3_u32, u32::MAX, 4_u32) } as i32)?;
    unsafe { libc::umask(0o077) };
    Ok(())
}

fn run() -> io::Result<()> {
    host_boundary()?;
    prepare::runtime_host_context()?;
    let owner = Owner::open().map_err(invalid)?;
    let key = owner.selected_attempt().map_err(invalid)?;
    if owner.history().map_err(invalid)?.0
        != slice_campaign::controlled_builder_admission::AttemptHistory::Absent
    {
        return Err(invalid(
            "attempt already committed/revoked; reconcile without repeat",
        ));
    }
    let (selected, plan) = Selection::parse(owner.host_document(), &key)?;
    let launcher_sha = selected.check_preparation(&key)?;
    prepare::verify_launcher(&launcher_sha, plan.principal())?;
    let start = wall()?;
    let deadline_ms = selected.schedule().launch_deadline(start)?;
    let deadline = until_wall(deadline_ms, MAX_RUN_MS)?;
    selected.placement.join(&key.attempt_id)?;
    let placement = Placement::enter(selected.placement.clone(), &key.attempt_id)?;
    if !group_empty(&selected.cli()?)? {
        return Err(invalid("selected CLI cgroup is not a fresh exact leaf"));
    }
    let frontier = Frontier::arm(&key.attempt_id, &selected.placement.workload_parent)?;
    let prepared = Prepared::open(&plan, &selected.resources)?;
    selected.cleanup(&plan, &prepared.dir)?;
    fresh(&prepared)?;
    protect_stdio(&prepared.dir)?;
    let mut input = InputPipe::new()?;
    let (out, stdout) = OutputPipe::new()?;
    let (err, stderr) = OutputPipe::new()?;
    let pipes = StdioIdentity {
        input: input.identity_for_observer(),
        stdout: out.identity()?,
        stderr: err.identity()?,
    };
    let mut observer = Client::spawn(out, err)?;
    let preflight = (|| {
        let reply = observer.ask(
            Request::Arm {
                supervisor: placement.supervisor.clone(),
                attempt: key.clone(),
                deadline_ms,
            },
            deadline,
        )?;
        let Reply::Armed { observer: readback } = reply else {
            return Err(invalid("protected observer unavailable"));
        };
        if readback.pid != observer.pid()
            || InitGeneration::observe(&key.attempt_id, observer.pid())? != readback
            || membership(observer.pid())? != selected.placement.supervisor_cgroup
        {
            return Err(invalid("independent observer placement crossed"));
        }
        placement.gate()?;
        launch_clock(deadline_ms, deadline)
    })();
    if let Err(error) = preflight {
        observer.join(Instant::now() + Duration::from_secs(2), true)?;
        return Err(error);
    }
    let endpoints = (input.take_create_stdin()?, stdout, stderr);
    let waiter = AttemptWaitOwner::enter(key.clone(), prepared.dir.try_clone()?)?;
    owner
        .execute(&key, |execution| {
            let attempt = Attempt {
                execution,
                selected: &selected,
                plan: &plan,
                key: &key,
                placement: &placement,
                prepared: Some(prepared),
                input: Some(input),
                endpoints: Some(endpoints),
                observer,
                waiter,
                frontier,
                cli: Cli::new(),
                init: None,
                pipes,
                deadline,
                deadline_ms,
                resources_armed: false,
            };
            attempt.transact()
        })
        .map_err(invalid)?
}

fn protect_stdio(allocation: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = super::resources::fd_path(allocation);
    let stdout = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dir.join("supervisor.stdout"))?;
    let stderr = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dir.join("supervisor.stderr"))?;
    let stdin = File::open("/dev/null")?;
    allocation.sync_all()?;
    for (fd, n) in [(&stdin, 0), (&stdout, 1), (&stderr, 2)] {
        if unsafe { libc::dup2(fd.as_raw_fd(), n) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn fresh(prepared: &Prepared) -> io::Result<()> {
    for forbidden in [
        "r",
        "p",
        "supervisor.stdout",
        "supervisor.stderr",
        "init.pid",
        "create-dispatch.json",
        "applied-created.json",
        "applied-ready.json",
        "release-mark.json",
        "release-written.json",
        "exit.json",
        "reap.json",
        "direct-retirement.json",
        "cleanup-abort.json",
        "wait-owner.json",
    ] {
        if !absent(&prepared.dir, forbidden)? {
            return Err(invalid(format!(
                "experiment allocation already has {forbidden}"
            )));
        }
    }
    if !absent(&prepared.bundle, "config.json")? {
        return Err(invalid("arbitrary OCI config not accepted"));
    }
    Ok(())
}

struct Attempt<'a> {
    execution: Execution<'a>,
    selected: &'a Selection,
    plan: &'a OciPlan,
    key: &'a ControlledAttemptKey,
    placement: &'a Placement,
    prepared: Option<Prepared>,
    input: Option<InputPipe>,
    endpoints: Option<(Stdio, Stdio, Stdio)>,
    observer: Client,
    waiter: AttemptWaitOwner,
    frontier: Frontier,
    cli: Cli,
    init: Option<InitGeneration>,
    pipes: StdioIdentity,
    deadline: Instant,
    deadline_ms: u64,
    resources_armed: bool,
}

fn gate(placement: &Placement, until_ms: u64, until: Instant) -> io::Result<()> {
    launch_clock(until_ms, until)?;
    placement.gate()?;
    launch_clock(until_ms, until)
}

impl Attempt<'_> {
    fn transact(mut self) -> io::Result<()> {
        let archive = self
            .prepared
            .as_ref()
            .ok_or_else(|| invalid("prepared resources absent"))?
            .dir
            .try_clone()?;
        let result = self.run_transaction(&archive);
        if let Err(reason) = result {
            // No runtime replay, retry, reader repair or generation lookup.
            // Once anything is uncertain the only possible effects are from
            // the independently selected disposal grant, not Campaign release.
            self.input.take();
            self.endpoints.take();
            let observer = self
                .observer
                .join(Instant::now() + Duration::from_millis(300), false)
                .or_else(|_| {
                    self.observer
                        .join(Instant::now() + Duration::from_secs(2), true)
                });
            let disposed = if self.resources_armed && self.prepared.is_some() {
                // Cut off exact live resources even if the observer failed.
                // Only attempt mount disposal after observer fd custody ended.
                self.abort(observer)
            } else {
                Err(invalid(
                    "no intact armed resource custody; preserve for exact reconciliation; no Delete retry",
                ))
            };
            runtime::summarize_abort(&archive, &reason, &disposed)?;
            return Err(invalid(format!(
                "committed/unresolved, no natural settlement: {reason}; cleanup: {disposed:?}"
            )));
        }
        Ok(())
    }

    fn run_transaction(&mut self, archive: &File) -> io::Result<()> {
        gate(self.placement, self.deadline_ms, self.deadline)?;
        self.execution.spend().map_err(invalid)?;
        let cfg = self.plan.config().0;
        let prepared = self
            .prepared
            .as_ref()
            .ok_or_else(|| invalid("no prepared root"))?;
        let config_digest = save(&prepared.bundle, "config.json", cfg)?;
        save(archive, "config.selected.json", cfg)?;
        fs::create_dir(self.plan.allocation().join("r"))?;
        let listener = UnixListener::bind(self.plan.allocation().join("p"))?;
        listener.set_nonblocking(true)?;
        archive.sync_all()?;
        self.resources_armed = true;
        let until = self.deadline;
        let until_ms = self.deadline_ms;
        let placement = self.placement;
        let check = || gate(placement, until_ms, until);
        let (create_mark, dispatched) = self.execution.create(&config_digest, |mark| {
            prepared.recheck(self.plan)?;
            if !self.frontier.is_absent()? { return Err(invalid("fresh workload cgroup appeared before actual Create")); }
            save_json(archive,"create-dispatch.json",&json!({"attemptId":self.key.attempt_id,"stepSha256":mark,
                "configSha256":config_digest,"runtimeSha256":self.selected.resources.runc_executable_sha256}))?;
            let endpoints = self.endpoints.take().ok_or_else(||invalid("Create descriptors already spent"))?;
            check()?;
            self.cli.spawn(Op::Create, self.selected,self.plan,prepared,Some(endpoints))
        }).map_err(invalid)?;
        dispatched?;
        let pidfd = runtime::accept_pidfd(listener, &self.cli, until, check)?;
        if !self.cli.wait(until, check)?.success() {
            return Err(invalid("stock Create did not confirm zero exit"));
        }
        if !group_empty(&self.selected.cli()?)? {
            return Err(invalid(
                "pre-containment runtime helpers remain after Create",
            ));
        }
        let init = runtime::read_init(self.plan)?;
        self.waiter.bind_adopted(init.clone(), pidfd)?;
        self.init = Some(init.clone());
        self.frontier.live(&init)?;
        let seen = stdio(init.pid, 0, libc::O_RDONLY as u32)?;
        if seen != self.pipes.input {
            return Err(invalid("Create installed different stdin"));
        }
        let input = self
            .input
            .take()
            .ok_or_else(|| invalid("direct pipe writer already spent"))?;
        let mut sealed = self
            .plan
            .restrict_held_input(&self.waiter, &init, seen, input)?;
        let Reply::Held { digest: created } = self.observer.ask(
            Request::Held {
                init: init.clone(),
                pipes: self.pipes,
            },
            until,
        )?
        else {
            return Err(invalid(
                "independent Create policy/pipe readback unavailable",
            ));
        };
        checked(archive, "applied-created.json", &created)?;
        let creation = save_json(
            archive,
            "created-join.json",
            &json!({"createStepSha256":create_mark,"appliedSha256":created,"init":init}),
        )?;
        self.execution.created(&creation).map_err(invalid)?;
        let (_, dispatched) = self
            .execution
            .start(&creation, |_| {
                prepared.recheck(self.plan)?;
                if self.waiter.check_pre_start()? != &init {
                    return Err(invalid("Created init changed before Start"));
                }
                self.frontier.live(&init)?;
                sealed.recheck(self.pipes.input)?;
                check()?;
                self.cli
                    .spawn(Op::Start, self.selected, self.plan, prepared, None)
            })
            .map_err(invalid)?;
        dispatched?;
        if !self.cli.wait(until, check)?.success() || !group_empty(&self.selected.cli()?)? {
            return Err(invalid("stock Start not confirmed or CLI still populated"));
        }
        let (ready, session) = loop {
            check()?;
            let _ = self.waiter.check_pre_start()?;
            match self.observer.ask(Request::Ready, until)? {
                Reply::Pending => runtime::tick(),
                Reply::Ready { digest, session } => break (digest, session),
                _ => return Err(invalid("observer missing exact running Held receiver")),
            }
        };
        checked(archive, "applied-ready.json", &ready)?;
        self.execution.running(&ready).map_err(invalid)?;
        let frame = Frame::new(self.key, session, until_ms)?;
        let bytes = frame.bytes()?;
        let frame_sha = crate::digest(&bytes);
        let intent = save_json(
            archive,
            "release-intent.json",
            &json!({"attemptId":self.key.attempt_id,
            "readySha256":ready,"frameSha256":frame_sha,"directStdin":self.pipes.input}),
        )?;
        let (release, delivered) = self
            .execution
            .first_frame(&intent, |mark| {
                prepared.recheck(self.plan)?;
                self.frontier.live(&init)?;
                if self.waiter.check_pre_start()? != &init
                    || stdio(init.pid, 0, libc::O_RDONLY as u32)? != self.pipes.input
                {
                    return Err(invalid(
                        "exact init released, gone or crossed before first-byte delivery",
                    ));
                }
                save_json(
                    archive,
                    "release-mark.json",
                    &json!({"attemptId":self.key.attempt_id,"stepSha256":mark,
                "readySha256":ready,"frameSha256":frame_sha,"intentSha256":intent}),
                )?;
                sealed.recheck(self.pipes.input)?;
                check()?;
                sealed.send_once(self.pipes.input, &bytes)
            })
            .map_err(invalid)?;
        drop(sealed);
        delivered?;
        // No writer survives this cut (EOF is not claimed as exit). A sync
        // failure here is uncertain delivery, not grounds for another write.
        save_json(
            archive,
            "release-written.json",
            &json!({"stepSha256":release,"frameSha256":frame_sha,"bytes":bytes.len()}),
        )?;
        loop {
            launch_clock(until_ms, until)?;
            if !matches!(self.observer.ask(Request::Pump, until)?, Reply::Pumped) {
                return Err(invalid("lost attributed pipe capture"));
            }
            if let Some(exit) = self.waiter.collect_ready()? {
                if exit.cause != (ExitCause::Exited { code: 0 }) {
                    return Err(invalid("exact init did not exit naturally with zero"));
                }
                break;
            }
            self.waiter.wait_tick(until)?;
        }
        let cleanup_deadline = self.cleanup_deadline()?;
        if !matches!(
            self.observer
                .ask(Request::Terminal { frame, release }, cleanup_deadline)?,
            Reply::Terminal
        ) {
            return Err(invalid(
                "independent exact receiver/exit/retirement unavailable",
            ));
        }
        let prepared = self
            .prepared
            .take()
            .ok_or_else(|| invalid("prepared cleanup ownership unavailable"))?;
        let disposal = Disposal {
            selection: self.selected,
            plan: self.plan,
            placement: self.placement,
            deadline: cleanup_deadline,
        };
        disposal.finish(&mut self.cli, &mut self.frontier, prepared, Some(&init))?;
        let Reply::Settled { digest } = self.observer.ask(Request::Cleanup, cleanup_deadline)?
        else {
            return Err(invalid("independent cleanup not settled"));
        };
        self.observer.join(cleanup_deadline, false)?;
        checked(archive, "direct-retirement.json", &digest)?;
        let step = self.execution.retire().map_err(invalid)?;
        println!(
            "{}",
            json!({"attemptId": self.key.attempt_id,"retiredStepSha256":step,"observerArchiveSha256":digest,"classification":"one-inert-init-experiment"})
        );
        Ok(())
    }

    fn cleanup_deadline(&self) -> io::Result<Instant> {
        let schedule = self.selected.schedule();
        until_wall(
            schedule.cleanup_until_ms,
            schedule.cleanup_until_ms - schedule.start_at_ms,
        )
    }

    fn abort(&mut self, observer: io::Result<()>) -> io::Result<()> {
        let prepared = self
            .prepared
            .take()
            .ok_or_else(|| invalid("no intact abort cleanup ownership"))?;
        let deadline = self.cleanup_deadline()?;
        let disposal = Disposal {
            selection: self.selected,
            plan: self.plan,
            placement: self.placement,
            deadline,
        };
        disposal.cutoff(&mut self.cli, &mut self.frontier, &prepared.dir)?;
        if self.init.is_some() && absent(&prepared.dir, "exit.json")? {
            loop {
                self.selected.cleanup_clock(deadline)?;
                if self.waiter.collect_ready()?.is_some() {
                    break;
                }
                self.waiter.wait_tick(deadline)?;
            }
        }
        observer?;
        let allocation = prepared.dir.try_clone()?;
        disposal.finish(
            &mut self.cli,
            &mut self.frontier,
            prepared,
            self.init.as_ref(),
        )?;
        within(deadline)?;
        archive::expected_unmounted(self.plan, &self.selected.unmounted_root)?;
        super::resources::check_loop_inactive(self.plan, &self.selected.resources)?;
        if !self.frontier.is_absent()? || !absent(&allocation, "r")? {
            return Err(invalid("abort cleanup outcome unresolved"));
        }
        Ok(())
    }
}

fn checked(archive: &File, name: &str, digest: &str) -> io::Result<()> {
    if !is_sha(digest) || crate::digest(&archive::get(archive, name)?) != digest {
        return Err(invalid("observer archive digest crossed"));
    }
    Ok(())
}
