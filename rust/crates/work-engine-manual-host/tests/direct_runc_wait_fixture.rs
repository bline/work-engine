//! No OCI runtime, daemon, privilege, image or real receiver. Each role is a
//! fresh invocation of this test binary. Its creator connects first, then a
//! different init sends its own pidfd through the inherited socket.
#![cfg(target_os = "linux")]

use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use slice_campaign_identity::{Baseline, CampaignIdentity, CampaignRevision, ControlledAttemptKey};
use std::env;
use std::fs::{self, File};
use std::io::{self, IoSlice, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::{fs::PermissionsExt, net::UnixListener, net::UnixStream, process::CommandExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::park_timeout;
use std::time::{Duration, Instant};
use work_engine_manual_host::direct_runc::*;

fn attempt() -> ControlledAttemptKey {
    ControlledAttemptKey {
        root_id: "test-root".into(),
        identity: CampaignIdentity {
            run_id: "direct-offline".into(),
            slice_number: 1,
            attempt_id: "candidate".into(),
            plan_version: "fixture".into(),
        },
        revision: CampaignRevision::new("1".repeat(64)).unwrap(),
        objective_sha256: "2".repeat(64),
        baseline: Baseline {
            accepted_commit: "a".repeat(40),
            accepted_tree: "b".repeat(40),
            inter_slice_commit: "a".repeat(40),
        },
        approval_id: "not-an-approval".into(),
        approval_sha256: "3".repeat(64),
        attempt_id: "4".repeat(64),
        operation_id: "5".repeat(64),
        server_job_sha256: "6".repeat(64),
        host_selection_sha256: "7".repeat(64),
        task_sha256: "8".repeat(64),
        task_byte_bound: 10,
        expires_at_unix_ms: 1,
    }
}

fn eventually<T>(mut look: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(x) = look() {
            return x;
        }
        assert!(Instant::now() < end, "fixture timed out");
        park_timeout(Duration::from_millis(4));
    }
}

fn pidfd(pid: u32) -> OwnedFd {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    assert!(fd >= 0, "{}", io::Error::last_os_error());
    unsafe { OwnedFd::from_raw_fd(fd as _) }
}

fn dead(fd: &OwnedFd) -> bool {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&raw mut p, 1, 0) == 1 && p.revents & libc::POLLIN != 0 }
}

fn command(role: &str, dir: &Path, case: &str) -> Command {
    let mut c = Command::new(env::current_exe().unwrap());
    c.args([role, dir.to_str().unwrap(), case]);
    c
}

fn status(child: &mut Child) -> std::process::ExitStatus {
    eventually(|| child.try_wait().unwrap())
}

fn send(sock: UnixStream, fds: &[std::os::fd::BorrowedFd<'_>]) {
    let mut bytes = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut cmsg = SendAncillaryBuffer::new(&mut bytes);
    assert!(cmsg.push(SendAncillaryMessage::ScmRights(fds)));
    assert_eq!(
        sendmsg(
            &sock,
            &[IoSlice::new(b"standard")],
            &mut cmsg,
            SendFlags::empty()
        )
        .unwrap(),
        8
    );
}

fn creator(dir: &Path, case: &str) {
    let sock = UnixStream::connect(dir.join("pidfd.sock")).unwrap();
    let mut init = command("init", dir, case);
    let fd = sock.as_raw_fd();
    unsafe {
        init.pre_exec(move || {
            if libc::dup2(fd, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Inherited stdio models the nonterminal direct Create route. Creator
    // exits without a wait; subreaper has to adopt the other generation.
    let child = init.spawn().unwrap();
    fs::write(dir.join("init-pid"), child.id().to_string()).unwrap();
    eventually(|| dir.join("pidfd-sent").exists().then_some(()));
}

fn init(dir: &Path, case: &str) {
    let self_fd = pidfd(std::process::id());
    send(unsafe { UnixStream::from_raw_fd(3) }, &[self_fd.as_fd()]);
    fs::write(dir.join("pidfd-sent"), b"sent").unwrap();
    let mut input = [0; 1];
    // The held init stays behind the fixture gate and consumes no prompt.
    eventually(|| dir.join("retire-fixture").exists().then_some(()));
    assert_eq!(io::stdin().read(&mut input).unwrap(), 0);
    println!("fixture-output");
    if case == "after" {
        unsafe { libc::raise(libc::SIGTERM) };
        unreachable!("fixture did not terminate by signal");
    }
    std::process::exit(37);
}

fn supervisor(dir: &Path, case: &str) {
    let controller_pid = env::var("OFFLINE_CONTROLLER_PID").unwrap().parse().unwrap();
    let controller = pidfd(controller_pid);
    let mut owner = AttemptWaitOwner::enter(attempt(), File::open(dir).unwrap()).unwrap();
    fs::write(dir.join("supervisor-pid"), std::process::id().to_string()).unwrap();
    if case == "wrong-child" {
        let generation = InitGeneration::observe(&attempt().attempt_id, controller_pid).unwrap();
        let err = owner.bind_adopted(generation, controller).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ECHILD));
        fs::write(dir.join("success"), b"not just a live pidfd").unwrap();
        return;
    }
    let listener = UnixListener::bind(dir.join("pidfd.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut pipe = InputPipe::new().unwrap();
    let (mut output, stdout) = OutputPipe::new().unwrap();
    // Controller never owns the input writer or output reader.
    let mut create = command("creator", dir, case);
    let mut create_child = create
        .stdin(pipe.take_create_stdin().unwrap())
        .stdout(stdout)
        .spawn()
        .unwrap();
    drop(create);
    let socket = eventually(|| match listener.accept() {
        Ok((s, _)) => Some(s),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
        Err(e) => panic!("accept: {e}"),
    });
    drop(listener);
    eventually(|| dir.join("pidfd-sent").exists().then_some(()));
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let sent = receive_standard_pidfd(socket, create_child.id(), uid, gid).unwrap();
    let init_pid: u32 = fs::read_to_string(dir.join("init-pid"))
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(create_child.id(), init_pid);
    assert!(status(&mut create_child).success());
    let generation = InitGeneration::observe(&attempt().attempt_id, init_pid).unwrap();
    owner.bind_adopted(generation.clone(), sent).unwrap();
    assert_eq!(owner.check_pre_start().unwrap(), &generation);
    assert!(!dead(&controller));
    fs::write(dir.join("held"), b"exact owned init is waitable").unwrap();
    if case == "after" {
        fs::write(
            dir.join("fixture-effect"),
            b"after an inert effect, before readback",
        )
        .unwrap();
    }
    eventually(|| dead(&controller).then_some(()));
    assert_eq!(owner.check_pre_start().unwrap(), &generation);
    if case == "conflict" {
        // Inject exclusive publication conflict *after* entry.
        fs::write(
            dir.join(".exit.pending"),
            b"never overwrite or skip to reap",
        )
        .unwrap();
    }
    // Independent retirement of only this test's harmless child, not a
    // simulation of authorized OCI Start or cleanup. No prompt was written.
    drop(pipe);
    fs::write(dir.join("retire-fixture"), b"retire").unwrap();
    let end = Instant::now() + Duration::from_secs(8);
    let observed = loop {
        assert!(Instant::now() < end);
        output.drain_tick().unwrap();
        match owner.collect_ready() {
            Ok(None) => owner.wait_tick(end).unwrap(),
            value => break value,
        }
    };
    if case == "conflict" {
        assert_eq!(observed.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        // Test-only wait proves the kernel record was NOT consumed on error.
        let mut raw = 0;
        assert_eq!(
            unsafe { libc::waitpid(init_pid as _, &raw mut raw, 0) },
            init_pid as i32
        );
        assert_eq!(libc::WEXITSTATUS(raw), 37);
        assert!(owner.collect_ready().is_err());
        assert!(!dir.join("exit.json").exists() && !dir.join("reap.json").exists());
    } else {
        let observed = observed.unwrap().unwrap();
        assert!(owner.collect_ready().is_err());
        assert_eq!(observed.init, generation);
        assert_eq!(
            observed.cause,
            if case == "after" {
                ExitCause::Killed {
                    signal: libc::SIGTERM,
                }
            } else {
                ExitCause::Exited { code: 37 }
            }
        );
        assert!(!Path::new(&format!("/proc/{init_pid}")).exists());
    }
    output.drain_tick().unwrap();
    assert_eq!(
        output.observation(),
        (b"fixture-output\n".as_slice(), false, true)
    );
    fs::write(dir.join("success"), b"wait and drain checked").unwrap();
}

fn controller(dir: &Path, case: &str) {
    let mut supervisor = command("supervisor", dir, case);
    let _supervisor = supervisor_session(&mut supervisor)
        .env("OFFLINE_CONTROLLER_PID", std::process::id().to_string())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let mut a = [0];
    let _ = io::stdin().read(&mut a).unwrap();
}

fn top(case: &str) {
    let dir = tempfile::Builder::new()
        .prefix("direct-wait-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let dir = dir.path();
    let ctl = command("controller", dir, case)
        .process_group(0)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ctl = ctl;
    let ready = match case {
        "wrong-child" => "success",
        "after" => "fixture-effect",
        _ => "held",
    };
    eventually(|| dir.join(ready).exists().then_some(()));
    assert_eq!(unsafe { libc::kill(-(ctl.id() as i32), libc::SIGKILL) }, 0);
    assert!(!status(&mut ctl).success());
    eventually(|| dir.join("success").exists().then_some(()));
    match case {
        "before" | "after" => {
            let raw = fs::read(dir.join("exit.json")).unwrap();
            let digest = work_engine_manual_host::digest(&raw);
            let evidence: ExitObservation = serde_json::from_slice(&raw).unwrap();
            assert_eq!(evidence.attempt, attempt());
            assert_ne!(evidence.supervisor.pid, ctl.id());
            assert_ne!(evidence.supervisor.pid, evidence.init.pid);
            let reaped: serde_json::Value =
                serde_json::from_slice(&fs::read(dir.join("reap.json")).unwrap()).unwrap();
            assert_eq!(reaped["exact_exit_sha256"], digest);
            assert_eq!(dir.join("fixture-effect").exists(), case == "after");
        }
        _ => assert!(!dir.join("exit.json").exists()),
    }
    let supervisor: i32 = fs::read_to_string(dir.join("supervisor-pid"))
        .unwrap()
        .parse()
        .unwrap();
    let mut raw = 0;
    eventually(|| {
        let n = unsafe { libc::waitpid(supervisor, &raw mut raw, libc::WNOHANG) };
        assert!(n >= 0, "{}", io::Error::last_os_error());
        (n == supervisor).then_some(())
    });
    assert!(libc::WIFEXITED(raw) && libc::WEXITSTATUS(raw) == 0);
    if case == "wrong-child" {
        // The first owner ended before any exit record. A new process in a
        // fresh session cannot reuse the same protected allocation.
        let mut replay = command("rearm", dir, case);
        let mut replay = supervisor_session(&mut replay).spawn().unwrap();
        assert!(status(&mut replay).success());
    }
    println!("offline wait fixture: {case}: pass");
}

fn main() {
    let args: Vec<_> = env::args().collect();
    if args.len() == 4 {
        let dir = Path::new(&args[2]);
        let case = &args[3];
        match args[1].as_str() {
            "controller" => controller(dir, case),
            "supervisor" => supervisor(dir, case),
            "creator" => creator(dir, case),
            "init" => init(dir, case),
            "rearm" => {
                assert!(!dir.join("exit.json").exists());
                let result = AttemptWaitOwner::enter(attempt(), File::open(dir).unwrap());
                assert!(matches!(result, Err(e) if e.to_string().contains("never rearm")));
            }
            _ => panic!("unexpected fixture role"),
        }
        return;
    }
    // The test harness, not host PID 1, eventually reaps the isolated
    // supervisor after it has survived the controller group teardown.
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
        0
    );
    for case in ["wrong-child", "before", "after", "conflict"] {
        top(case);
    }
    // Extra descriptor and crossed connection controls (no runtime).
    let (left, right) = UnixStream::pair().unwrap();
    let fd = pidfd(std::process::id());
    send(right, &[fd.as_fd(), fd.as_fd()]);
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    assert!(receive_standard_pidfd(left, std::process::id(), uid, gid).is_err());
    let (left, right) = UnixStream::pair().unwrap();
    send(right, &[fd.as_fd()]);
    assert!(receive_standard_pidfd(left, std::process::id() + 1, uid, gid).is_err());
    println!("offline pidfd transport fixture: extra and crossed descriptor controls pass");
}
