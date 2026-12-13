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
        fixture_runtime_uid: None,
        logs: None,
        last_terminal: None,
        spent: false,
    }
}

#[cfg(feature = "direct-runc-experiment")]
#[test]
fn hosted_dispatch_document_checks_exact_policy_before_resource_access() {
    let policy = plan(&fixture()).unwrap().policy;
    let digest = policy.digest().unwrap();
    // Neither path exists or is opened by the parser.
    let document = json!({
        "schema":1, "policy":policy, "runtime":"/not-installed/runtime",
        "baseline_bundle":"/not-installed/baseline.bundle", "baseline_bundle_sha256":"a".repeat(64)
    });
    let parse =
        |doc: &serde_json::Value, pin: &str| HostedGateASelection::parse(&doc.to_string(), pin);
    assert!(parse(&document, &digest).is_ok());
    assert!(parse(&document, &"b".repeat(64)).is_err());
    for (field, value) in [
        ("schema", json!(2)),
        ("runtime", json!("/not-installed/../runtime")),
        ("baseline_bundle", json!("relative.bundle")),
        ("baseline_bundle_sha256", json!("not a digest")),
        ("export", json!(true)),
    ] {
        let mut crossed = document.clone();
        crossed[field] = value;
        assert!(parse(&crossed, &digest).is_err(), "accepted {field}");
    }
    let mut timeout = document;
    timeout["policy"]["timeout_seconds"] = json!(901);
    let policy: CargoPolicy = serde_json::from_value(timeout["policy"].clone()).unwrap();
    assert!(parse(&timeout, &policy.digest().unwrap()).is_err());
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
    assert!(
        args.windows(5)
            .any(|v| v == ["--dir", "/bin", "--symlink", "../usr/bin/sh", "/bin/sh"])
    );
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
    let source = std::mem::replace(&mut plan.source_root, PathBuf::from("/bin/admitted/frozen"));
    assert!(runner.command(&plan).is_err());
    plan.source_root = source;
    let output = std::mem::replace(
        &mut plan.build_output,
        PathBuf::from("/bin/admitted/output"),
    );
    assert!(runner.command(&plan).is_err());
    plan.build_output = output;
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
    let dest = private.path().join(bundle_attempt().attempt_id);
    for path in [&source, &dest] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    fs::copy(f.source.join("Cargo.lock"), source.join("Cargo.lock")).unwrap();
    fs::set_permissions(source.join("Cargo.lock"), fs::Permissions::from_mode(0o600)).unwrap();
    let mut runner = not_selected(private.path(), &"8".repeat(64));
    let (bundle, frozen_pin, tree) = freeze_fixture(private.path(), &source);
    let pin = digest(&fs::read(BUNDLE).unwrap());
    let invoke = |runner: &mut LinuxCargoRunner| {
        run_linux_and_archive(
            bundle_attempt(),
            plan(&f).unwrap().policy,
            (&File::open(BUNDLE).unwrap(), &pin),
            (&bundle, &frozen_pin, &tree),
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

#[cfg(feature = "direct-runc-experiment")]
#[test]
fn hosted_gate_a_materializes_only_the_independent_path_mode_byte_projection() {
    let f = fixture();
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let private = tempfile::tempdir_in(home).unwrap();
    fs::set_permissions(private.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let source = private.path().join("observer-frozen");
    let output = |label| private.path().join(label).join(bundle_attempt().attempt_id);
    // Recursive DirBuilder applies its mode to the leaf, not all parents.
    for path in [
        &source,
        &private.path().join("first"),
        &private.path().join("crossed"),
        &output("first"),
        &output("crossed"),
    ] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    fs::copy(f.source.join("Cargo.lock"), source.join("Cargo.lock")).unwrap();
    fs::set_permissions(source.join("Cargo.lock"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(source.join("made"), b"bytes without trailing newline").unwrap();
    fs::set_permissions(source.join("made"), fs::Permissions::from_mode(0o700)).unwrap();

    // Compute the test's immutable projection separately from the actual
    // direct-runc snapshot adapter and compare its materialized Git tree.
    let expected = GitObjectStore::create(&private.path().join("oracle.git"))
        .unwrap()
        .seal(&source)
        .unwrap();
    let projection = inventory_digest(&expected.files).unwrap();
    let source = File::open(&source).unwrap();
    let pin = digest(&fs::read(BUNDLE).unwrap());
    let prepare = |label| {
        prepare_hosted(
            bundle_attempt(),
            plan(&f).unwrap().policy,
            (&File::open(BUNDLE).unwrap(), &pin),
            (&source, &projection),
            &output(label),
        )
    };
    let prepared = prepare("first").unwrap();
    assert_eq!(prepared.sealed, expected);
    assert!(
        prepare("first").is_err(),
        "attempt cannot be prepared twice"
    );
    fs::set_permissions(
        private.path().join("observer-frozen/made"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    assert!(
        prepare("crossed")
            .unwrap_err()
            .to_string()
            .contains("observer")
    );
    assert!(!output("crossed").join("gate-a-intent.json").exists());
    assert!(!output("crossed").join("objects.git").exists());
}

fn freeze_fixture(root: &Path, source: &Path) -> (File, String, String) {
    let store = GitObjectStore::create(&root.join("fixture.git")).unwrap();
    let tree = store.seal(source).unwrap().tree;
    let commit = store
        .oid(
            &[
                "-c",
                "user.name=Sandbox fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit-tree",
                &tree,
                "-m",
                "disposable Gate A source",
            ],
            None,
            b"",
        )
        .unwrap();
    store
        .run(&["update-ref", "refs/heads/fixture", &commit], None, b"")
        .unwrap();
    let path = root.join("freeze.bundle");
    store
        .run(
            &[
                "bundle",
                "create",
                path.to_str().unwrap(),
                "refs/heads/fixture",
            ],
            None,
            b"",
        )
        .unwrap();
    (
        File::open(&path).unwrap(),
        digest(&fs::read(path).unwrap()),
        tree,
    )
}

#[test]
#[ignore = "explicit disposable runtime closure required; no installed selection"]
fn real_disposable_cargo_freeze_run_archive() {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let work = tempfile::tempdir_in(&home).unwrap();
    fs::set_permissions(work.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let source = work.path().join("mutable-fixture");
    let dest = work.path().join(bundle_attempt().attempt_id);
    for path in [&source, &dest] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let manifest = b"[package]\nname = \"isolated-check\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n";
    let lock = b"version = 4\n[[package]]\nname = \"isolated-check\"\nversion = \"0.1.0\"\n";
    let original = b"pub fn value() -> u8 { 1 }\n";
    fs::write(source.join("Cargo.toml"), manifest).unwrap();
    fs::write(source.join("Cargo.lock"), lock).unwrap();
    fs::write(source.join("lib.rs"), original).unwrap();
    let (bundle, frozen_pin, tree) = freeze_fixture(work.path(), &source);
    fs::write(
        source.join("lib.rs"),
        b"compile_error!(\"mutable source must not be consumed\");",
    )
    .unwrap();

    let runtime = PathBuf::from(std::env::var_os("WE_GATE_A_FIXTURE_RUNTIME").unwrap());
    let uid = unsafe { libc::geteuid() };
    let runner_sha256 = crate::file_digest_within(Path::new(BWRAP), None, 1024 * 1024).unwrap();
    let toolchain_sha256 = runtime_digest(&runtime, uid).unwrap();
    let mut runner = LinuxCargoRunner {
        runtime,
        runner_sha256: runner_sha256.clone(),
        toolchain_sha256: toolchain_sha256.clone(),
        fixture_runtime_uid: Some(uid),
        logs: None,
        last_terminal: None,
        spent: false,
    };
    let policy = CargoPolicy {
        argv: ["cargo", "check", "--locked", "--offline"]
            .map(str::to_owned)
            .into(),
        env: [
            ("PATH", "/usr/bin"),
            ("HOME", "/tmp"),
            ("CARGO_HOME", "/tmp/cargo"),
            ("RUSTC", "/usr/bin/rustc"),
        ]
        .map(|(k, v)| (k.into(), v.into()))
        .into(),
        runner_sha256,
        toolchain_sha256,
        lockfile_path: "Cargo.lock".into(),
        lockfile_sha256: digest(lock),
        timeout_seconds: 30,
    };
    #[cfg(feature = "offline-qualification-fixture")]
    let policy_pin = policy.digest().unwrap();
    let pin = digest(&fs::read(BUNDLE).unwrap());
    let result = run_linux_and_archive(
        bundle_attempt(),
        policy,
        (&File::open(BUNDLE).unwrap(), &pin),
        (&bundle, &frozen_pin, &tree),
        &mut runner,
        &dest,
    );
    let stderr = fs::read_to_string(dest.join("gate-a-stderr")).unwrap_or_default();
    assert!(result.is_ok(), "{result:?}\n{stderr}");
    let checked = result.unwrap();
    assert_eq!(fs::read(dest.join("source/lib.rs")).unwrap(), original);
    assert_eq!(fs::read_dir(dest.join("output")).unwrap().count(), 0);
    assert_eq!(
        fs::read(dest.join("gate-a-result.json")).unwrap(),
        checked.record()
    );
    let terminal = fs::read_to_string(dest.join("gate-a-terminal.json")).unwrap();
    eprintln!("disposable frozen tree {tree}; terminal {terminal}\n{stderr}");
    #[cfg(feature = "offline-qualification-fixture")]
    {
        use slice_campaign::subject_binding::{
            ControlledExportPins, GateACustody, GateACustodyRead, check_gate_a,
            materialize_controlled_export,
        };
        struct LocalArchive<'a>(&'a Path);
        impl GateACustody for LocalArchive<'_> {
            fn read_gate_a(
                &self,
                attempt: &AttemptPins,
            ) -> slice_campaign::Result<GateACustodyRead> {
                assert_eq!(attempt, &bundle_attempt());
                Ok(GateACustodyRead {
                    record: fs::read(self.0.join("gate-a-result.json")).unwrap(),
                })
            }
        }
        let pins = ControlledExportPins {
            repository: dest.join("objects.git"),
            attempt: bundle_attempt(),
            cargo_policy_sha256: policy_pin,
        };
        let gate = check_gate_a(&pins, &LocalArchive(&dest)).unwrap();
        let export = materialize_controlled_export(&pins, gate).unwrap();
        assert_eq!(export.gate_a_digest(), checked.digest());
        assert_eq!(export.tree(), tree);
        eprintln!(
            "disposable checked export {}; parent {}; patch {}",
            export.commit(),
            export.parent(),
            export.task_patch_digest()
        );
    }
    // Only the explicit test can copy synthetic evidence to a new retained
    // directory. Nothing here selects a protected keeper or installs a route.
    if let Some(path) = std::env::var_os("WE_GATE_A_FIXTURE_ARCHIVE") {
        let path = PathBuf::from(path);
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let dir = File::open(&path).unwrap();
        for name in [
            "gate-a-intent.json",
            "gate-a-result.json",
            "gate-a-terminal.json",
            "gate-a-stdout",
            "gate-a-stderr",
        ] {
            write_member(&dir, name, &fs::read(dest.join(name)).unwrap()).unwrap();
        }
    }
}

// Private qualification harness; never included in the deployment source delta.
#[test]
#[ignore = "explicit ordinary public baseline qualification only"]
fn offline_exact_baseline_split_through_candidate_linux_runner() {
    let path = |key| PathBuf::from(std::env::var_os(key).unwrap());
    let uid = unsafe { libc::geteuid() };
    assert_eq!(uid, 1000);
    let root = path("WE_GATE_A_OFFLINE_ROOT");
    custody_dir(&root, uid).unwrap();
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    let source = path("WE_GATE_A_OFFLINE_SOURCE");
    let runtime = path("WE_GATE_A_OFFLINE_RUNTIME");
    let output = root.join("empty-build-output");
    fs::DirBuilder::new().mode(0o700).create(&output).unwrap();
    let policy: CargoPolicy =
        serde_json::from_slice(&fs::read(path("WE_GATE_A_OFFLINE_POLICY")).unwrap()).unwrap();
    assert_eq!(
        policy.digest().unwrap(),
        "82fa3f8e7ad68170a5adc9ff26742ea128b432cbd61648d621681e7a052d394f"
    );
    let mut runner = LinuxCargoRunner {
        runtime,
        runner_sha256: policy.runner_sha256.clone(),
        toolchain_sha256: policy.toolchain_sha256.clone(),
        fixture_runtime_uid: Some(uid),
        logs: None,
        last_terminal: None,
        spent: false,
    };
    let store = GitObjectStore::create(&root.join("objects.git")).unwrap();
    let started = Instant::now();
    let plan = CargoGateAPlan::new(bundle_attempt(), policy, &source, &output, &store).unwrap();
    assert_eq!(plan.sealed.tree, "265559b812969313b7bc84211da6192ea9ea22ab");
    assert_eq!(plan.sealed.files.len(), 27149);
    let inventory_sha256 = inventory_digest(&plan.sealed.files).unwrap();
    let seal_seconds = started.elapsed().as_secs_f64();
    let command = runner.command(&plan).unwrap();
    let argv: Vec<_> = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|s| s.to_str().unwrap())
        .collect();
    let start = Instant::now();
    let observation = runner.run_once(&plan);
    let terminal = match &observation.terminal {
        Terminal::Exited { code } => json!({"kind":"exited", "code":code}),
        Terminal::Signaled { signal } => json!({"kind":"signaled", "signal":signal}),
        Terminal::TimedOut => json!({"kind":"timed_out"}),
        Terminal::Unknown { reason } => json!({"kind":"unknown", "reason":reason}),
    };
    let elapsed_seconds = start.elapsed().as_secs_f64();
    let dir = File::open(&root).unwrap();
    let mut streams = [Vec::new(), Vec::new()];
    if let Some(seen) = runner.logs.take() {
        streams = seen;
    }
    write_member(&dir, "cargo.stdout", &streams[0]).unwrap();
    write_member(&dir, "cargo.stderr", &streams[1]).unwrap();
    write_member(&dir, "runner-observation.json", &serde_json::to_vec(&json!({
        "scope": "offline exact public baseline; ordinary fixture UID; no hosted dispatch or live Gate",
        "effective_uid": uid,
        "source_tree": plan.sealed.tree,
        "source_members": plan.sealed.files.len(),
        "source_inventory_sha256": inventory_sha256,
        "policy_semantic_sha256": plan.policy_sha256,
        "runtime_sha256": plan.policy.toolchain_sha256,
        "bwrap_sha256": plan.policy.runner_sha256,
        "argv": argv,
        "env": observation.env,
        "terminal": terminal,
        "builder_output_host_path_stayed_empty": fs::read_dir(output).unwrap().count() == 0,
        "expected_mount_read_only_and_exit_zero": observation.source_read_only,
        "seal_seconds": seal_seconds,
        "runner_seconds_including_preflight": elapsed_seconds,
        "stdout_sha256": observation.stdout_sha256,
        "stderr_sha256": observation.stderr_sha256
    })).unwrap()).unwrap();
    assert_eq!(runner.last_terminal, Some(Terminal::Exited { code: 0 }));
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

// Private check in the unissued candidate. This is a separate test, not a way
// to make the offline cold entry return early. It cannot select a runner.
#[test]
#[ignore = "engineering host public source projection only; never cold evidence"]
fn unissued_integrated_public_seal_only() {
    assert_eq!(unsafe { libc::getuid() }, 1000);
    assert_eq!(unsafe { libc::geteuid() }, 1000);
    let leaf = std::env::var("WE_UNISSUED_SEAL_CHECK").unwrap();
    assert!(matches!(leaf.as_str(), "verified" | "nonempty-control"));
    let parent = Path::new("/home/bline/live01-batch-driver.UEGtchxj/run");
    custody_dir(parent, 1000).unwrap();
    let root = parent.join(leaf);
    custody_dir(&root, 1000).unwrap();
    assert!(fs::read_dir(&root).unwrap().next().is_none(), "seal-only root not empty");
    let source = Path::new("/home/bline/cbm-work/a11-capacity-successor.z6vmLtl6/public-seed");
    let raw = fs::read("/home/bline/cbm-work/a11h-live-01-qual-packet.x1L7Bnfq/cd/cold/cargo-policy.candidate.json").unwrap();
    assert_eq!(crate::digest(&raw), "e8c0b09a9b9d3d1408b2f3fe49d76c07895a63e967cd692773a500dca646b578");
    let policy: CargoPolicy = serde_json::from_slice(&raw).unwrap();
    let policy_digest = policy.digest().unwrap();
    assert_eq!(policy_digest, "82fa3f8e7ad68170a5adc9ff26742ea128b432cbd61648d621681e7a052d394f");
    assert_eq!(policy.timeout_seconds, 900);
    let output = root.join("empty-build-output");
    fs::DirBuilder::new().mode(0o700).create(&output).unwrap();
    let store = GitObjectStore::create(&root.join("objects.git")).unwrap();
    let plan = CargoGateAPlan::new(bundle_attempt(), policy, source, &output, &store).unwrap();
    assert_eq!(plan.sealed.tree, "265559b812969313b7bc84211da6192ea9ea22ab");
    assert_eq!(plan.sealed.files.len(), 27149);
    let inventory = inventory_digest(&plan.sealed.files).unwrap();
    assert_eq!(inventory, "9d3fee0da7c5c32e94acc7c86d19b793149f2171032f1e2fe74c71be78610ed9");
    assert!(fs::read_dir(&output).unwrap().next().is_none());
    println!("UNISSUED_PUBLIC_SEAL {}", json!({
        "scope": "integrated-plan-source-only", "tree": plan.sealed.tree,
        "members": plan.sealed.files.len(), "inventory_sha256": inventory,
        "policy_sha256": policy_digest, "runner_invoked": false
    }));
}

fn unissued_batch_root(case: &str) -> PathBuf {
    assert_eq!(unsafe { libc::getuid() }, 1000);
    assert_eq!(unsafe { libc::geteuid() }, 1000);
    let parent = Path::new("/home/bline/live01-batch-driver.UEGtchxj/run");
    custody_dir(parent, 1000).unwrap();
    let root = parent.join(case);
    custody_dir(&root, 1000).unwrap();
    root
}

fn open_capture_count() -> usize {
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|p| fs::read_link(p.ok()?.path()).ok())
        .filter(|p| p.to_string_lossy().contains("memfd:a11h-public-blob"))
        .count()
}

#[test]
#[ignore = "unissued ordinary engineering host FD and framing fixtures"]
fn unissued_batch_fd_contract() {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    let root = unissued_batch_root("fd-contract");
    assert!(fs::read_dir(&root).unwrap().next().is_none());
    assert_eq!(open_capture_count(), 0);
    let mut file = GitObjectStore::captured_fd(b"sealed\0fixture").unwrap();
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    let required = libc::F_SEAL_EXEC
        | libc::F_SEAL_SEAL
        | libc::F_SEAL_WRITE
        | libc::F_SEAL_SHRINK
        | libc::F_SEAL_GROW;
    assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
    assert!(seals >= 0 && seals & required == required);
    assert_eq!(
        file.metadata().unwrap().permissions().mode() & 0o7777,
        0o400
    );
    assert!(
        file.set_permissions(fs::Permissions::from_mode(0o500))
            .is_err()
    );
    assert!(file.write_all(b"!").is_err());
    assert!(file.set_len(1).is_err());
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"sealed\0fixture");
    // A separately exec'd ordinary peer must not inherit the parent's capture.
    let peer = Command::new("/usr/bin/timeout").args(["--kill-after=1s", "5s",
        "/usr/bin/python3", "-IB", "-c",
        "import os\nfor n in os.listdir('/proc/self/fd'):\n try: p=os.readlink('/proc/self/fd/'+n)\n except FileNotFoundError: continue\n assert 'memfd:a11h-public-blob' not in p"])
        .env_clear().stdin(Stdio::null()).status().unwrap();
    assert!(peer.success());
    drop(file);
    let a = "a".repeat(40);
    let b = "b".repeat(64);
    for (s, n) in [(format!("{a}\n{a}\n"), 2), (format!("{b}\n"), 1)] {
        assert_eq!(
            GitObjectStore::group_reply(s.as_bytes(), n).unwrap().len(),
            n
        );
    }
    for (s, n) in [
        (a.clone(), 1),
        (format!("{a}\n"), 2),
        (format!("{a}\r\n"), 1),
        (format!("{a}\n{b}\n"), 2),
        (format!("{a}\n\n"), 1),
        (format!("{a}\n"), 0),
        (format!("{}\n", "A".repeat(40)), 1),
        (format!("{a}\n"), 33),
        ("0".repeat(66), 1),
    ] {
        assert!(GitObjectStore::group_reply(s.as_bytes(), n).is_err());
    }
    assert!(GitObjectStore::group_reply(&[0xff, b'\n'], 1).is_err());
    let absent = GitObjectStore {
        git_dir: root.join("absent.git"),
    };
    let too_many = [&b""[..]; 33];
    let large = vec![0_u8; GitObjectStore::GROUP_BYTES + 1];
    for group in [&too_many[..], &[][..], &[large.as_slice()][..]] {
        assert!(
            absent
                .write_group(group)
                .unwrap_err()
                .to_string()
                .contains("outside bounds")
        );
    }
    assert!(
        absent
            .write_group(&[b"a", b"b"])
            .unwrap_err()
            .to_string()
            .contains("batched durable Git write failed")
    );
    assert_eq!(open_capture_count(), 0);
    assert!(fs::read_dir(&root).unwrap().next().is_none());
}

#[test]
#[ignore = "unissued public store fixtures; no runner or cold entry"]
fn unissued_batch_store_fixture() {
    let case = std::env::var("WE_UNISSUED_BATCH_FIXTURE").unwrap();
    let format = match case.as_str() {
        "fresh-sha1" | "packed-sha1" | "limit24" => "sha1",
        "fresh-sha256" | "packed-sha256" => "sha256",
        _ => panic!("unknown public store fixture"),
    };
    let root = unissued_batch_root(&case);
    let source = root.join("source");
    custody_dir(&source, 1000).unwrap();
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    let db = root.join("objects.git");
    let store = GitObjectStore::create_with_format(&db, format).unwrap();
    if case.starts_with("packed-") {
        // Seed one matching packed blob, no imported refs or alternate database.
        let id = store
            .oid(
                &["hash-object", "-w", "--no-filters", "--stdin"],
                None,
                b"packed public fixture\n",
            )
            .unwrap();
        let pack = db.join("objects/pack/pack");
        let pack_id = store
            .oid(
                &["pack-objects", pack.to_str().unwrap()],
                None,
                format!("{id}\n").as_bytes(),
            )
            .unwrap();
        store.run(&["prune-packed"], None, b"").unwrap();
        assert!(
            db.join(format!("objects/pack/pack-{pack_id}.pack"))
                .is_file()
        );
        assert!(!db.join("objects").join(&id[..2]).join(&id[2..]).exists());
        assert_eq!(
            store.run(&["cat-file", "blob", &id], None, b"").unwrap(),
            b"packed public fixture\n"
        );
    }
    if case == "limit24" {
        // The ordinary per-process test launcher sets this case's soft/hard FD limit.
        // Failure can leave an earlier oversized blob but must not publish a tree.
        let err = store.seal(&source).unwrap_err();
        assert!(err.to_string().contains("Too many open files"), "{err}");
        assert!(!db.join("gate-a-seal.index").exists());
        println!("UNISSUED_LIMIT24 before_index=true");
    } else {
        let sealed = store.seal(&source).unwrap();
        println!(
            "UNISSUED_FIXTURE_TREE {} {}",
            sealed.tree,
            sealed.files.len()
        );
    }
    assert_eq!(open_capture_count(), 0);
}
