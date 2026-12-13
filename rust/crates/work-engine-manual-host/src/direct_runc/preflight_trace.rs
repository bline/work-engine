//! Retained phase diagnostics; never an authority or settlement receipt.
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs::File,
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd},
    time::Instant,
};

struct Trace {
    file: File,
    origin: Instant,
    next: u64,
    steps: BTreeMap<&'static str, Instant>,
    source: &'static str,
    sync_edges: bool,
    failed: bool,
}

thread_local! {
    static TRACE: RefCell<Option<Trace>> = const { RefCell::new(None) };
}

pub(super) struct Scope;
impl Drop for Scope {
    fn drop(&mut self) {
        TRACE.with(|slot| slot.replace(None));
    }
}

pub(super) fn start() -> io::Result<Scope> {
    start_stderr("preflight", true)
}

pub(super) fn best_effort(source: &'static str) -> Option<Scope> {
    start_stderr(source, false).ok()
}

pub(super) fn clone_log() -> io::Result<Option<File>> {
    TRACE.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|trace| trace.file.try_clone())
            .transpose()
    })
}

fn start_stderr(source: &'static str, sync_edges: bool) -> io::Result<Scope> {
    // The collector owns the file. Never accept a path or write to the
    // success-only stdout protocol. The execution collector syncs once after
    // its child has returned; per-edge sync on that route could delay effects.
    let fd = unsafe { libc::fcntl(io::stderr().as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    begin_to(unsafe { File::from_raw_fd(fd) }, source, sync_edges)
}

fn begin_to(file: File, source: &'static str, sync_edges: bool) -> io::Result<Scope> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(
            "preflight diagnostics require retained regular stderr",
        ));
    }
    TRACE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_some() {
            return Err(io::Error::other("nested preflight trace"));
        }
        *slot = Some(Trace {
            file,
            origin: Instant::now(),
            next: 0,
            steps: BTreeMap::new(),
            source,
            sync_edges,
            failed: false,
        });
        Ok(Scope)
    })
}

pub(super) fn edge(id: &'static str, finished: Option<bool>) -> io::Result<()> {
    TRACE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(trace) = slot.as_mut() else {
            return Ok(());
        };
        if trace.failed {
            return Ok(());
        }
        let now = Instant::now();
        let (event, began) = match finished {
            None => {
                if trace.steps.insert(id, now).is_some() {
                    return Err(io::Error::other("duplicate open preflight step"));
                }
                ("begin", now)
            }
            Some(ok) => (
                if ok { "ok" } else { "error" },
                trace
                    .steps
                    .remove(id)
                    .ok_or_else(|| io::Error::other("preflight step has no begin"))?,
            ),
        };
        let entry = serde_json::json!({
            "protocol":"direct-runc-phase-trace-v1", "seq":trace.next, "step":id,
            "source":trace.source, "pid":std::process::id(),
            "event":event, "monotonic_us":now.duration_since(trace.origin).as_micros(),
            "step_us":now.duration_since(began).as_micros(),
        });
        trace.next += 1;
        let mut line = serde_json::to_vec(&entry)?;
        line.push(b'\n');
        let result = trace.file.write_all(&line);
        if trace.sync_edges {
            result?;
            trace.file.sync_data()
        } else {
            // Losing diagnostics must not replace a successful effect's
            // return value, drop its child handle, or interfere with cleanup.
            trace.failed = result.is_err();
            Ok(())
        }
    })
}

pub(super) fn step<T>(id: &'static str, read: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    edge(id, None)?;
    let result = read();
    edge(id, Some(result.is_ok()))?;
    result
}

/// Best effort only; use on admitted execution/settlement, never preflight.
pub(super) fn mark(id: &'static str, finished: Option<bool>) {
    let _ = edge(id, finished);
}

pub(super) fn timing<T, E>(id: &'static str, work: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    mark(id, None);
    let result = work();
    mark(id, Some(result.is_ok()));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::{
        fs,
        process::{Command, Stdio},
        time::Duration,
    };

    #[test]
    #[ignore = "only the parent test starts this inert stopped-operation fixture"]
    fn trace_child() {
        let _scope = start().unwrap();
        step("fixture.returned-error", || {
            Err::<(), _>(io::Error::other("fixture negative"))
        })
        .unwrap_err();
        step("fixture.stalled", || -> io::Result<()> {
            loop {
                std::thread::park();
            }
        })
        .unwrap();
    }

    #[test]
    fn traces_are_visible_before_child_is_killed() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "direct_runc::preflight_trace::tests::trace_child",
                "--ignored",
            ])
            .stdout(Stdio::null())
            .stderr(log.reopen().unwrap())
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        let waiting = loop {
            let bytes = fs::read_to_string(log.path()).unwrap();
            if bytes.lines().count() >= 3
                || Instant::now() >= until
                || child.try_wait().unwrap().is_some()
            {
                break bytes;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let _ = child.kill();
        child.wait().unwrap();
        assert_eq!(waiting, fs::read_to_string(log.path()).unwrap());
        let rows: Vec<Value> = waiting
            .lines()
            .map(|row| serde_json::from_str(row).unwrap())
            .collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["step"], "fixture.returned-error");
        assert_eq!(rows[0]["event"], "begin");
        assert_eq!(rows[1]["event"], "error");
        assert_eq!(rows[2]["step"], "fixture.stalled");
        assert_eq!(rows[2]["event"], "begin");
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row["seq"], i);
            assert!(row["step_us"].is_u64());
        }
        assert!(
            rows.windows(2)
                .all(|w| w[0]["monotonic_us"].as_u64() <= w[1]["monotonic_us"].as_u64())
        );
    }
}
