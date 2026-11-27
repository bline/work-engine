use super::*;
use slice_campaign_identity::{Baseline, CampaignIdentity, CampaignRevision};

fn test_plan() -> (ControlledAttemptKey, ResourcePins, HandoffSchedule) {
    let attempt = ControlledAttemptKey {
        root_id: "fixture-root".into(),
        identity: CampaignIdentity {
            run_id: "fixture".into(),
            slice_number: 1,
            attempt_id: "fixture".into(),
            plan_version: "v1".into(),
        },
        revision: CampaignRevision::new("1".repeat(64)).unwrap(),
        baseline: Baseline {
            accepted_commit: "a".repeat(40),
            accepted_tree: "b".repeat(40),
            inter_slice_commit: "a".repeat(40),
        },
        objective_sha256: "2".repeat(64),
        approval_id: "not-authority".into(),
        approval_sha256: "3".repeat(64),
        attempt_id: "4".repeat(64),
        operation_id: "5".repeat(64),
        server_job_sha256: "6".repeat(64),
        host_selection_sha256: "7".repeat(64),
        task_sha256: "8".repeat(64),
        task_byte_bound: 500,
        expires_at_unix_ms: 100,
    };
    let pins = ResourcePins {
        principal: ReceiverPrincipal {
            uid: 61201,
            gid: 61202,
        },
        root: DirectoryIdentity {
            device: 1,
            inode: 2,
            mount_id: 3,
        },
        output: DirectoryIdentity {
            device: 2,
            inode: 3,
            mount_id: 4,
        },
        fixture_provenance_sha256: "9".repeat(64),
        protected_root_receipt_sha256: "a".repeat(64),
        startup_closure_sha256: "b".repeat(64),
        runc_executable_sha256: "c".repeat(64),
        loaded_apparmor_sha256: "d".repeat(64),
    };
    let window = HandoffSchedule {
        start_at_ms: 20,
        launch_until_ms: 90,
        max_run_ms: 15,
        cleanup_until_ms: 150,
    };
    (attempt, pins, window)
}

#[test]
fn exact_output_shape_and_inert_stock_argv() {
    let (a, pins, s) = test_plan();
    let plan = OciPlan::project(a.clone(), Path::new("/run/we-direct"), pins, s).unwrap();
    let (config, sha) = plan.config();
    assert_eq!(crate::digest(config), sha);
    let v: Value = serde_json::from_slice(config).unwrap();
    let stock: Value = serde_json::from_slice(STOCK_OCI).unwrap();
    assert_eq!(v["linux"]["seccomp"], stock["linux"]["seccomp"]);
    assert_eq!(plan.selected_conversion_sha256(), STOCK_CONVERTED_SHA256);
    assert_eq!(v["process"]["args"][3], "--governed-synthetic");
    assert_eq!(
        v["process"]["user"],
        json!({"uid":61201,"gid":61202,"additionalGids":[],"umask":63})
    );
    assert_eq!(
        v["process"]["env"],
        json!([
            "HOME=/tmp",
            "PATH=/usr/bin",
            "PI_OFFLINE=1",
            "WE_DIRECT_RUNC_STDIN=1"
        ])
    );
    assert_eq!(v["process"]["capabilities"]["permitted"], json!([]));
    assert!(v.get("hooks").is_none());
    assert!(v["linux"].get("netDevices").is_none());
    assert_eq!(v["root"], json!({"path":"rootfs","readonly":true}));
    let argv = plan.create_arguments(20).unwrap();
    assert_eq!(argv[5..7], ["json", "create"]); // exact index asserted below
    assert_eq!(argv.last(), Some(&a.attempt_id));
    assert!(!argv.iter().any(|arg| arg == "--preserve-fds"
        || arg == "--console-socket"
        || arg == "--systemd-cgroup"));
    assert!(plan.create_arguments(19).is_err());
    assert!(plan.create_arguments(81).is_err());
}

#[test]
fn conflicting_resources_expired_attempt_and_canonical_path_refuse() {
    let (mut attempt, pins, s) = test_plan();
    let mut unreserved = pins.clone();
    unreserved.principal.uid = 65_534;
    assert!(OciPlan::project(attempt.clone(), Path::new("/run/we-direct"), unreserved, s).is_err());
    let mut crossed = pins.clone();
    crossed.output = crossed.root.clone();
    crossed.output.mount_id += 1;
    assert!(OciPlan::project(attempt.clone(), Path::new("/run/we-direct"), crossed, s).is_err());
    assert!(
        OciPlan::project(
            attempt.clone(),
            Path::new("/run//we-direct"),
            pins.clone(),
            s
        )
        .is_err()
    );
    assert!(
        OciPlan::project(
            attempt.clone(),
            Path::new("/run/we-direct/../elsewhere"),
            pins.clone(),
            s
        )
        .is_err()
    );
    assert!(
        OciPlan::project(
            attempt.clone(),
            Path::new("/run/x ______________________________________"),
            pins.clone(),
            s
        )
        .is_err()
    );
    attempt.expires_at_unix_ms = 35;
    assert!(
        OciPlan::project(attempt, Path::new("/run/we-direct"), pins, s)
            .unwrap()
            .create_arguments(20)
            .is_err()
    );
}
