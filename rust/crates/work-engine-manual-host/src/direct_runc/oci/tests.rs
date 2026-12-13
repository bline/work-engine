use super::*;
use slice_campaign_identity::{Baseline, CampaignIdentity, CampaignRevision};

pub(in crate::direct_runc) fn test_plan() -> (ControlledAttemptKey, ResourcePins, HandoffSchedule) {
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
fn root_diagnostic_differs_only_in_payload_scratch_targets_and_principal() {
    let (a, mut pins, s) = test_plan();
    let plan = OciPlan::project(a, Path::new("/run/we-direct"), pins.clone(), s).unwrap();
    let mut base: Value = serde_json::from_slice(plan.config().0).unwrap();
    let id = "5".repeat(64);
    assert!(OciPlan::diagnostic(id.clone(), pins.clone(), s).is_err());
    pins.runc_executable_sha256 = super::super::stock_runtime::DIAGNOSTIC_RUNC_SHA256.into();
    pins.principal = ReceiverPrincipal {
        uid: 61203,
        gid: 61204,
    };
    assert!(OciPlan::diagnostic("../crossed".into(), pins.clone(), s).is_err());
    let mut reserved = pins.clone();
    reserved.principal.gid = 99000;
    assert!(OciPlan::diagnostic(id.clone(), reserved, s).is_err());
    let diagnostic = OciPlan::diagnostic(id.clone(), pins, s).unwrap();
    let scratch = Path::new(DIAGNOSTIC_ALLOCATION_BASE).join(&id);
    assert!(diagnostic.is_diagnostic());
    assert_eq!(diagnostic.allocation(), scratch);
    assert_eq!(
        diagnostic.selected_conversion_sha256(),
        super::super::diagnostic::reference::CONVERSION_SHA256
    );
    let (bytes, sha) = diagnostic.config();
    assert_eq!(crate::digest(bytes), sha);
    let actual: Value = serde_json::from_slice(bytes).unwrap();
    base["process"]["args"] = json!(["/usr/bin/we-root-canary"]);
    base["process"]["user"]["uid"] = json!(61203);
    base["process"]["user"]["gid"] = json!(61204);
    base["mounts"][3]["source"] = json!(scratch.join("out"));
    base["linux"]["cgroupsPath"] = json!(format!("{DIAGNOSTIC_CGROUP_BASE}/{id}/workload/{id}"));
    assert_eq!(actual, base);
    assert!(diagnostic.create_arguments(19).is_err());
    assert!(diagnostic.create_arguments(81).is_err());
    let argv = diagnostic.create_arguments(20).unwrap();
    assert_eq!(
        argv[7..],
        [
            "--bundle",
            scratch.join("b").to_str().unwrap(),
            "--pidfd-socket",
            scratch.join("p").to_str().unwrap(),
            "--pid-file",
            scratch.join("init.pid").to_str().unwrap(),
            &id
        ]
    );
    assert_eq!(
        Payload::RootDiagnostic.proc_argv(),
        b"/usr/bin/we-root-canary\0"
    );
}

#[test]
fn a11h_oci_uses_only_exact_v153_and_fits_both_socket_paths() {
    use super::super::stock_runtime::{RUNC_SHA256, V153_RUNC_SHA256};
    let (a, mut pins, s) = test_plan();
    pins.runc_executable_sha256 = RUNC_SHA256.into();
    assert!(OciPlan::project_a11h(a.clone(), pins.clone(), s).is_err());
    let legacy = OciPlan::project_hosted(a.clone(), Path::new(DeploymentScope::Legacy.base()), pins.clone(), s).unwrap();
    pins.runc_executable_sha256 = V153_RUNC_SHA256.into();
    let fresh = OciPlan::project_a11h(a.clone(), pins, s).unwrap();
    assert_eq!(legacy.selected_conversion_sha256(), STOCK_CONVERTED_SHA256);
    assert_eq!(fresh.selected_conversion_sha256(), super::super::stock_runtime::v153::CONVERSION_SHA256);
    assert_eq!(fresh.allocation(), Path::new("/var/lib/work-engine/a11h").join(&a.attempt_id));
    assert!(fresh.allocation().join("p").as_os_str().len() <= 107);
    assert!(fresh.allocation().join("t/p").as_os_str().len() <= 107);
    let l: Value = serde_json::from_slice(legacy.config().0).unwrap();
    let f: Value = serde_json::from_slice(fresh.config().0).unwrap();
    assert_eq!(l["linux"], f["linux"]); // same ordered policy input, new stock conversion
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
