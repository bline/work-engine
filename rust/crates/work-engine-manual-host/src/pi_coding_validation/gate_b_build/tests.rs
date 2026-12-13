use super::*;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;

#[test]
fn cargo_child_fixture() {
    if std::env::var_os("GATE_B_BUILD_FD_FIXTURE").is_none() {
        return;
    }
    for fd in [3, 180] {
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
    }
    assert_eq!(
        fs::read_link("/proc/self/fd/1").unwrap(),
        Path::new("/dev/null")
    );
}

#[test]
fn build_child_cannot_inherit_artifact_stdout_or_extra_descriptors() {
    let mut fixture = Command::new(std::env::current_exe().unwrap());
    fixture
        .args([
            "--exact",
            "linux::tests::cargo_child_fixture",
            "--nocapture",
        ])
        .env_clear()
        .env("GATE_B_BUILD_FD_FIXTURE", "1");
    let file = File::open("/dev/null").unwrap();
    let distinct = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 181) };
    assert!(distinct >= 181);
    let distinct = unsafe { File::from_raw_fd(distinct) };
    // Insert live extras in the child as if leaked by a parent. The real
    // worker's close-on-exec hook must neutralize both before the fixture.
    unsafe {
        fixture.pre_exec(move || {
            for fd in [3, 180] {
                if libc::dup2(distinct.as_raw_fd(), fd) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    run_cargo(fixture).unwrap();
}

#[test]
fn fixed_build_command_is_frozen_and_cannot_run_feature() {
    let cmd = cargo();
    let args: Vec<_> = cmd.get_args().map(|x| x.to_str().unwrap()).collect();
    assert_eq!(cmd.get_program(), "/usr/bin/cargo");
    assert_eq!(
        cmd.get_current_dir().unwrap(),
        Path::new("/gate-b/evaluator")
    );
    assert_eq!(
        &args[..7],
        [
            "test",
            "--manifest-path",
            "/gate-b/evaluator/Cargo.toml",
            "--frozen",
            "--no-run",
            "--test",
            "validated_bundle"
        ]
    );
    assert!(
        cmd.get_envs()
            .all(|(key, _)| !key.to_string_lossy().starts_with("A11_"))
    );
}

#[test]
fn artifact_requires_unambiguous_elf_and_rejects_linked_output() {
    let t = tempfile::tempdir().unwrap();
    let deps = t.path().join("debug/deps");
    fs::create_dir_all(&deps).unwrap();
    assert!(linked_artifact(t.path()).is_err());
    let binary = deps.join("validated_bundle-0000000000000001");
    fs::write(&binary, b"\x7fELFfixture").unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(deps.join("validated_bundle-0000000000000001.d"), b"not ELF").unwrap();
    assert_eq!(linked_artifact(t.path()).unwrap(), b"\x7fELFfixture");
    let extra = deps.join("validated_bundle-0000000000000002");
    fs::hard_link(&binary, &extra).unwrap();
    assert!(linked_artifact(t.path()).is_err());
    fs::remove_file(extra).unwrap();
    let elsewhere = t.path().join("elsewhere");
    fs::rename(&binary, &elsewhere).unwrap();
    fs::hard_link(&elsewhere, &binary).unwrap();
    assert!(linked_artifact(t.path()).is_err());
    fs::remove_file(&binary).unwrap();
    symlink(&elsewhere, &binary).unwrap();
    assert!(linked_artifact(t.path()).is_err());
    fs::remove_dir_all(&deps).unwrap();
    symlink(t.path(), deps).unwrap();
    assert!(linked_artifact(t.path()).is_err());
}
