use super::*;
use crate::pi_docker::coding::validation::cargo_gate_a::tests::{RUNNER, attempt, fixture, plan};

const BUNDLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../slice-campaign/tests/fixtures/vectors/4a4b1ad328857904b2aa50ecc7a3206d3d0e5962f88b69f3d12b703c33b99d45.bundle"
);

fn bundle_attempt() -> AttemptPins {
    attempt(
        "a8e074d765d94a7e816b7ab49db428fd4a760a9f",
        "17868afbf46ea53715981fce83171001c632b957",
    )
}

fn not_selected(root: &Path, digest: &str) -> LinuxCargoRunner {
    LinuxCargoRunner {
        runtime: root.join("uninstalled-runtime"),
        runner_sha256: digest.into(),
        toolchain_sha256: "2".repeat(64),
        logs: None,
        last_terminal: None,
        spent: false,
    }
}

#[test]
fn command_plans_read_only_inputs_and_namespace_local_output_without_launching() {
    let f = fixture();
    let mut plan = plan(&f).unwrap();
    // This is command construction only, independent of where the test's
    // transient fixture was placed. None of these paths is opened here.
    plan.source_root = PathBuf::from("/isolated/admitted/frozen");
    plan.build_output = PathBuf::from("/isolated/admitted/output");
    let mut runner = not_selected(Path::new("/isolated/admitted"), RUNNER);
    let cmd = runner.command(&plan).unwrap();
    let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(cmd.get_program(), BWRAP);
    for required in [
        "--unshare-all",
        "--disable-userns",
        "--clearenv",
        "--die-with-parent",
    ] {
        assert!(args.contains(&required), "missing {required}");
    }
    assert!(args.windows(3).any(|v| v
        == [
            "--ro-bind",
            "/isolated/admitted/frozen",
            "/isolated/admitted/frozen"
        ]));
    assert!(
        args.windows(2)
            .any(|v| v == ["--tmpfs", "/isolated/admitted/output"])
    );
    assert!(!args.contains(&"--bind"));
    assert_eq!(
        args.split(|s| *s == "--").last().unwrap(),
        [
            "/usr/bin/cargo",
            "test",
            "--locked",
            "--offline",
            "--workspace"
        ]
    );
    runner.toolchain_sha256 = "6".repeat(64);
    assert!(runner.command(&plan).is_err());
}

#[test]
fn prelaunch_refusal_is_durable_and_no_replacement_result_is_possible() {
    let f = fixture();
    // Inert source and baseline. A runner-identity mismatch refuses without
    // opening bwrap, but goes through the real Gate A seal/archive boundary.
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let private = tempfile::tempdir_in(home).unwrap();
    fs::set_permissions(private.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let source = private.path().join("frozen");
    let output = private.path().join("output");
    let dest = private.path().join(bundle_attempt().attempt_id);
    for path in [&source, &output, &dest] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    fs::copy(f.source.join("Cargo.lock"), source.join("Cargo.lock")).unwrap();
    fs::set_permissions(source.join("Cargo.lock"), fs::Permissions::from_mode(0o600)).unwrap();
    let mut runner = not_selected(private.path(), &"8".repeat(64));
    let pin = digest(&fs::read(BUNDLE).unwrap());
    let invoke = |runner: &mut LinuxCargoRunner| {
        run_linux_and_archive(
            bundle_attempt(),
            plan(&f).unwrap().policy,
            &source,
            &output,
            (&File::open(BUNDLE).unwrap(), &pin),
            runner,
            &dest,
        )
    };
    let Err(error) = invoke(&mut runner) else {
        panic!("unexpected successful Gate A");
    };
    assert!(
        error
            .to_string()
            .contains("independently pinned Gate A runner"),
        "{error}"
    );
    let seen: serde_json::Value =
        serde_json::from_slice(&fs::read(dest.join("gate-a-terminal.json")).unwrap()).unwrap();
    assert_eq!(seen["terminal"], json!({"kind":"not_started"}));
    assert!(seen["checked_gate_a_sha256"].is_null());
    assert!(!dest.join("gate-a-result.json").exists());
    let original = fs::read(dest.join("gate-a-intent.json")).unwrap();
    let intent: serde_json::Value = serde_json::from_slice(&original).unwrap();
    let object_dir = dest.join("objects.git");
    assert_eq!(fs::metadata(&object_dir).unwrap().mode() & 0o777, 0o700);
    let store = GitObjectStore {
        git_dir: object_dir,
    };
    let tree = intent["tree"].as_str().unwrap();
    assert_eq!(
        store.run(&["cat-file", "-t", tree], None, b"").unwrap(),
        b"tree\n"
    );
    assert!(invoke(&mut runner).is_err());
    assert_eq!(fs::read(dest.join("gate-a-intent.json")).unwrap(), original);
    assert!(!runner.spent);
}

#[test]
fn checks_inert_terminal_and_rejects_overlong_capture() {
    let run = |path: &str, args: &[&str]| {
        Command::new(path)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut logs = [Vec::new(), Vec::new()];
    let mut child = run("/usr/bin/printf", &["fixture only"]);
    assert_eq!(
        observe(&mut child, Duration::from_secs(3), &mut logs).unwrap(),
        Terminal::Exited { code: 0 }
    );
    assert_eq!(logs[0], b"fixture only");
    assert!(logs[1].is_empty());
    let mut logs = [Vec::new(), Vec::new()];
    let mut child = run(
        "/usr/bin/head",
        &["-c", &(LOG_LIMIT + 1).to_string(), "/dev/zero"],
    );
    let result = observe(&mut child, Duration::from_secs(3), &mut logs);
    let _ = child.kill();
    child.wait().unwrap();
    assert!(result.unwrap_err().to_string().contains("exceeds bound"));
    assert!(logs[0].len() <= LOG_LIMIT);
}

#[test]
fn imports_only_the_pinned_baseline_into_the_private_object_store() {
    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("objects.git");
    let key = bundle_attempt();
    let open = || File::open(BUNDLE).unwrap();
    let bytes = fs::read(BUNDLE).unwrap();
    assert!(
        GitObjectStore::create_from_baseline_bundle(&path, &key, &open(), &"0".repeat(64)).is_err()
    );
    assert!(!path.exists());
    GitObjectStore::create_from_baseline_bundle(&path, &key, &open(), &digest(&bytes)).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o700);
    assert!(
        GitObjectStore::create_from_baseline_bundle(&path, &key, &open(), &digest(&bytes)).is_err()
    );
}
