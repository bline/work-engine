use super::*;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

#[test]
fn inherited_reader_does_not_prevent_reopen_and_mode_zero_does() {
    let mut input = InputPipe::new().unwrap();
    let id = input.identity;
    // Retain a CLOEXEC duplicate solely to represent the held init FD0
    // without invoking a runtime, changing user credentials or using sudo.
    let mut inherited = input.read.as_ref().unwrap().try_clone().unwrap();
    let path = format!("/proc/self/fd/{}", inherited.as_raw_fd());
    let reopen = || {
        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
    };
    if unsafe { libc::geteuid() } == 0 {
        panic!("pipe reopen control must run without privilege");
    }
    reopen().expect("same-owner initial mode permits a writer reopen");
    let _ = input.take_create_stdin().unwrap();
    assert!(input.take_create_stdin().is_err());
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let mut sealed = input.restrict(id, uid, gid).unwrap();
    assert_eq!(reopen().unwrap_err().raw_os_error(), Some(libc::EACCES));
    sealed.send_once(id, b"inert").unwrap();
    assert!(sealed.send_once(id, b"duplicate").is_err());
    let mut frame = [0; 5];
    inherited.read_exact(&mut frame).unwrap();
    assert_eq!(&frame, b"inert");
    sealed.recheck(id).unwrap();
    // Same UID is NOT a trust boundary: such a receiver can change mode
    // on its inherited file, so the actual admission must reject it.
    zero(unsafe { libc::fchmod(inherited.as_raw_fd(), 0o600) }).unwrap();
    assert!(sealed.recheck(id).is_err());
    assert!(reopen().is_ok());
    drop(sealed);
    assert_eq!(inherited.read(&mut frame).unwrap(), 0);
}

#[test]
fn crossed_pipe_and_nondistinct_receiver_are_not_sealable() {
    let mut input = InputPipe::new().unwrap();
    let other = InputPipe::new().unwrap();
    let _ = input.take_create_stdin().unwrap();
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    assert!(input.restrict(other.identity, uid, gid).is_err());
    let id = other.identity;
    assert!(other.seal_after_create(id, uid, gid).is_err());
}

#[test]
fn unconfirmed_first_frame_spends_the_writer_and_cannot_retry() {
    let mut input = InputPipe::new().unwrap();
    let id = input.identity;
    let mut inherited = input.read.as_ref().unwrap().try_clone().unwrap();
    let _ = input.take_create_stdin().unwrap();
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let mut sealed = input.restrict(id, uid, gid).unwrap();
    let crossed = InputPipe::new().unwrap().identity;
    assert!(sealed.send_once(crossed, b"crossed").is_err());
    assert!(sealed.send_once(id, b"no retry").is_err());
    drop(sealed);
    assert_eq!(inherited.read(&mut [0]).unwrap(), 0);
}

#[test]
fn direct_relay_accepts_only_framed_host_replies() {
    for kind in ["bridge_provider", "bridge_terminal", "tool_result", "response-head", "response-chunk",
        "response-end", "response-failure", "response-unavailable", "response-cancelled"] {
        let frame = format!("{{\"type\":\"{kind}\"}}\n");
        validate_relay_reply(frame.as_bytes()).unwrap();
    }
    for frame in [
        b"{\"type\":\"bridge_prompt\"}\n".as_slice(),
        b"{\"type\":\"bridge_replace\"}\n",
        b"{\"type\":\"bridge_close\"}\n",
        b"{\"type\":\"task_start\"}\n",
        b"{\"type\":\"tool_result\"}",
        b"{\"type\":\"tool_result\"}\n{\"type\":\"tool_result\"}\n",
    ] {
        assert!(validate_relay_reply(frame).is_err(), "{frame:?}");
    }
}

#[test]
fn direct_relay_endpoints_are_distinct_and_terminal_after_refusal() {
    let mut task = InputPipe::new().unwrap();
    let mut relay = InputPipe::new().unwrap();
    let id = relay.identity;
    let task_id = task.identity;
    let mut crossed = InputPipe::new().unwrap();
    assert!(crossed.take_create_relay(crossed.identity).is_err());
    let RelayReadEnd(mut read_end) = relay.take_create_relay(task_id).unwrap();
    assert!(read_end.as_raw_fd() > RelayReadEnd::FD);
    assert!(unsafe { libc::fcntl(read_end.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC != 0);
    assert_eq!(access(&read_end, libc::O_RDONLY).unwrap(), id);
    assert!(relay.take_create_relay(task_id).is_err());
    let mut task_read = task.read.as_ref().unwrap().try_clone().unwrap();
    assert!(task.take_create_stdin().is_ok());
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let mut task = task.restrict(task_id, uid, gid).unwrap();
    let mut control = RelayInput {
        sealed: relay.restrict(id, uid, gid).unwrap(),
        failed: false,
    };
    task.send_once(task_id, b"task\n").unwrap();
    drop(task);
    let reply = b"{\"type\":\"tool_result\"}\n";
    control.send(reply, |write| write()).unwrap();
    let mut task_bytes = Vec::new();
    task_read.read_to_end(&mut task_bytes).unwrap();
    assert_eq!(task_bytes, b"task\n");
    let mut read_reply = [0; 23];
    assert_eq!(reply.len(), read_reply.len());
    read_end.read_exact(&mut read_reply).unwrap();
    assert_eq!(&read_reply, reply);
    assert!(control.send(b"{\"type\":\"bridge_prompt\"}\n", |write| write()).is_err());
    assert!(control.send(b"{\"type\":\"tool_result\"}\n", |write| write()).is_err());
}

#[test]
fn refused_direct_relay_write_does_not_leak_or_replay_a_frame() {
    let mut pipe = InputPipe::new().unwrap();
    let id = pipe.identity;
    let mut reader = pipe.read.as_ref().unwrap().try_clone().unwrap();
    let _ = pipe.take_create_stdin().unwrap();
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let mut control = RelayInput {
        sealed: pipe.restrict(id, uid, gid).unwrap(),
        failed: false,
    };
    let reply = b"{\"type\":\"tool_result\"}\n";
    assert!(control.send(reply, |_| Err(invalid("release revoked"))).is_err());
    assert!(control.send(reply, |_| panic!("tried to replay a refused write")).is_err());
    drop(control);
    assert_eq!(reader.read(&mut [0]).unwrap(), 0);
}

#[test]
fn bounded_output_drain_tracks_overflow_and_eof_separately() {
    let (mut out, mut writer) = OutputPipe::pair().unwrap();
    assert_eq!(out.observation(), (&[][..], false, false));
    for _ in 0..(OutputPipe::CAP / 1024 + 1) {
        writer.write_all(&[b'a'; 1024]).unwrap();
        out.drain_tick().unwrap();
    }
    assert_eq!(out.observation().0.len(), OutputPipe::CAP);
    assert!(out.observation().1);
    assert!(!out.observation().2);
    drop(writer);
    out.drain_tick().unwrap();
    assert!(out.observation().2);
}
