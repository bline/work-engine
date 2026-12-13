use super::*;
use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

const RUNNER: &str = "1111111111111111111111111111111111111111111111111111111111111111";

pub(crate) fn git_ok(root: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    let mut command = Command::new("/usr/bin/git");
    super::super::private_git_umask(&mut command);
    let mut child = command
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Exporter")
        .env("GIT_AUTHOR_EMAIL", "exporter@example.invalid")
        .env("GIT_COMMITTER_NAME", "Exporter")
        .env("GIT_COMMITTER_EMAIL", "exporter@example.invalid")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.unwrap_or_default()).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
    baseline: String,
    baseline_tree: String,
}

const LOCK: &[u8] = b"# locked\nversion = 4\n";

fn repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    git_ok(&root, &["init", "-q"], None);
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("Cargo.lock"), LOCK).unwrap();
    fs::write(root.join("Cargo.toml"), b"[package]\nname = \"x\"\n").unwrap();
    fs::write(root.join("src/lib.rs"), b"pub fn base() {}\n").unwrap();
    git_ok(&root, &["add", "-A"], None);
    git_ok(&root, &["commit", "-qm", "baseline"], None);
    let baseline = git_ok(&root, &["rev-parse", "HEAD"], None);
    let baseline_tree = git_ok(&root, &["rev-parse", "HEAD^{tree}"], None);
    Repo {
        _dir: dir,
        root,
        baseline,
        baseline_tree,
    }
}

/// Writes the task result into the index and returns its tree (worktree only stages bytes).
fn result_tree(repo: &Repo, executable: bool) -> String {
    fs::write(repo.root.join("src/lib.rs"), b"pub fn task() {}\n").unwrap();
    fs::write(
        repo.root.join("src/task.rs"),
        b"pub const DONE: bool = true;\n",
    )
    .unwrap();
    let mode = if executable { 0o755 } else { 0o644 };
    fs::set_permissions(
        repo.root.join("src/task.rs"),
        fs::Permissions::from_mode(mode),
    )
    .unwrap();
    git_ok(&repo.root, &["add", "-A"], None);
    git_ok(&repo.root, &["write-tree"], None)
}

fn attempt(repo: &Repo) -> ControlledAttempt {
    ControlledAttempt {
        root_id: "controlled-root".into(),
        identity: crate::CampaignIdentity {
            run_id: "controlled-run".into(),
            slice_number: 1,
            attempt_id: "campaign-attempt".into(),
            plan_version: "controlled-plan".into(),
        },
        revision: crate::CampaignRevision::new("b".repeat(64)).unwrap(),
        objective_sha256: "c".repeat(64),
        baseline: crate::Baseline {
            accepted_commit: repo.baseline.clone(),
            accepted_tree: repo.baseline_tree.clone(),
            inter_slice_commit: repo.baseline.clone(),
        },
        approval_id: "controlled-approval".into(),
        approval_sha256: "1".repeat(64),
        attempt_id: "2".repeat(64),
        operation_id: "3".repeat(64),
        server_job_sha256: "d".repeat(64),
        host_selection_sha256: "e".repeat(64),
        task_sha256: "f".repeat(64),
        task_byte_bound: 4096,
        expires_at_unix_ms: 2_000_000_000_000,
    }
}

fn policy() -> Value {
    json!({
        "argv": ["cargo", "test", "--locked", "--offline", "--workspace"],
        "env": {"PATH": "/usr/local/cargo/bin:/usr/bin"},
        "toolchain_sha256": "2".repeat(64),
        "runner_sha256": RUNNER,
        "lockfile_path": "Cargo.lock",
        "lockfile_sha256": raw_sha256(LOCK),
        "timeout_seconds": 600,
    })
}

/// A record shaped like the Host's checked Gate A record for `tree` in `repo`.
fn record(repo: &Repo, tree: &str) -> Value {
    inert_gate_a_record(&repo.root, tree, &attempt(repo))
}

pub(crate) fn inert_gate_a_record(root: &Path, tree: &str, key: &ControlledAttempt) -> Value {
    let listing = git_ok(root, &["ls-tree", "-r", "--full-tree", tree], None);
    let mut files = Map::new();
    let mut projection = Map::new();
    for line in listing.lines() {
        let (head, path) = line.split_once('\t').unwrap();
        let fields: Vec<&str> = head.split(' ').collect();
        let bytes = git_ok(root, &["cat-file", "blob", fields[2]], None);
        let bytes = format!("{bytes}\n");
        let digest = raw_sha256(bytes.as_bytes());
        files.insert(
            path.into(),
            json!({"mode": fields[0], "blob": fields[2], "sha256": digest, "size": bytes.len()}),
        );
        projection.insert(
            path.into(),
            json!({"mode": fields[0], "sha256": digest, "size": bytes.len()}),
        );
    }
    let inventory = raw_sha256(&serde_json::to_vec(&Value::Object(projection)).unwrap());
    let policy = policy();
    json!({
        "schema": GATE_A_SCHEMA,
        "attempt": key,
        "policy_sha256": raw_sha256(&serde_json::to_vec(&policy).unwrap()),
        "policy": policy,
        "sealed": {"tree": tree, "files": files},
        "source_before_after": {"before_sha256": inventory, "after_sha256": inventory},
        "execution": {
            "runner_sha256": RUNNER,
            "argv": ["cargo", "test", "--locked", "--offline", "--workspace"],
            "env": {"PATH": "/usr/local/cargo/bin:/usr/bin", "CARGO_TARGET_DIR": "/host/build"},
            "source_root": "/host/sealed",
            "source_read_only": true,
            "build_output": "/host/build",
            "terminal": {"kind": "exited", "code": 0},
            "stdout_sha256": raw_sha256(b"out"),
            "stderr_sha256": raw_sha256(b""),
        },
        "outcome": "passed",
    })
}

struct Custody {
    record: Vec<u8>,
    asked: RefCell<Vec<ControlledAttempt>>,
}
impl Custody {
    fn of(value: &Value) -> Self {
        Self {
            record: serde_json::to_vec(value).unwrap(),
            asked: RefCell::default(),
        }
    }
}
impl GateACustody for Custody {
    fn read_gate_a(&self, attempt: &ControlledAttempt) -> Result<GateACustodyRead> {
        self.asked.borrow_mut().push(attempt.clone());
        Ok(GateACustodyRead {
            record: self.record.clone(),
        })
    }
}
struct Absent;
impl GateACustody for Absent {
    fn read_gate_a(&self, _: &ControlledAttempt) -> Result<GateACustodyRead> {
        Err(CampaignError::Subject("no Gate A in custody".into()))
    }
}

fn pins(repo: &Repo) -> ControlledExportPins {
    ControlledExportPins {
        repository: repo.root.clone(),
        attempt: attempt(repo),
        cargo_policy_sha256: raw_sha256(&serde_json::to_vec(&policy()).unwrap()),
    }
}

fn commit(repo: &Repo, tree: &str, parents: &[&str], message: &str) -> String {
    let mut args = vec!["commit-tree", tree];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    args.extend(["-F", "-"]);
    git_ok(&repo.root, &args, Some(message.as_bytes()))
}

/// Recomputes the unchanged-source digests after a test edits the tested inventory.
fn reseal(record: &mut Value) {
    let mut projection = Map::new();
    for (path, f) in record["sealed"]["files"].as_object().unwrap() {
        projection.insert(
            path.clone(),
            json!({"mode": f["mode"], "sha256": f["sha256"], "size": f["size"]}),
        );
    }
    let inventory = raw_sha256(&serde_json::to_vec(&Value::Object(projection)).unwrap());
    record["source_before_after"] = json!({"before_sha256": inventory, "after_sha256": inventory});
}

fn checked(repo: &Repo, tree: &str) -> CheckedGateA {
    check_gate_a(&pins(repo), &Custody::of(&record(repo, tree))).unwrap()
}
fn patch(repo: &Repo, tree: &str) -> String {
    task_patch_digest(&repo.root, &repo.baseline_tree, tree).unwrap()
}

#[test]
fn checked_gate_a_then_single_parent_export_yields_the_exact_join() {
    let repo = repo();
    let tree = result_tree(&repo, false);
    let record = record(&repo, &tree);
    let custody = Custody::of(&record);
    let gate = check_gate_a(&pins(&repo), &custody).unwrap();
    assert_eq!(custody.asked.borrow().as_slice(), &[attempt(&repo)]);
    assert_eq!(gate.digest(), raw_sha256(&custody.record));
    let refs = git_ok(&repo.root, &["show-ref"], None);
    let index = fs::read(repo.root.join(".git/index")).unwrap();
    let export = materialize_controlled_export(&pins(&repo), gate).unwrap();
    let oid = export.commit();
    assert_eq!(export.parent(), repo.baseline);
    assert_eq!(
        materialize_controlled_export(&pins(&repo), checked(&repo, &tree))
            .unwrap()
            .commit(),
        oid,
    );
    assert_eq!(
        verify_controlled_export(&pins(&repo), checked(&repo, &tree), oid)
            .unwrap()
            .commit(),
        oid,
    );
    assert_eq!(git_ok(&repo.root, &["show-ref"], None), refs);
    assert_eq!(fs::read(repo.root.join(".git/index")).unwrap(), index);
    assert_eq!(export.tree(), tree);
    assert_eq!(export.task_patch_digest(), patch(&repo, &tree));
    assert_eq!(export.gate_a_digest(), raw_sha256(&custody.record));
    assert_eq!(export.attempt(), &attempt(&repo));
}

#[test]
fn export_rejects_self_consistent_projection_that_names_different_git_bytes() {
    let repo = repo();
    let tree = result_tree(&repo, true);
    let mut claimed = record(&repo, &tree);
    let file = &mut claimed["sealed"]["files"]["src/lib.rs"];
    file["sha256"] = json!(raw_sha256(b"pub fn fake() {}\n")); // same size, different bytes
    reseal(&mut claimed);
    let pins = pins(&repo);
    let gate = check_gate_a(&pins, &Custody::of(&claimed)).unwrap();
    let Err(error) = materialize_controlled_export(&pins, gate) else {
        panic!("record accepted without a blob-to-byte projection join");
    };
    assert!(error.to_string().contains("export tree bytes differ"));
}

#[test]
fn missing_failed_unknown_builder_and_unpinned_gate_a_refuse() {
    let repo = repo();
    let tree = result_tree(&repo, false);
    assert!(check_gate_a(&pins(&repo), &Absent).is_err());
    type Edit = fn(&mut Value);
    let edits: Vec<(&str, Edit)> = vec![
        ("failed exit", |r| {
            r["execution"]["terminal"] = json!({"kind":"exited","code":101})
        }),
        ("unknown", |r| {
            r["execution"]["terminal"] = json!({"kind":"unknown"})
        }),
        ("outcome", |r| r["outcome"] = json!("failed")),
        ("builder runner", |r| {
            r["execution"]["runner_sha256"] = json!("9".repeat(64))
        }),
        ("builder report", |r| {
            r["builder_report"] = json!({"passed": true})
        }),
        ("writable source", |r| {
            r["execution"]["source_read_only"] = json!(false)
        }),
        ("argv", |r| {
            r["execution"]["argv"] = json!(["cargo", "test"])
        }),
        ("env", |r| {
            r["execution"]["env"]["RUSTC_WRAPPER"] = json!("/x")
        }),
        ("shared output", |r| {
            r["execution"]["build_output"] = json!("/host/sealed/target");
            r["execution"]["env"]["CARGO_TARGET_DIR"] = json!("/host/sealed/target");
        }),
        ("policy", |r| {
            r["policy"]["argv"] = json!(["cargo", "test", "--locked"])
        }),
        ("source changed", |r| {
            r["source_before_after"]["after_sha256"] = json!("0".repeat(64))
        }),
        ("schema", |r| {
            r["schema"] = json!("work-engine.legacy-rustc-validation")
        }),
        ("traversal", |r| {
            let file = r["sealed"]["files"]["src/lib.rs"].clone();
            r["sealed"]["files"]["../escape"] = file;
        }),
        ("stale revision", |r| {
            r["attempt"]["campaign_revision"] = json!("0".repeat(64))
        }),
        ("crossed operation", |r| {
            r["attempt"]["operation_id"] = json!("operation-2")
        }),
        ("crossed baseline", |r| {
            r["attempt"]["baseline"]["acceptedCommit"] = json!("0".repeat(40))
        }),
    ];
    for (name, edit) in edits {
        let mut value = record(&repo, &tree);
        edit(&mut value);
        assert!(
            check_gate_a(&pins(&repo), &Custody::of(&value)).is_err(),
            "{name}"
        );
    }
    let mut foreign = pins(&repo);
    foreign.cargo_policy_sha256 = "0".repeat(64);
    assert!(check_gate_a(&foreign, &Custody::of(&record(&repo, &tree))).is_err());
}

#[test]
fn stale_tree_mode_parent_patch_and_inventory_refuse_the_export() {
    let repo = repo();
    let tree = result_tree(&repo, false);
    let good = export_message(&checked(&repo, &tree), &patch(&repo, &tree)).unwrap();
    // Altered tree: a different result under the Gate A message.
    let mode_tree = result_tree(&repo, true);
    assert_ne!(mode_tree, tree);
    let altered = commit(&repo, &mode_tree, &[&repo.baseline], &good);
    assert!(verify_controlled_export(&pins(&repo), checked(&repo, &tree), &altered).is_err());
    // Mode drift claimed under the tested tree id: inventory differs from Git.
    let mut drift = record(&repo, &tree);
    drift["sealed"]["files"]["src/task.rs"]["mode"] = json!("100755");
    reseal(&mut drift);
    let gate = check_gate_a(&pins(&repo), &Custody::of(&drift)).unwrap();
    let message = export_message(&gate, &patch(&repo, &tree)).unwrap();
    let oid = commit(&repo, &tree, &[&repo.baseline], &message);
    assert!(verify_controlled_export(&pins(&repo), gate, &oid).is_err());
    // Unexpected inventory: an extra tested path absent from the export tree.
    let mut extra = record(&repo, &tree);
    let file = extra["sealed"]["files"]["src/lib.rs"].clone();
    extra["sealed"]["files"]["src/injected.rs"] = file;
    reseal(&mut extra);
    let gate = check_gate_a(&pins(&repo), &Custody::of(&extra)).unwrap();
    let message = export_message(&gate, &patch(&repo, &tree)).unwrap();
    let oid = commit(&repo, &tree, &[&repo.baseline], &message);
    assert!(verify_controlled_export(&pins(&repo), gate, &oid).is_err());
    // Wrong parent with the same tree, and two parents.
    let other = commit(&repo, &repo.baseline_tree, &[&repo.baseline], "other\n");
    let wrong_parent = commit(&repo, &tree, &[&other], &good);
    assert!(verify_controlled_export(&pins(&repo), checked(&repo, &tree), &wrong_parent).is_err());
    let merge = commit(&repo, &tree, &[&repo.baseline, &other], &good);
    assert!(verify_controlled_export(&pins(&repo), checked(&repo, &tree), &merge).is_err());
    // Task patch digest that is not the recomputed one, and foreign Gate A digest.
    let gate = checked(&repo, &tree);
    let wrong_patch = export_message(&gate, &"0".repeat(64)).unwrap();
    let oid = commit(&repo, &tree, &[&repo.baseline], &wrong_patch);
    assert!(verify_controlled_export(&pins(&repo), gate, &oid).is_err());
    let mut other_record = record(&repo, &tree);
    other_record["execution"]["stdout_sha256"] = json!(raw_sha256(b"other run"));
    let other_gate = check_gate_a(&pins(&repo), &Custody::of(&other_record)).unwrap();
    let foreign = export_message(&other_gate, &patch(&repo, &tree)).unwrap();
    let oid = commit(&repo, &tree, &[&repo.baseline], &foreign);
    assert!(verify_controlled_export(&pins(&repo), checked(&repo, &tree), &oid).is_err());
    // Extra commit header bytes under the right tree, parent and message.
    let base = git_ok(
        &repo.root,
        &[
            "cat-file",
            "commit",
            &commit(&repo, &tree, &[&repo.baseline], &good),
        ],
        None,
    );
    let (head, body) = base.split_once("\n\n").unwrap();
    let crafted = format!("{head}\nencoding ISO-8859-1\n\n{body}\n");
    let oid = git_ok(
        &repo.root,
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        Some(crafted.as_bytes()),
    );
    assert!(verify_controlled_export(&pins(&repo), checked(&repo, &tree), &oid).is_err());
    // A checked Gate A cannot cross to another attempt's export.
    let mut crossed = pins(&repo);
    crossed.attempt.attempt_id = "attempt-2".into();
    let oid = commit(&repo, &tree, &[&repo.baseline], &good);
    assert!(verify_controlled_export(&crossed, checked(&repo, &tree), &oid).is_err());
    // An unchanged tree is not a task export.
    let gate = checked(&repo, &repo.baseline_tree);
    let message = export_message(&gate, &patch(&repo, &repo.baseline_tree)).unwrap();
    let oid = commit(&repo, &repo.baseline_tree, &[&repo.baseline], &message);
    assert!(verify_controlled_export(&pins(&repo), gate, &oid).is_err());
    // Same parent, tree, patch metadata, but a different OID is not this export.
    let oid = commit(&repo, &tree, &[&repo.baseline], &good);
    assert!(verify_controlled_export(&pins(&repo), checked(&repo, &tree), &oid).is_err());
    let canonical = materialize_controlled_export(&pins(&repo), checked(&repo, &tree)).unwrap();
    assert!(
        verify_controlled_export(&pins(&repo), checked(&repo, &tree), canonical.commit()).is_ok()
    );
    let mut crossed_policy = pins(&repo);
    crossed_policy.cargo_policy_sha256 = "0".repeat(64);
    assert!(
        verify_controlled_export(&crossed_policy, checked(&repo, &tree), canonical.commit())
            .is_err()
    );
}

#[test]
fn materialization_refuses_wrong_inventory_or_policy_before_writing_an_object() {
    let repo = repo();
    let tree = result_tree(&repo, false);
    let count = || git_ok(&repo.root, &["count-objects"], None);
    let before = count();
    let mut drift = record(&repo, &tree);
    drift["sealed"]["files"]["src/task.rs"]["mode"] = json!("100755");
    reseal(&mut drift);
    let gate = check_gate_a(&pins(&repo), &Custody::of(&drift)).unwrap();
    assert!(materialize_controlled_export(&pins(&repo), gate).is_err());
    let mut wrong = pins(&repo);
    wrong.cargo_policy_sha256 = "0".repeat(64);
    assert!(materialize_controlled_export(&wrong, checked(&repo, &tree)).is_err());
    assert_eq!(count(), before, "refusals do not create an export object");
}
