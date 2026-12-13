//! Runs only locked offline compilation. The Cargo subtree gets no artifact
//! stream or evaluator terminal FD. The selected outer keeper must separately
//! establish the actual linked closure before executing any retained bytes.
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

#[path = "gate_b_worker.rs"]
mod worker;
use worker::{child_scope_empty, invalid};

const LIMIT: u64 = 64 * 1024 * 1024;

pub(super) fn run() -> io::Result<()> {
    worker::enter()?;
    run_cargo(cargo())?;
    child_scope_empty()?;
    let bytes = linked_artifact(Path::new("/target"))?;
    io::stdout().lock().write_all(&bytes)
}

fn cargo() -> Command {
    let mut exact = Command::new("/usr/bin/cargo");
    exact
        .args([
            "test",
            "--manifest-path",
            "/gate-b/evaluator/Cargo.toml",
            "--frozen",
            "--no-run",
            "--test",
            "validated_bundle",
            "--config",
            "source.crates-io.replace-with='gate-b-vendor'",
            "--config",
            "source.gate-b-vendor.directory='/usr/vendor'",
        ])
        .current_dir("/gate-b/evaluator")
        .env_clear()
        .env("CARGO_HOME", "/tmp/cargo-home")
        .env("CARGO_TARGET_DIR", "/target")
        .env("CARGO_PROFILE_TEST_DEBUG", "0")
        .env("RUSTC", "/usr/bin/rustc")
        .env("PATH", "/usr/bin")
        .env("HOME", "/tmp")
        .env("LC_ALL", "C");
    exact
}

fn run_cargo(mut exact: Command) -> io::Result<()> {
    exact
        .stdin(Stdio::null())
        // Both build diagnostics and errors are non-evidence.
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    worker::close_on_exec(&mut exact);
    if !exact.status()?.success() {
        return Err(invalid("Gate B Cargo did not exit normally with zero"));
    }
    Ok(())
}

fn artifact_name(name: &str) -> bool {
    name.strip_prefix("validated_bundle-").is_some_and(|s| {
        s.len() == 16
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn linked_artifact(target: &Path) -> io::Result<Vec<u8>> {
    // The outer keeper mounts /target as a fresh bounded tmpfs; neither the
    // compile inputs nor a Host output path is writable by this subtree.
    // This walk starts only after exact child wait and complete scope absence.
    let debug = target.join("debug");
    let deps = debug.join("deps");
    for directory in [target, &debug, &deps] {
        if !fs::symlink_metadata(directory)?.is_dir() {
            return Err(invalid("Gate B build output directory changed type"));
        }
    }
    let mut found = None;
    for (index, entry) in fs::read_dir(deps)?.enumerate() {
        if index >= 8192 {
            return Err(invalid("Gate B build output directory exceeds bound"));
        }
        let entry = entry?;
        if !entry.file_name().to_str().is_some_and(artifact_name) {
            continue;
        }
        if found.replace(entry.path()).is_some() {
            return Err(invalid("Gate B linked artifact is ambiguous"));
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(found.ok_or_else(|| invalid("Gate B linked artifact is missing"))?)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.nlink() != 1
        || meta.mode() & 0o7022 != 0
        || meta.mode() & 0o100 == 0
        || !(4..=LIMIT).contains(&meta.len())
    {
        return Err(invalid(
            "Gate B linked artifact is not a bounded executable regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() || !bytes.starts_with(b"\x7fELF") {
        return Err(invalid(
            "Gate B linked artifact differs from the expected ELF form",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
#[path = "gate_b_build/tests.rs"]
mod tests;
