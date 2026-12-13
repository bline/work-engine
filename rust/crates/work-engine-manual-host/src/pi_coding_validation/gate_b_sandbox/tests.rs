use super::*;

fn pin(path: &str) -> FilePin<'_> {
    FilePin {
        path: Path::new(path),
        sha256: "not used by command planning",
    }
}

#[test]
fn phase_profiles_have_only_fixed_cross_boundary_mounts() {
    let runtime = Path::new("/selected/runtime");
    let candidate = Path::new("/keeper/stage/candidate");
    let evaluator = Path::new("/selected/evaluator");
    let build = Phase::Build {
        evaluator,
        evaluator_sha256: "not used by command planning",
        worker: pin("/selected/build-worker"),
    };
    let run = Phase::Run {
        linked: pin("/keeper/linked/validated_bundle"),
        worker: pin("/selected/capture-worker"),
    };
    for (phase, selected, scratch, entry) in [
        (
            &build,
            [
                "/selected/evaluator",
                EVALUATOR,
                "/selected/build-worker",
                BUILD_WORKER,
            ],
            vec!["/tmp", "/target"],
            BUILD_WORKER,
        ),
        (
            &run,
            [
                "/keeper/linked/validated_bundle",
                LINKED,
                "/selected/capture-worker",
                CAPTURE_WORKER,
            ],
            vec!["/scratch"],
            CAPTURE_WORKER,
        ),
    ] {
        let cmd = command(runtime, candidate, phase);
        assert_eq!(cmd.get_program(), BWRAP);
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/")));
        assert_eq!(cmd.get_envs().count(), 0);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        for required in [
            "--unshare-user",
            "--unshare-net",
            "--unshare-pid",
            "--unshare-uts",
            "--unshare-ipc",
            "--unshare-cgroup",
            "--disable-userns",
            "--assert-userns-disabled",
            "--as-pid-1",
            "--die-with-parent",
            "--clearenv",
        ] {
            assert!(args.contains(&required), "missing {required}");
        }
        for required in [
            ["--uid", "65534"],
            ["--gid", "65534"],
            ["--cap-drop", "ALL"],
            ["--remount-ro", "/proc"],
            ["--remount-ro", "/"],
        ] {
            assert!(args.windows(2).any(|v| v == required));
        }
        let mounts: Vec<_> = args
            .windows(3)
            .filter(|s| s[0] == "--ro-bind")
            .map(|s| &s[1..])
            .collect();
        assert_eq!(
            mounts,
            [
                &["/selected/runtime", "/usr"][..],
                &["/keeper/stage/candidate", CANDIDATE],
                &selected[0..2],
                &selected[2..4],
            ]
        );
        let writes: Vec<_> = args
            .windows(2)
            .filter(|s| s[0] == "--tmpfs")
            .map(|s| s[1])
            .collect();
        assert_eq!(writes, scratch);
        for forbidden in [
            "--bind",
            "--share-net",
            "--inherit-fd",
            "--unshare-cgroup-try",
            "--preserve-fds",
            "--setenv",
        ] {
            assert!(!args.contains(&forbidden), "unexpected {forbidden}");
        }
        assert_eq!(args.split(|s| *s == "--").next_back().unwrap(), [entry]);
    }
}

#[test]
fn effect_entry_refuses_every_unfixed_ingress_before_opening_owner() {
    for args in [
        vec![],
        vec!["--help"],
        vec!["build", "/candidate"],
        vec!["run", "alternate-executable"],
        vec!["prepare-integrity", "other-attempt"],
    ] {
        let err = effect_entry(args.into_iter().map(std::ffi::OsString::from)).unwrap_err();
        assert!(err.to_string().contains("without one fixed phase verb"));
    }
}

#[test]
fn unprivileged_effect_entry_refuses_all_supported_verbs() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    for verb in ["prepare-integrity", "build", "run"] {
        // Must not open the Campaign owner or run a process.
        assert!(effect_entry([std::ffi::OsString::from(verb)].into_iter()).is_err());
    }
}

#[test]
fn host_paths_cannot_overlap_or_substitute_special_roots() {
    let check = |paths: &[&str]| disjoint(&paths.iter().map(Path::new).collect::<Vec<_>>());
    assert!(
        check(&[
            "/selected/runtime-a",
            "/selected/runtime-b",
            "/keeper/candidate"
        ])
        .is_ok()
    );
    for wrong in [
        "/",
        "/keeper",
        "/keeper/candidate/artifact",
        "/dev/fd/3",
        "/sys/kernel",
        "/proc/self/fd/3",
        "/keeper/./other",
        "relative",
    ] {
        assert!(
            check(&["/keeper/candidate", wrong]).is_err(),
            "accepted {wrong}"
        );
    }
}

// An actual inert subprocess exercises outer pipe/wait handling without
// starting bwrap, installing authority, or invoking a selected worker.
fn fixture(script: &str) -> Child {
    Command::new("/bin/sh")
        .args(["-c", script])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn collects_both_exact_streams_only_after_wait_and_eof() {
    let mut child = fixture("printf term; printf 'not a terminal' >&2");
    let captured = collect(&mut child, Duration::from_secs(2), 4).unwrap();
    assert_eq!(captured.stdout, b"term");
    assert_eq!(captured.stderr, b"not a terminal");
    assert_eq!(child.try_wait().unwrap().unwrap().code(), Some(0));

    for wrong in [
        "printf 'lookalike' >&2",
        "printf term; exit 1",
        "printf term; kill -TERM $$",
        "printf 'over limit'",
    ] {
        let mut child = fixture(wrong);
        assert!(collect(&mut child, Duration::from_secs(2), 4).is_err());
        assert!(child.try_wait().unwrap().is_some());
    }
}

#[test]
fn eof_without_wait_does_not_establish_settlement() {
    let mut child = fixture("printf term; exec 1>&- 2>&-; while :; do :; done");
    assert!(collect(&mut child, Duration::from_millis(100), 4).is_err());
    assert!(child.try_wait().unwrap().is_some());
}
