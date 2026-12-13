use super::*;
use crate::direct_runc::InputPipe;

const CHILD: &str = "WORK_ENGINE_INERT_OBSERVER_HANDOFF_TEST";
const OUT: &[u8] = b"inert stdout";
const ERR: &[u8] = b"inert stderr";

#[test]
#[ignore = "only invoked through the inert supervisor-to-observer exec handoff"]
fn exec_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    // Same raw slots and receiving code as the observer entry, in a newly
    // exec'd test binary. No Campaign, host preparation, or runtime access.
    let mut wire = unsafe { UnixStream::from_raw_fd(0) };
    let inherited =
        [CAPTURE_STDOUT, CAPTURE_STDERR].map(|fd| unsafe { libc::fcntl(fd, libc::F_GETFD) });
    assert_eq!(
        inherited,
        [0, 0],
        "both dup2 copies must cross the first exec"
    );
    let capture = unsafe { Capture::from_handoff() };
    let (pipes, verify_payload): (StdioIdentity, bool) = receive(&mut wire).unwrap();
    let result = capture.and_then(|mut capture| {
        capture.check_identities(&pipes, |_| ())?;
        for (pipe, fd) in [
            (&capture.out, CAPTURE_STDOUT),
            (&capture.err, CAPTURE_STDERR),
        ] {
            assert_eq!(pipe.reader().as_raw_fd(), fd);
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, libc::FD_CLOEXEC);
        }
        if verify_payload {
            // Separate payloads prove attribution. EOF proves no writer was
            // inherited into this child after the supervisor closed its ends.
            capture.out.drain_tick()?;
            capture.err.drain_tick()?;
            assert_eq!(capture.out.observation(), (OUT, false, true));
            assert_eq!(capture.err.observation(), (ERR, false, true));
        }
        Ok(())
    });
    // Dropping Capture (including an identity rejection) or unwinding a
    // partial import must release both raw slots, without a second owner.
    for fd in [CAPTURE_STDOUT, CAPTURE_STDERR] {
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
    }
    send(&mut wire, &result.map_err(|e| e.to_string())).unwrap();
}

fn handoff(
    out: &File,
    err: &File,
    expected: StdioIdentity,
    writers: Option<(File, File)>,
) -> Result<(), String> {
    let mut cmd = Command::new("/proc/self/exe");
    cmd.env_clear().env(CHILD, "1").args([
        "--exact",
        "direct_runc::observer::tests::exec_child",
        "--ignored",
    ]);
    let mut observer = Client::spawn_handoff(cmd, out, err).unwrap();
    let verify_payload = writers.is_some();
    drop(writers);
    let deadline = Instant::now() + AUX;
    let reply = {
        let mut wire = DeadlineWire(&mut observer.wire, deadline);
        send(&mut wire, &(expected, verify_payload)).and_then(|_| receive(&mut wire))
    };
    observer.join(Instant::now() + AUX, reply.is_err()).unwrap();
    reply.expect("inert exec child did not report its handoff result")
}

fn identities(out: &OutputPipe, err: &OutputPipe) -> StdioIdentity {
    StdioIdentity {
        input: InputPipe::new().unwrap().identity_for_observer(),
        stdout: out.identity().unwrap(),
        stderr: err.identity().unwrap(),
        relay: None,
    }
}

fn partial_sink() -> (tempfile::TempDir, File, InitGeneration, InitGeneration) {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let sink = File::open(tmp.path()).unwrap();
    let init = InitGeneration {
        runtime_id: "b".repeat(64),
        boot_id: "fixture".into(),
        pid: 401,
        start_ticks: 15,
    };
    let observer = InitGeneration {
        pid: 402,
        ..init.clone()
    };
    (tmp, sink, init, observer)
}

#[test]
fn crossed_output_entry_archives_requested_and_retained_pipes_before_refusal() {
    let (out, _stdout) = OutputPipe::new().unwrap();
    let (err, _stderr) = OutputPipe::new().unwrap();
    let actual = identities(&out, &err);
    let mut requested = actual;
    std::mem::swap(&mut requested.stdout, &mut requested.stderr);
    let capture = Capture { out, err };
    let (tmp, sink, init, observer) = partial_sink();
    let cut = super::super::observe::Cut {
        sink: &sink,
        observer: &observer,
        init: &init,
        pipes: requested,
        running: false,
        deadline: Instant::now() + AUX,
        wall_until_ms: u64::MAX,
    };
    let result = super::super::observe::attest_cut(
        &cut,
        || Ok(init.clone()),
        |ev, exact| {
            assert!(exact);
            capture.observe_held_pipes(&requested, ev)
        },
        |_| -> io::Result<()> { panic!("do not collect after crossed entry") },
        |_| Ok(()),
    );
    assert!(result.is_err());
    let raw: Value =
        serde_json::from_slice(&fs::read(tmp.path().join("observed-held.json")).unwrap()).unwrap();
    assert_eq!(raw["init"], json!(init));
    assert_eq!(raw["observer"], json!(observer));
    assert_eq!(
        raw["control"]["entry.held.pipeEndpoints"]["requested"],
        json!(requested)
    );
    assert_eq!(
        raw["control"]["entry.held.pipeEndpoints"]["retained"],
        json!({"stdout":actual.stdout,"stderr":actual.stderr})
    );
    assert!(raw["control"]["applied"]["notObserved"].is_string());
    assert!(!tmp.path().join("applied-created.json").exists());
}

#[test]
fn cut_frame_round_trip_consumes_queue_time_and_preserves_publication_reserve() {
    let now = Instant::now();
    let nominal = now + Duration::from_secs(60);
    let start_ns = 7_000_000_000;
    let limit = SupervisorCut::new(now + Duration::from_secs(3), u64::MAX);
    let transmitted = CutDeadline::encode_at(limit.reply_by(), start_ns, now).unwrap();
    let (mut client, mut peer) = UnixStream::pair().unwrap();
    send(&mut client, &Request::Ready { cut: transmitted }).unwrap();
    let Request::Ready { cut } = receive(&mut peer).unwrap() else {
        panic!("unexpected request");
    };
    let queued = Duration::from_secs(1);
    let child = cut
        .budget_at(now + queued, start_ns + queued.as_nanos() as u64, nominal)
        .unwrap();
    assert_eq!(child.reply, limit.reply_by());
    assert_eq!(child.reply - child.collect, clock::CUT_RESERVE);
}

#[test]
fn transport_timeout_persists_unavailability_before_peer_disposal() {
    let (tmp, sink, init, observer) = partial_sink();
    let (mut client, mut peer) = UnixStream::pair().unwrap();
    let (release, disposed) = std::sync::mpsc::channel();
    let governing = Instant::now() + Duration::from_millis(1200);
    let limit = SupervisorCut::new(governing, u64::MAX);
    // The inert peer receives the actual request, then remains occupied past
    // the shared cut budget (e.g. while a kernel syscall is stuck).
    std::thread::scope(|scope| {
        let stalled = scope.spawn(move || {
            peer.set_read_timeout(Some(AUX)).unwrap();
            let request: Request = receive(&mut peer).unwrap();
            let Request::Ready { cut } = request else {
                panic!("unexpected request");
            };
            assert!(cut.budget(governing, u64::MAX).unwrap().reply <= limit.reply_by());
            disposed.recv_timeout(AUX).unwrap();
        });
        let result = super::super::cut::require_cut(&sink, "running", &init, &observer, || {
            cut_exchange(&mut client, limit, |cut| Request::Ready { cut })
        });
        // An injected teardown checkpoint; the actual transaction joins the
        // observer only after this same require_cut has returned its refusal.
        let disposition = fs::read(tmp.path().join("running-observation-unavailable.json"));
        let _ = release.send(());
        stalled.join().unwrap();
        assert!(result.is_err());
        let raw: Value = serde_json::from_slice(&disposition.unwrap()).unwrap();
        assert_eq!(raw["init"], json!(init));
        assert_eq!(raw["observer"], json!(observer));
        assert_eq!(raw["phase"], "running");
        assert_eq!(raw["detach"], "not-inferred");
        assert_eq!(raw["positiveCutConsumed"], false);
        assert!(!tmp.path().join("applied-ready.json").exists());
    });
}

#[test]
fn early_eof_and_late_file_never_supply_positive_cut() {
    let (tmp, sink, init, observer) = partial_sink();
    let (mut client, mut peer) = UnixStream::pair().unwrap();
    let (publish, disposition) = std::sync::mpsc::channel();
    let limit = SupervisorCut::new(Instant::now() + AUX, u64::MAX);
    std::thread::scope(|scope| {
        let sink_ref = &sink;
        let reader = scope.spawn(move || {
            peer.set_read_timeout(Some(AUX)).unwrap();
            assert!(matches!(
                receive::<Request>(&mut peer).unwrap(),
                Request::Ready { .. }
            ));
            peer.shutdown(std::net::Shutdown::Write).unwrap();
            assert!(disposition.recv_timeout(AUX).is_ok());
            save_json(sink_ref, "observed-running.json", &json!({"late":true})).unwrap();
        });
        let result = super::super::cut::require_cut(&sink, "running", &init, &observer, || {
            cut_exchange(&mut client, limit, |cut| Request::Ready { cut })
        });
        assert!(result.is_err());
        let raw: Value = serde_json::from_slice(
            &fs::read(tmp.path().join("running-observation-unavailable.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["positiveCutConsumed"], false);
        assert_eq!(raw["detach"], "not-inferred");
        assert!(!tmp.path().join("observed-running.json").exists());
        publish.send(()).unwrap();
        reader.join().unwrap();
    });
    assert!(tmp.path().join("observed-running.json").exists());
    assert!(!tmp.path().join("applied-ready.json").exists());
}

#[test]
fn supervisor_exec_transfers_and_confines_both_capture_readers() {
    let (out, mut stdout) = OutputPipe::pair().unwrap();
    let (err, mut stderr) = OutputPipe::pair().unwrap();
    stdout.write_all(OUT).unwrap();
    stderr.write_all(ERR).unwrap();
    let writers = (stdout, stderr);
    assert_eq!(
        handoff(
            out.reader(),
            err.reader(),
            identities(&out, &err),
            Some(writers)
        ),
        Ok(())
    );
}

#[test]
fn supervisor_exec_rejects_substituted_and_unexpected_capture_descriptors() {
    let (out, _stdout) = OutputPipe::new().unwrap();
    let (err, _stderr) = OutputPipe::new().unwrap();
    let (other, wrong_access) = OutputPipe::pair().unwrap();
    let wrong_type = File::open("/dev/null").unwrap();
    let (blocking, _blocking_writer) = OutputPipe::new().unwrap();
    zero(unsafe { libc::fcntl(blocking.reader().as_raw_fd(), libc::F_SETFL, 0) }).unwrap();
    let want = identities(&out, &err);
    for (name, reader, expected) in [
        (
            "substituted read pipe",
            other.reader(),
            "observer inherited pipes or init do not match",
        ),
        (
            "aliased stderr pipe",
            err.reader(),
            "observer inherited pipes or init do not match",
        ),
        (
            "wrong type",
            &wrong_type,
            "unexpected pipe access, inheritance flag or type",
        ),
        (
            "write end",
            &wrong_access,
            "unexpected pipe access, inheritance flag or type",
        ),
        (
            "blocking reader",
            blocking.reader(),
            "observer capture requires a nonblocking pipe",
        ),
    ] {
        assert_eq!(
            handoff(reader, err.reader(), want, None),
            Err(expected.into()),
            "{name}"
        );
    }
}
