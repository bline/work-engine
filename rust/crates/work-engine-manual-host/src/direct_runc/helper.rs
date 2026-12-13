//! Deadline and lifetime for fixed non-effect helpers only (not runc or the observer).
use std::{
    io::{self, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Child, Command, ExitStatus, Output, Stdio},
    time::{Duration, Instant},
};

const GRACE: Duration = Duration::from_millis(200);
const TICK: Duration = Duration::from_millis(2);
const OUTPUT_LIMIT: usize = 4096;

fn expired() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "fixed readback helper exceeded its deadline",
    )
}

fn spawn(command: &mut Command) -> io::Result<Child> {
    let parent = unsafe { libc::getpid() };
    // On interruption of preflight or observer, this exact helper must not
    // continue in the retained mount/cgroup after its reader disappears.
    // Check for the parent-death race before exec as well.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    command.stdin(Stdio::null()).spawn()
}

fn stopped(child: &mut Child, deadline: Instant) -> io::Result<ExitStatus> {
    loop {
        if Instant::now() >= deadline {
            return Err(expired());
        }
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        std::thread::sleep(TICK.min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn finish<T>(child: &mut Child, result: io::Result<T>) -> io::Result<T> {
    let Err(reason) = result else { return result };
    if let Err(error) = child
        .kill()
        .and_then(|()| stopped(child, Instant::now() + GRACE))
    {
        return Err(io::Error::other(format!(
            "{reason}; exact readback helper {} kill/reap unconfirmed: {error}",
            child.id()
        )));
    }
    Err(reason)
}

pub(super) fn status(mut command: Command, deadline: Instant) -> io::Result<ExitStatus> {
    super::within(deadline)?;
    let mut child = spawn(command.stdout(Stdio::null()).stderr(Stdio::null()))?;
    let result = stopped(&mut child, deadline);
    finish(&mut child, result)
}

fn nonblocking(fd: i32) -> io::Result<()> {
    let current = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if current < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, current | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn drain(reader: &mut impl Read, target: &mut Vec<u8>) -> io::Result<bool> {
    let mut buf = [0; OUTPUT_LIMIT + 1];
    match reader.read(&mut buf) {
        Ok(0) => Ok(true),
        Ok(n) if target.len() + n <= OUTPUT_LIMIT => {
            target.extend_from_slice(&buf[..n]);
            Ok(false)
        }
        Ok(_) => Err(super::invalid(
            "fixed readback helper exceeded output bound",
        )),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

pub(super) fn output(mut command: Command, deadline: Instant) -> io::Result<Output> {
    super::within(deadline)?;
    let mut child = spawn(command.stdout(Stdio::piped()).stderr(Stdio::piped()))?;
    let result = (|| {
        let mut out = child
            .stdout
            .take()
            .ok_or_else(|| super::invalid("helper stdout absent"))?;
        let mut err = child
            .stderr
            .take()
            .ok_or_else(|| super::invalid("helper stderr absent"))?;
        nonblocking(out.as_raw_fd())?;
        nonblocking(err.as_raw_fd())?;
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let (mut out_eof, mut err_eof) = (false, false);
        while !(out_eof && err_eof) {
            if Instant::now() >= deadline {
                return Err(expired());
            }
            out_eof |= drain(&mut out, &mut stdout)?;
            err_eof |= drain(&mut err, &mut stderr)?;
            if !(out_eof && err_eof) {
                std::thread::sleep(TICK.min(deadline.saturating_duration_since(Instant::now())));
            }
        }
        let status = stopped(&mut child, deadline)?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    })();
    finish(&mut child, result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_helper_success_and_bounded_output() {
        let mut c = Command::new("/usr/bin/printf");
        c.arg("fixture");
        let o = output(c, Instant::now() + Duration::from_secs(1)).unwrap();
        assert!(o.status.success());
        assert_eq!(o.stdout, b"fixture");
        assert!(o.stderr.is_empty());

        let mut c = Command::new("/usr/bin/yes");
        c.arg("fixture");
        let e = output(c, Instant::now() + Duration::from_secs(1)).unwrap_err();
        assert!(e.to_string().contains("exceeded output bound"), "{e}");
    }

    #[test]
    fn timed_out_helper_is_reaped() {
        let mut c = Command::new("/usr/bin/sleep");
        c.arg("5");
        let start = Instant::now();
        let mut child = spawn(&mut c).unwrap();
        let result = stopped(&mut child, start + Duration::from_millis(60));
        assert_eq!(
            finish(&mut child, result).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(child.try_wait().unwrap().is_some());
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
