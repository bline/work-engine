//! The selected runner installs this worker as PID 1 in a new PID namespace.
//! Only the fixed, separately linked feature executable inherits the terminal
//! writer. An empty child scope after reaping (including adopted children),
//! EOF, and ordinary exit zero are all necessary for raw capture readback.
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[path = "gate_b_worker.rs"]
mod worker;
use worker::{child_scope_empty, invalid, syscall};

const EXECUTABLE: &str = "/gate-b/validated_bundle";
const CAP: usize = 1024 * 1024;
const LIMIT: Duration = Duration::from_secs(120);

pub(super) fn run() -> io::Result<()> {
    worker::enter()?;
    let mut exact = Command::new(EXECUTABLE);
    exact
        .args([
            "--exact",
            "exact_label_relation_and_provenance_on_real_validated_bundles",
            "--test-threads=1",
        ])
        .current_dir("/gate-b")
        .env_clear()
        .env("A11_FIXTURE_ROOT", "/scratch")
        .env("A11_GIT", "/usr/bin/git")
        .env("PATH", "/usr/bin")
        .env("LC_ALL", "C");
    let (mut child, terminal) = spawn(exact)?;
    // On error, returning from the PID 1 entry terminates the namespace. It
    // issues no record, even if the outer keeper can confirm later cleanup.
    let bytes = observe(&mut child, terminal, LIMIT)?;
    child_scope_empty()?;
    io::stdout().lock().write_all(&bytes)
}

fn spawn(mut exact: Command) -> io::Result<(Child, File)> {
    let mut fds = [-1; 2];
    // SAFETY: pipe2 fills two owned FDs. Only the read endpoint is made
    // nonblocking; writes inside the evaluator retain ordinary pipe behavior.
    syscall(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) })?;
    let (read, write) = unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
    let flags = unsafe { libc::fcntl(read.as_raw_fd(), libc::F_GETFL) };
    syscall(flags)?;
    syscall(unsafe { libc::fcntl(read.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
    let fd = unsafe { libc::fcntl(write.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 4) };
    syscall(fd)?;
    let child_end = unsafe { File::from_raw_fd(fd) };
    drop(write);
    exact
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    worker::close_on_exec(&mut exact);
    // SAFETY: this runs after marking extra FDs close-on-exec. dup2 restores
    // only FD3; its source is an owned FD kept live through spawn.
    unsafe { exact.pre_exec(move || syscall(libc::dup2(child_end.as_raw_fd(), 3))) };
    let child = exact.spawn()?;
    drop(exact); // the keeper no longer holds any terminal writer
    Ok((child, read))
}

fn observe(child: &mut Child, mut read: File, limit: Duration) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + limit;
    let mut bytes = Vec::new();
    let mut buf = [0u8; 16384];
    let mut eof = false;
    loop {
        let time = deadline.saturating_duration_since(Instant::now());
        if time.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if let Some(status) = child.try_wait()? {
            if status.code() != Some(0) {
                return Err(invalid("evaluator did not exit normally with zero"));
            }
            if eof {
                return if bytes.is_empty() {
                    Err(invalid("evaluator terminal absent"))
                } else {
                    Ok(bytes)
                };
            }
        }
        let mut poll = libc::pollfd {
            fd: if eof { -1 } else { read.as_raw_fd() },
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: valid pollfd for this call; a negative fd just waits one tick.
        if unsafe { libc::poll(&raw mut poll, 1, time.as_millis().clamp(1, 20) as i32) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if poll.revents != 0 {
            match read.read(&mut buf) {
                Ok(0) => eof = true,
                Ok(n) if bytes.len() + n <= CAP => bytes.extend_from_slice(&buf[..n]),
                Ok(_) => return Err(invalid("evaluator terminal exceeds bound")),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
#[path = "gate_b_capture/tests.rs"]
mod tests;
