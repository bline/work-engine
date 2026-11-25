use super::*;
use crate::pi_docker::init_only_ready::OperationLinks;
use std::{os::unix::fs::PermissionsExt, time::Duration};

#[test]
fn launch_operands_keep_value_mismatches_distinct_from_unavailable_sources() {
    for root in [RUNC_ROOT, RUNC_ROOT_ALIAS] {
        for pivot in [None, Some(false)] {
            let mut wire = json!({"binary_name":"runc", "root":root});
            if let Some(value) = pivot {
                wire["no_pivot_root"] = json!(value);
            }
            let p = Operands::project(Ok("runc"), Ok(&wire.to_string()));
            assert_eq!(p.command_equal, Predicate::Pass);
            assert_eq!(p.command_allowed, Predicate::Pass);
            assert_eq!(p.root_spelling, Predicate::Pass);
            assert_eq!(p.pivot_mode, Predicate::Pass);
            assert_eq!(p.no_pivot_root_effective, Some(false));
            assert_eq!(
                p.options.value().unwrap().no_pivot_root.value(),
                pivot.as_ref()
            );
        }
    }
    let p = Operands::project(
        Ok("runc"),
        Ok(&json!({"binary_name":RUNC,"root":RUNC_ROOT_ALIAS,"no_pivot_root":true}).to_string()),
    );
    assert_eq!(
        p.command_equal,
        Predicate::Fail("binary_name_disagrees_with_runtime_file")
    );
    assert_eq!(p.command_allowed, Predicate::Pass);
    assert_eq!(p.root_spelling, Predicate::Pass);
    assert_eq!(p.pivot_mode, Predicate::Fail("pivot_disabled"));
    let p = Operands::project(
        Ok("/etc/runc"),
        Ok(
            r#"{"binary_name":"/etc/runc","root":"/run/docker/runtime-runc/","no_pivot_root":null}"#,
        ),
    );
    assert_eq!(p.command_equal, Predicate::Pass);
    assert_eq!(p.command_allowed, Predicate::Fail("non_stock_runc_command"));
    assert_eq!(p.root_spelling, Predicate::Fail("non_stock_root_spelling"));
    assert!(matches!(p.pivot_mode, Predicate::Unavailable(_)));

    let p = Operands::project(
        Err(invalid("runtime missing")),
        Ok(&json!({"binary_name": RUNC,"root":RUNC_ROOT,"no_pivot_root":true}).to_string()),
    );
    assert!(matches!(p.command_equal, Predicate::Unavailable(_)));
    assert!(matches!(p.command_allowed, Predicate::Unavailable(_)));
    assert_eq!(p.root_spelling, Predicate::Pass);
    assert_eq!(p.pivot_mode, Predicate::Fail("pivot_disabled"));
    for wire in ["{", "[]", r#"{"no_pivot_root":true,"no_pivot_root":false}"#] {
        let p = Operands::project(Ok("runc"), Ok(wire));
        assert_eq!(p.command_allowed, Predicate::Pass);
        assert!(matches!(p.command_equal, Predicate::Unavailable(_)));
        assert!(matches!(p.root_spelling, Predicate::Unavailable(_)));
        assert!(matches!(p.pivot_mode, Predicate::Unavailable(_)));
    }
}

fn start() -> StartRpc {
    let launch = super::super::super::tests::Synthetic::new()
        .cut()
        .launch
        .clone();
    StartRpc {
        serving: launch.task.serving,
        full_id: launch.task.container,
        links: OperationLinks {
            selection: "1".repeat(64),
            create_request: "2".repeat(64),
            create_mark: "3".repeat(64),
            start_request: "4".repeat(64),
            start_mark: "5".repeat(64),
        },
        exchange: 3,
        request_target: "synthetic-start".into(),
    }
}

#[test]
fn launch_refusal_retains_lossless_evidence_after_bound_tasks_get() {
    let start = start();
    let tmp = tempfile::tempdir().unwrap();
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let attempt = "3".repeat(64);
    let mut journal = Custody::begin(tmp.path(), &attempt).unwrap();
    let get_pos = journal
        .record(Kind::NaturalTasksGet, json!({"start":start}))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let observed = |name, bytes: &[u8]| Input {
        path: tmp.path().join(name),
        node: Some(root::node(&File::open(tmp.path()).unwrap()).unwrap()),
        start_stamp: None,
        read: Observation::Observed(Bytes {
            sha256: crate::digest(bytes),
            bytes_hex: bytes.to_vec(),
        }),
    };
    let absent = |name| Input::read(tmp.path().join(name), |p| Ok(File::open(p)?), deadline);
    let runtime = observed("runtime", b"runc");
    let missing_utf8 = b"\xff";
    let options = observed("options.json", missing_utf8);
    let operands = Operands::project(runtime.text(), options.text());
    let observation = LaunchObservation {
        bundle: tmp.path().to_owned(),
        spec: absent("config.json"),
        state: absent("state.json"),
        runtime,
        options,
        operands,
        root: RootEvidence::default(),
        anchor: Err(invalid("no protected anchor")),
    };
    assert!(
        observation
            .retain(
                &mut journal,
                &start,
                get_pos,
                || unreachable!("no original view"),
                deadline
            )
            .is_err()
    );
    let archive = tmp.path().join(attempt);
    let previous = fs::read(archive.join("001.json")).unwrap();
    let record: Value =
        serde_json::from_slice(&fs::read(archive.join("002.json")).unwrap()).unwrap();
    assert_eq!(record["kind"], "NaturalLaunchAssessment");
    assert_eq!(record["previous"], crate::digest(&previous));
    let data = &record["data"];
    assert_eq!(data["tasks_get_position"], get_pos);
    assert_eq!(data["start"]["links"]["start_mark"], start.links.start_mark);
    assert_eq!(data["runtime_file"]["detail"]["bytes_hex"], "72756e63");
    assert_eq!(data["options_file"]["detail"]["bytes_hex"], "ff");
    assert_eq!(
        data["options_file"]["detail"]["sha256"],
        crate::digest(missing_utf8)
    );
    assert!(data["options_file"]["node"]["inode"].is_u64());
    assert_eq!(data["state_file"]["detail"]["errno"], libc::ENOENT);
    assert_eq!(data["operands"]["command_allowed"]["status"], "pass");
    assert_eq!(data["operands"]["command_equal"]["status"], "unavailable");
    assert_eq!(data["root_identity"]["status"], "unavailable");
    assert_eq!(journal.next(), 3);
}

#[test]
fn launch_assessment_retention_failure_cannot_run_the_decision_or_replace_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let attempt = "4".repeat(64);
    let mut journal = Custody::begin(tmp.path(), &attempt).unwrap();
    let slot = tmp.path().join(attempt).join("001.json");
    fs::write(&slot, b"existing record").unwrap();
    let result = retain_before_decision::<()>(&mut journal, json!({}), || {
        panic!("cannot continue without durable observations")
    });
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("assessment retention failed; launch unresolved")
    );
    assert_eq!(fs::read(slot).unwrap(), b"existing record");
    assert_eq!(journal.next(), 1);
}
