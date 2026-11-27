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
