use super::*;

const STATUS: &str = "Uid:\t47600 47600 47600 47600\nGid:\t47601 47601 47601 47601\n\
    Groups:\nNoNewPrivs:\t1\nSeccomp:\t2\nSeccomp_filters:\t1\nUmask:\t0077\n\
    CapInh:\t0000000000000000\nCapPrm:\t0000000000000000\nCapEff:\t0000000000000000\n\
    CapBnd:\t0000000000000000\nCapAmb:\t0000000000000000\n";

fn capture(s: &str) -> Value {
    json!({"text":s,"sha256":raw_sha256(s.as_bytes())})
}

pub(in crate::application::controlled_builder_admission::direct_runc::retirement)
fn fixture(init: &Value, leaf: &Value, receiver_loop: Option<u32>) -> (Value, Value, Value) {
    let root_device = receiver_loop.map_or(2, |number| rustix::fs::makedev(7, number));
    let selection = json!({"schema":5,"observer_executable_sha256":raw_sha256(b"executable"),
    "hosted_job_sha256":raw_sha256(b"job"), "policy":{
      "device_ebpf_sha256":raw_sha256(b"device"),
      "seccomp_conversion_sha256":raw_sha256(b"conversion"),
      "seccomp":{"suffix_sha256":raw_sha256(b"suffix")}
    },"resources":{
      "principal":{"uid":47600,"gid":47601}, "root":{"device":root_device,"inode":99,"mount_id":77},
      "loaded_apparmor_sha256":raw_sha256(b"apparmor"),
      "fixture_provenance_sha256":raw_sha256(b"image"),
      "protected_root_receipt_sha256":raw_sha256(b"root"),
      "startup_closure_sha256":raw_sha256(b"closure")
    }});
    let filter = raw_sha256(b"\xff\0\0\0\0\0\0\0");
    let profile = json!({"name":"docker-default\n","mode":"enforce\n",
        "sha256":selection["resources"]["loaded_apparmor_sha256"]});
    let devices = json!({"id":14,"sha256":selection["policy"]["device_ebpf_sha256"]});
    let membership = "/host/attempt/workload/receiver";
    let live = json!({"leaf":leaf, "procs":"9\n"});
    let argv = [2, 100];
    let root = [root_device, 99];
    let label = "docker-default (enforce)\n";
    let bind_mount = receiver_loop.map_or_else(
        || "22 21 2:0 / / ro,nosuid,nodev - squashfs /dev/loop1 ro\n".into(),
        |number| format!("22 21 7:{number} / / ro,nosuid,nodev - squashfs /dev/loop{number} ro\n"),
    );
    let mut raw = json!({"predicateRefusal":null,"sources":{
        "executable.expected":argv,"executable.identity":{"identity":argv},
        "directory.root.expected":root,"directory.root.inode":root,"directory.root.vfsFlags":7,
        "status":capture(STATUS),"mountinfo":capture(&bind_mount),"apparmor.current":capture(label),
        "apparmor.loaded":profile,"device.policy":devices,
        "net.dev":capture("lo\n"),"net.route":capture("header\n"),
        "thread.9.status":capture(STATUS),"thread.11.status":capture(STATUS),
        "seccomp.9":{"sha256":filter,"encoding":"hex","bytes":8},
        "seccomp.11":{"sha256":filter,"encoding":"hex","bytes":8}
    },"control":{
        "entry.running.d7ObserverExecutable":selection["observer_executable_sha256"],
        "executable.bound":argv,"scope.final.exe":argv,
        "threads.initial":[9,11],"threads.final":[9,11],
        "seccomp.9.detach":true,"seccomp.11.detach":true,
        "thread.9.stopped.parsedMembership":membership,"thread.11.stopped.parsedMembership":membership
    },"hexBySha256":{(filter.clone()):"ff00000000000000"}});
    let mut ready = json!({"applied":{"schema":1,"running":true,"init":init,"credentials":STATUS,
        "mounts":bind_mount,"label":label,"loadedAppArmor":profile,"deviceBpf":devices,
        "seccompConversionSha256":selection["policy"]["seccomp_conversion_sha256"],
        "seccompKernelSuffixSha256":selection["policy"]["seccomp"]["suffix_sha256"],
        "containment":live,"namespace":{"namespaces":{},"interfaces":"lo\n","routes":"header\n"},
        "threads":[9,11],"seccompObservedThreadSha256":{"9":filter,"11":filter}
    }});
    for phase in ["initial", "final"] {
        let scope = format!("scope.{phase}");
        raw["sources"][format!("{scope}.expectedMembership")] = json!(membership);
        raw["sources"][format!("containment.{phase}")] = live.clone();
        raw["control"][format!("{scope}.parsedMembership")] = json!(membership);
        raw["control"][format!("{scope}.generation")] = init.clone();
        raw["control"][format!("{scope}.leaf")] = live["leaf"].clone();
    }
    for (i, namespace) in ["pid", "mnt", "ipc", "uts", "net", "cgroup", "user", "time"]
        .into_iter()
        .enumerate()
    {
        let target = json!([4, 31 + i]);
        raw["sources"][format!("namespace.{namespace}.target")] = target.clone();
        raw["sources"][format!("namespace.{namespace}.observer")] = if i < 6 {
            json!([4, 41 + i])
        } else {
            target.clone()
        };
        ready["applied"]["namespace"]["namespaces"][namespace] = target;
    }
    (selection, ready, raw)
}

#[test]
fn exact_running_scope_and_selected_observer_are_required_for_effective_hosted_d7() {
    use crate::application::controlled_builder_admission::tests::direct_runc_fixture_key;
    use crate::application::controlled_builder_admission::direct_runc::DeploymentScope;
    use super::super::{Selection, selection};

    let init = json!({"runtime_id":"attempt","boot_id":"boot","pid":9,"start_ticks":12});
    let leaf = json!({"device":3,"inode":17,"mount_id":18});
    let (mut selected, ready, raw) = fixture(&init, &leaf, None);
    selected["workspace_tool_root"] = json!({"image_sha256":raw_sha256(b"tool")});
    let witness = raw_sha256(b"historical running witness");
    let document = serde_json::to_vec(&selected).unwrap();
    let mut key = direct_runc_fixture_key();
    key.host_selection_sha256 = raw_sha256(&document);
    let Selection::Hosted(hosted) = selection(DeploymentScope::Legacy, &key, &document).unwrap() else {
        panic!("expected hosted selection");
    };
    let verify = |ready, raw| {
        read(
            &hosted,
            &Common {
                first: Value::Null,
                ready,
                receipt: Value::Null,
                supervisor: Value::Null,
                raw_cuts: Some((Value::Null, raw)),
            },
            &witness,
        )
    };
    let checked = verify(ready.clone(), raw.clone()).unwrap();
    assert_eq!(checked.readback_sha256, witness);
    assert_eq!(
        checked.observer,
        format!(
            "direct-runc-observer:{}",
            selected["observer_executable_sha256"].as_str().unwrap()
        )
    );
    assert_eq!(checked.builder_uid, 47600);
    assert_ne!(checked.actor_sha256, checked.policy_sha256);

    for (path, false_value) in [
        (
            "/control/entry.running.d7ObserverExecutable",
            json!(raw_sha256(b"launcher said so")),
        ),
        ("/sources/directory.root.vfsFlags", json!(6)),
        ("/sources/mountinfo", capture("another observer mount set")),
        (
            "/sources/thread.11.status",
            capture(&STATUS.replace("47601", "47602")),
        ),
        ("/control/seccomp.11.detach", json!(false)),
        ("/control/threads.final", json!([9])),
        (
            "/control/thread.11.stopped.parsedMembership",
            json!("elsewhere"),
        ),
        ("/control/scope.final.generation/pid", json!(10)),
        (
            "/sources/namespace.net.observer",
            raw["sources"]["namespace.net.target"].clone(),
        ),
        (
            "/predicateRefusal",
            json!({"error":"not independently established"}),
        ),
    ] {
        let mut crossed = raw.clone();
        *crossed.pointer_mut(path).unwrap() = false_value;
        assert!(verify(ready.clone(), crossed).is_err(), "accepted {path}");
    }
    let mut missing_filter = raw.clone();
    missing_filter["hexBySha256"] = json!({});
    assert!(verify(ready.clone(), missing_filter).is_err());
    assert!(verify(ready, json!({"configured":true,"confined":true})).is_err());
}
