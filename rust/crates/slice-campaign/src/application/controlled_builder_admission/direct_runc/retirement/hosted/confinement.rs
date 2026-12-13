//! D7 readback from the independently selected Host observer, at the real
//! receiver's pre-FD0 Running cut. The pinned observer executes the kernel
//! predicates; Campaign joins their raw measurements, actor and policy. No
//! configured OCI flag, retirement success, Gate A, or Gate B is a substitute.
use super::{CORE_ARGV, Common, HostedSelection, Result, crossed, hash};
use crate::codec::raw_sha256;
use serde_json::{Value, json};

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(in crate::application::controlled_builder_admission::direct_runc::retirement)
use tests::fixture as test_fixture;

pub(crate) struct HostedConfinement {
    pub(crate) observer: String,
    pub(crate) actor_sha256: String,
    pub(crate) policy_sha256: String,
    pub(crate) readback_sha256: String,
    pub(crate) builder_uid: u32,
    pub(crate) builder_gid: u32,
}

pub(super) fn read(
    selection: &HostedSelection,
    common: &Common,
    ready_sha256: &str,
) -> Result<HostedConfinement> {
    let selected = &selection.document;
    let (_, running) = common.raw_cuts.as_ref().ok_or_else(crossed)?;
    let applied = &common.ready["applied"];
    let sources = &running["sources"];
    let control = &running["control"];
    let policy = &selected["policy"];
    let resources = &selected["resources"];
    let observer = hash(&selected["observer_executable_sha256"])?;
    let principal = &resources["principal"];
    let uid = id(&principal["uid"])?;
    let gid = id(&principal["gid"])?;
    let bind = |v, name| text(sources, name).is_ok_and(|s| v == s);
    let init = &applied["init"];
    let leaf = &applied["containment"]["leaf"];
    let exe = &sources["executable.expected"];
    let root = &sources["directory.root.expected"];
    let apparmor = &applied["loadedAppArmor"];
    let devices = &applied["deviceBpf"];
    let namespace = &applied["namespace"];
    let threads = applied["threads"].as_array().ok_or_else(crossed)?;
    let filters = applied["seccompObservedThreadSha256"]
        .as_object()
        .ok_or_else(crossed)?;
    if control["entry.running.d7ObserverExecutable"] != observer
        || running.get("predicateRefusal") != Some(&Value::Null)
        || applied["schema"] != 1
        || applied["running"] != true
        || !pair(exe)
        || &sources["executable.identity"]["identity"] != exe
        || &control["executable.bound"] != exe
        || &control["scope.final.exe"] != exe
        || !pair(root)
        || &sources["directory.root.inode"] != root
        || root[0] != resources["root"]["device"]
        || root[1] != resources["root"]["inode"]
        || !sources["directory.root.vfsFlags"]
            .as_u64()
            .is_some_and(|f| f & 7 == 7)
        || !bind(&applied["credentials"], "status")
        || !bind(&applied["mounts"], "mountinfo")
        || !bind(&applied["label"], "apparmor.current")
        || applied["label"] != "docker-default (enforce)\n"
        || apparmor["name"] != "docker-default\n"
        || apparmor["mode"] != "enforce\n"
        || apparmor["sha256"] != hash(&resources["loaded_apparmor_sha256"])?
        || apparmor != &sources["apparmor.loaded"]
        || devices != &sources["device.policy"]
        || !devices["id"].as_u64().is_some_and(|n| n > 0)
        || devices["sha256"] != hash(&policy["device_ebpf_sha256"])?
        || applied["seccompConversionSha256"] != hash(&policy["seccomp_conversion_sha256"])?
        || applied["seccompKernelSuffixSha256"] != hash(&policy["seccomp"]["suffix_sha256"])?
        || !leaf.is_object()
        || !bind(&namespace["interfaces"], "net.dev")
        || !bind(&namespace["routes"], "net.route")
        || threads.is_empty()
        || threads.len() > 48
        || threads.len() != filters.len()
        || !threads.contains(&init["pid"])
        || control["threads.initial"] != applied["threads"]
        || control["threads.final"] != applied["threads"]
    {
        return Err(crossed());
    }
    if !principal_matches(text(sources, "status")?, uid, gid) {
        return Err(crossed());
    }
    for phase in ["initial", "final"] {
        let scope = format!("scope.{phase}");
        let cgroup = format!("containment.{phase}");
        let expected = &sources[format!("{scope}.expectedMembership")];
        if !expected.as_str().is_some_and(|s| !s.is_empty())
            || expected != &sources["scope.initial.expectedMembership"]
            || &control[format!("{scope}.parsedMembership")] != expected
            || &control[format!("{scope}.generation")] != init
            || &control[format!("{scope}.leaf")] != leaf
            || sources[cgroup] != applied["containment"]
        {
            return Err(crossed());
        }
    }
    for name in ["pid", "mnt", "ipc", "uts", "net", "cgroup", "user", "time"] {
        let target = &sources[format!("namespace.{name}.target")];
        let owner = &sources[format!("namespace.{name}.observer")];
        if !pair(target)
            || !pair(owner)
            || (target == owner) != matches!(name, "user" | "time")
            || target != &namespace["namespaces"][name]
        {
            return Err(crossed());
        }
    }
    let mut previous = 1;
    for tid in threads {
        let n = tid.as_u64().filter(|n| *n > previous).ok_or_else(crossed)?;
        previous = n;
        let filter = format!("seccomp.{n}");
        if !principal_matches(text(sources, &format!("thread.{n}.status"))?, uid, gid)
            || !filter_bytes(running, &filter, hash(&filters[&n.to_string()])?)
            || control[format!("{filter}.detach")] != true
            || control[format!("thread.{n}.stopped.parsedMembership")]
                != sources["scope.initial.expectedMembership"]
        {
            return Err(crossed());
        }
    }
    // Expected identities derive from independently chosen resource and
    // policy inputs, not from the applied record's observed PID/inode.
    let actor = json!({"schema":"work-engine.direct-runc.d7-actor.v1", "argv":CORE_ARGV,
        "image":hash(&resources["fixture_provenance_sha256"])?,
        "rootReceipt":hash(&resources["protected_root_receipt_sha256"])?,
        "startupClosure":hash(&resources["startup_closure_sha256"])?,
        "job":hash(&selected["hosted_job_sha256"])?, "principal":principal});
    let confinement = json!({"schema":"work-engine.direct-runc.d7-policy.v1", "kernelPolicy":policy,
        "loadedAppArmor":hash(&resources["loaded_apparmor_sha256"])?,
        "hostSelection":selection.sha256});
    Ok(HostedConfinement {
        observer: format!("direct-runc-observer:{observer}"),
        actor_sha256: raw_sha256(&serde_json::to_vec(&actor).map_err(|_| crossed())?),
        policy_sha256: raw_sha256(&serde_json::to_vec(&confinement).map_err(|_| crossed())?),
        // The Running witness pins the applied generation and the exact raw
        // observation; the earlier/later ledger joins were already checked.
        readback_sha256: ready_sha256.into(),
        builder_uid: uid,
        builder_gid: gid,
    })
}

fn pair(v: &Value) -> bool {
    v.as_array().is_some_and(|pair| {
        pair.len() == 2 && pair[0].is_u64() && pair[1].as_u64().is_some_and(|n| n > 0)
    })
}

fn id(v: &Value) -> Result<u32> {
    v.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| !matches!(*n, 0 | 65_534 | u32::MAX))
        .ok_or_else(crossed)
}

fn text<'a>(sources: &'a Value, name: &str) -> Result<&'a str> {
    let raw = &sources[name];
    let text = raw["text"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(crossed)?;
    if hash(&raw["sha256"])? != raw_sha256(text.as_bytes()) {
        return Err(crossed());
    }
    Ok(text)
}

fn filter_bytes(running: &Value, name: &str, expected: &str) -> bool {
    let sources = &running["sources"];
    let entry = &sources[name];
    if entry["sha256"] != expected {
        return false;
    }
    if entry["text"].is_string() {
        return text(sources, name).is_ok_and(|v| v.len() <= 32 * 1024 && v.len() % 8 == 0);
    }
    let Some(hex) = running["hexBySha256"][expected].as_str() else {
        return false;
    };
    if entry["encoding"] != "hex"
        || hex.len() > 64 * 1024
        || hex.len() % 16 != 0
        || hex.is_empty()
        || entry["bytes"] != hex.len() / 2
    {
        return false;
    }
    let digit = |b| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(10 + b - b'a'),
        _ => None,
    };
    let raw: Option<Vec<u8>> = hex
        .as_bytes()
        .chunks_exact(2)
        .map(|p| Some(digit(p[0])? << 4 | digit(p[1])?))
        .collect();
    raw.is_some_and(|raw| raw_sha256(&raw) == expected)
}

fn principal_matches(status: &str, uid: u32, gid: u32) -> bool {
    let exact = |field: &str, check: &dyn Fn(&str) -> bool| {
        let mut rows = status.lines().filter_map(|row| {
            let (key, value) = row.split_once(':')?;
            (key == field).then_some(value.trim())
        });
        rows.next().is_some_and(check) && rows.next().is_none()
    };
    [("Uid", uid), ("Gid", gid)].into_iter().all(|(field, id)| {
        exact(field, &|row| {
            row.split_ascii_whitespace()
                .map(|n| n.parse::<u32>().ok())
                .eq([Some(id); 4])
        })
    }) && [
        ("Groups", ""),
        ("NoNewPrivs", "1"),
        ("Seccomp", "2"),
        ("Seccomp_filters", "1"),
        ("Umask", "0077"),
        ("CapInh", "0000000000000000"),
        ("CapPrm", "0000000000000000"),
        ("CapEff", "0000000000000000"),
        ("CapBnd", "0000000000000000"),
        ("CapAmb", "0000000000000000"),
    ]
    .iter()
    .all(|(field, expected)| exact(field, &|value| value == *expected))
}
