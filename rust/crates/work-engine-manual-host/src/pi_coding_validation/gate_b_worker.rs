//! Preconditions shared by the separate build and capture namespace workers.
use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

pub(super) fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

pub(super) fn syscall(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn enter() -> io::Result<()> {
    // SAFETY: syscall arguments query/set attributes of this process only.
    if std::env::args_os().count() != 1
        || unsafe { libc::getpid() } != 1
        || unsafe { libc::geteuid() } == 0
        || unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) } != 1
    {
        return Err(invalid("not the selected namespace child owner"));
    }
    // Do not let a same-UID descendant reopen the worker's output via procfs.
    syscall(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) })?;
    let mut state = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: only read this process's SIGCHLD configuration.
    syscall(unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), state.as_mut_ptr()) })?;
    let state = unsafe { state.assume_init() };
    if state.sa_flags & libc::SA_NOCLDWAIT != 0 || state.sa_sigaction != libc::SIG_DFL {
        return Err(invalid("unowned SIGCHLD disposition"));
    }
    child_scope_empty()
}

pub(super) fn child_scope_empty() -> io::Result<()> {
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: kernel writes the live info buffer. WNOWAIT leaves any
        // unexpected child untouched. Its presence is a hard refusal.
        let ret = unsafe {
            libc::waitid(
                libc::P_ALL,
                0,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT | libc::__WALL,
            )
        };
        if ret == 0 {
            return Err(invalid("additional live or unreaped child"));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ECHILD) => return Ok(()),
            Some(libc::EINTR) => continue,
            _ => return Err(error),
        }
    }
}

pub(super) fn close_on_exec(command: &mut Command) {
    // SAFETY: the pre-exec closure only makes child descriptors close on exec.
    unsafe { command.pre_exec(close_extra_fds) };
}

pub(super) fn close_extra_fds() -> io::Result<()> {
    // SAFETY: changes flags on this process's own descriptors only.
    if unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    } < 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
