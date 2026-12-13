use super::*;

// Actual unprivileged processes using this same test binary. No launcher,
// namespace, selected evaluator, Cargo subprocess, or real export is used.
#[test]
fn child_fixture() {
    let Ok(mode) = std::env::var("A11_CAPTURE_FIXTURE") else {
        return;
    };
    if mode == "scope" {
        child_scope_empty().unwrap();
        let (mut child, read) = spawn(fixture("wait")).unwrap();
        assert!(child_scope_empty().is_err());
        drop(read);
        child.kill().unwrap();
        child.wait().unwrap();
        child_scope_empty().unwrap();
        return;
    }
    // SAFETY: the test worker receives FD3 from spawn and adopts it once.
    let mut terminal = unsafe { File::from_raw_fd(3) };
    match mode.as_str() {
        "terminal" => terminal.write_all(b"{\"source\":\"fd3\"}\n").unwrap(),
        "stdout" => println!("{{\"source\":\"stdout\"}}"),
        "failed" => {
            terminal.write_all(b"{\"source\":\"fd3\"}\n").unwrap();
            std::process::exit(31);
        }
        "oversized" => {
            let _ = terminal.write_all(&vec![b'x'; CAP + 1]);
        }
        "wait" => loop {
            std::thread::park();
        },
        _ => panic!("unexpected synthetic mode"),
    }
}

fn fixture(mode: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "linux::tests::child_fixture", "--nocapture"])
        .env_clear()
        .env("A11_CAPTURE_FIXTURE", mode);
    command
}

fn capture(mode: &str, limit: Duration) -> io::Result<Vec<u8>> {
    let (mut child, pipe) = spawn(fixture(mode))?;
    let result = observe(&mut child, pipe, limit);
    if child.try_wait()?.is_none() {
        let _ = child.kill();
        child.wait()?;
    }
    result
}

#[test]
fn only_fd3_in_exact_successful_child_is_captured() {
    let limit = Duration::from_secs(5);
    assert_eq!(
        capture("terminal", limit).unwrap(),
        b"{\"source\":\"fd3\"}\n"
    );
    assert_eq!(
        capture("stdout", limit).unwrap_err().to_string(),
        "evaluator terminal absent"
    );
    assert_eq!(
        capture("failed", limit).unwrap_err().to_string(),
        "evaluator did not exit normally with zero"
    );
    assert_eq!(
        capture("oversized", limit).unwrap_err().to_string(),
        "evaluator terminal exceeds bound"
    );
    assert_eq!(
        capture("wait", Duration::from_millis(250))
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
}

#[test]
fn living_child_blocks_scope_settlement() {
    assert!(fixture("scope").status().unwrap().success());
}
