//! Observer-side evidence: actual procfs, cgroupfs, AppArmor and installed
//! kernel programs, not runc `state`/OCI request JSON. This module never
//! launches, writes workload input, authorizes cleanup, or consumes exit.
mod evidence;

pub(super) use self::evidence::Evidence;
use super::containment::{Frontier, LiveFields};
use super::oci::{Payload, workspace_tool};
use super::policy::AppArmor;
use super::resources::{Prepared, is_sha};
use super::{InitGeneration, InputIdentity, ReceiverPrincipal, invalid, seccomp, within};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PolicyPin {
    pub seccomp_conversion_sha256: String,
    pub seccomp: seccomp::Reference,
    pub device_ebpf_sha256: String,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StdioIdentity {
    pub input: InputIdentity,
    pub stdout: InputIdentity,
    pub stderr: InputIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<InputIdentity>,
}

pub(super) fn vfs_flags(f: &File) -> io::Result<u64> {
    let mut out = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    super::zero(unsafe { libc::fstatvfs(f.as_raw_fd(), out.as_mut_ptr()) })?;
    Ok(unsafe { out.assume_init() }.f_flag)
}

fn identity(m: &fs::Metadata) -> (u64, u64) {
    (m.dev(), m.ino())
}

pub(super) fn stdio(pid: u32, n: u32, mode: u32) -> io::Result<InputIdentity> {
    sample_stdio(pid, n, mode, |_| ())
}

pub(super) fn sample_stdio(
    pid: u32,
    n: u32,
    mode: u32,
    record: impl FnOnce(Value),
) -> io::Result<InputIdentity> {
    let meta = fs::metadata(format!("/proc/{pid}/fd/{n}"));
    let raw = File::open(format!("/proc/{pid}/fdinfo/{n}"))
        .and_then(|f| super::resources::read_limit(f, 4096));
    record(json!({
        "fd":n, "requiredKind":"fifo", "requiredAccess":mode,
        "metadata": meta.as_ref().map_or_else(
            evidence::error, |m| json!({"device":m.dev(),"inode":m.ino(),"mode":m.mode()})),
        "fdinfo": raw.as_ref().map_or_else(evidence::error, |b| match std::str::from_utf8(b) {
            Ok(s) => json!({"text":s}),
            Err(_) => json!({"hex":super::resources::hex(b)}),
        }),
    }));
    pipe_readback(&meta?, std::str::from_utf8(&raw?).map_err(invalid)?, mode)
}

pub(super) fn sealed_relay(pid: u32, expected: InputIdentity) -> io::Result<()> {
    sealed_read_pipe(pid, 3, expected)
}

pub(super) fn sealed_read_pipe(pid: u32, slot: u32, expected: InputIdentity) -> io::Result<()> {
    let meta = fs::metadata(format!("/proc/{pid}/fd/{slot}"))?;
    if stdio(pid, slot, libc::O_RDONLY as u32)? != expected
        || identity(&meta) != (expected.device, expected.inode)
        || !root_pipe_seal(&meta)
    {
        return Err(invalid("selected read endpoint is not the exact root-sealed pipe"));
    }
    Ok(())
}

fn root_pipe_seal(meta: &fs::Metadata) -> bool {
    (meta.uid(), meta.gid(), meta.mode() & 0o7777) == (0, 0, 0)
}

fn pipe_readback(m: &fs::Metadata, info: &str, mode: u32) -> io::Result<InputIdentity> {
    let flags = info
        .lines()
        .filter_map(|line| line.strip_prefix("flags:\t"))
        .map(|s| u32::from_str_radix(s, 8))
        .collect::<Result<Vec<_>, _>>()
        .map_err(invalid)?;
    if !m.file_type().is_fifo()
        || !matches!(flags.as_slice(), [f] if f & libc::O_ACCMODE as u32 == mode)
    {
        return Err(invalid("target stdio is not the required pipe/access mode"));
    }
    Ok(InputIdentity {
        device: m.dev(),
        inode: m.ino(),
    })
}

fn credentials(raw: &str, principal: ReceiverPrincipal) -> io::Result<()> {
    let mut fields = BTreeMap::new();
    for s in raw.lines() {
        let (key, value) = s
            .split_once(':')
            .ok_or_else(|| invalid("invalid proc status"))?;
        if fields.insert(key, value.trim()).is_some() {
            return Err(invalid("duplicate proc status field"));
        }
    }
    let ids = |key, expected: u32| -> bool {
        fields.get(key).map(|r| {
            r.split_ascii_whitespace()
                .map(str::parse::<u32>)
                .collect::<Result<Vec<_>, _>>()
        }) == Some(Ok(vec![expected; 4]))
    };
    if !ids("Uid", principal.uid)
        || !ids("Gid", principal.gid)
        || fields.get("Groups") != Some(&"")
        || ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"]
            .iter()
            .any(|key| fields.get(key) != Some(&"0000000000000000"))
        || fields.get("NoNewPrivs") != Some(&"1")
        || fields.get("Seccomp") != Some(&"2")
        || fields.get("Seccomp_filters") != Some(&"1")
        || fields.get("Umask") != Some(&"0077")
    {
        return Err(invalid(
            "applied credentials, caps, no-new-privs or seccomp shape differs",
        ));
    }
    Ok(())
}

const MASKED: &[&str] = &[
    "/proc/acpi",
    "/proc/asound",
    "/proc/interrupts",
    "/proc/kcore",
    "/proc/keys",
    "/proc/latency_stats",
    "/proc/sched_debug",
    "/proc/scsi",
    "/proc/timer_list",
    "/proc/timer_stats",
];
const READONLY: &[&str] = &[
    "/proc/bus",
    "/proc/fs",
    "/proc/irq",
    "/proc/sys",
    "/proc/sysrq-trigger",
];

type MountNodes = BTreeMap<&'static str, (io::Result<bool>, io::Result<bool>, io::Result<bool>)>;

fn mount_nodes(below: &Path, capture: &mut Evidence) -> MountNodes {
    let null = fs::metadata(below.join("dev/null"));
    let _ = capture.sample(
        "mount-node/dev/null",
        null.as_ref()
            .map(|m| (identity(m), m.mode(), m.rdev()))
            .map_err(invalid),
    );
    let mut nodes = BTreeMap::new();
    for &p in MASKED.iter().chain(READONLY) {
        let path = below.join(p.trim_start_matches('/'));
        let leaf = fs::symlink_metadata(&path);
        let existence = match &leaf {
            Ok(m) => capture
                .sample(
                    &format!("mount-node{p}.exists"),
                    Ok((identity(m), m.mode(), m.rdev())),
                )
                .map(|_| true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                capture.sample(&format!("mount-node{p}.exists"), Ok(false))
            }
            Err(e) => capture.sample(&format!("mount-node{p}.exists"), Err(invalid(e))),
        };
        let empty = match &leaf {
            Ok(m) if m.is_dir() && MASKED.contains(&p) => fs::read_dir(&path)
                .and_then(|mut d| d.next().transpose())
                .map(|entry| entry.is_none()),
            _ => Ok(false),
        };
        let empty = capture.sample(&format!("mount-node{p}.empty-directory"), empty);
        let same_null = match (&leaf, &null) {
            (Ok(m), Ok(n)) => Ok(m.file_type().is_char_device()
                && (m.dev(), m.ino(), m.rdev()) == (n.dev(), n.ino(), n.rdev())),
            (Ok(m), Err(e)) if m.file_type().is_char_device() => Err(invalid(e)),
            _ => Ok(false),
        };
        let same_null = capture.sample(&format!("mount-node{p}.same-dev-null"), same_null);
        nodes.insert(p, (existence, empty, same_null));
    }
    nodes
}

fn mounts(raw: &str, nodes: &MountNodes, payload: Payload) -> io::Result<()> {
    let hosted = payload == Payload::HostedOneInit;
    let workspace_tool = payload == Payload::WorkspaceTool;
    let mut seen = BTreeSet::new();
    for row in raw.lines() {
        let (left, disk) = row
            .split_once(" - ")
            .ok_or_else(|| invalid("invalid mountinfo row"))?;
        let left = left.split_ascii_whitespace().collect::<Vec<_>>();
        let right = disk.split_ascii_whitespace().collect::<Vec<_>>();
        // No shared/master propagation. This fixture does not need any other
        // optional mount tag (including an idmapped root).
        let ([_, _, _, root, target, options], [kind, _, _]) = (left.as_slice(), right.as_slice())
        else {
            return Err(invalid("unexpected mount topology or propagation"));
        };
        let flags = options.split(',').collect::<BTreeSet<_>>();
        let has = |required: &[&str]| required.iter().all(|s| flags.contains(s));
        let observed = |field: &io::Result<bool>| field.as_ref().copied().map_err(invalid);
        let okay = match *target {
            "/" => *kind == "squashfs" && *root == "/" && has(&["ro", "nosuid", "nodev"]),
            "/proc" => *kind == "proc" && *root == "/" && has(&["ro", "nosuid", "nodev", "noexec"]),
            "/dev" => *kind == "tmpfs" && *root == "/" && has(&["rw", "nosuid", "noexec"]),
            "/tmp" | "/workspace" if workspace_tool => *kind == "tmpfs" && *root == "/"
                && has(&["rw", "nosuid", "nodev", "noexec"])
                && right[2].split(',').any(|s| s == "noswap"),
            "/scratch" if workspace_tool => *kind == "tmpfs" && *root == "/"
                && has(&["rw", "nosuid", "nodev"]) && !flags.contains("noexec")
                && right[2].split(',').any(|s| s == "noswap"),
            "/tmp" => *kind == "tmpfs" && *root == "/" && has(&["rw", "nosuid", "nodev", "noexec"]),
            "/export" if !workspace_tool => has(&["rw", "nosuid", "nodev", "noexec"]),
            "/profile" | "/config" if hosted => has(&["ro", "nosuid", "nodev", "noexec"]),
            "/spool" if hosted => *kind == "tmpfs" && *root == "/"
                && has(&["rw", "nosuid", "nodev", "noexec"]),
            p if MASKED.contains(&p) => {
                let (_, empty, same_null) = &nodes[p];
                (*kind == "tmpfs" && *root == "/" && has(&["ro"]) && observed(empty)?)
                    || observed(same_null)?
            }
            p if READONLY.contains(&p) => {
                *kind == "proc" && has(&["ro", "nosuid", "nodev", "noexec"])
            }
            _ => false,
        };
        if !okay || !seen.insert(*target) {
            return Err(invalid(format!("applied mount differs: {target}")));
        }
    }
    let extra: &[&str] = match payload {
        Payload::WorkspaceTool => &["/workspace", "/scratch"],
        Payload::HostedOneInit => &["/export", "/profile", "/config", "/spool"],
        _ => &["/export"],
    };
    if !["/", "/proc", "/dev", "/tmp"].iter().chain(extra).all(|p| seen.contains(p))
    {
        return Err(invalid("required applied mount missing"));
    }
    for p in MASKED
        .iter()
        .chain(READONLY)
        .filter(|p| !seen.contains(**p))
    {
        // runc skips kernel-dependent missing proc entries, never an
        // existing unprotected one, including a dangling symlink.
        if *nodes[p].0.as_ref().map_err(invalid)? {
            return Err(invalid(format!(
                "existing proc path lacks required mask: {p}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn hosted_mount_policy_requires_volatile_spool_and_read_only_metadata() {
    let base = "1 0 7:0 / / ro,nosuid,nodev - squashfs /dev/loop0 ro\n\
2 1 0:1 / /proc ro,nosuid,nodev,noexec - proc proc ro\n\
3 1 0:2 / /dev rw,nosuid,noexec - tmpfs tmpfs rw\n\
4 1 0:3 / /tmp rw,nosuid,nodev,noexec - tmpfs tmpfs rw\n\
5 1 8:0 /out /export rw,nosuid,nodev,noexec - ext4 /dev/root rw\n";
    let extension = "6 1 8:0 /public /profile ro,nosuid,nodev,noexec - ext4 /dev/root rw\n\
7 1 8:0 /public-cfg /config ro,nosuid,nodev,noexec - ext4 /dev/root rw\n\
8 1 0:4 / /spool rw,nosuid,nodev,noexec - tmpfs tmpfs rw\n";
    let nodes = || MASKED.iter().chain(READONLY).map(|&p| (p, (Ok(false), Ok(false), Ok(false)))).collect();
    let raw = format!("{base}{extension}");
    assert!(mounts(base, &nodes(), Payload::Receiver).is_ok());
    assert!(mounts(base, &nodes(), Payload::HostedOneInit).is_err());
    assert!(mounts(&raw, &nodes(), Payload::HostedOneInit).is_ok());
    assert!(mounts(&raw, &nodes(), Payload::Receiver).is_err());
    assert!(mounts(&raw.replace("/profile ro,", "/profile rw,"), &nodes(), Payload::HostedOneInit).is_err());
    assert!(mounts(&raw.replace("/spool rw,nosuid,nodev", "/spool rw,nosuid"), &nodes(), Payload::HostedOneInit).is_err());
    assert!(mounts(&raw.replace("tmpfs tmpfs rw\n", "ext4 /dev/root rw\n"), &nodes(), Payload::HostedOneInit).is_err());
    let scoped = base.replace("/tmp rw,nosuid,nodev,noexec - tmpfs tmpfs rw", "/tmp rw,nosuid,nodev,noexec - tmpfs tmpfs rw,noswap")
        .replace("5 1 8:0 /out /export rw,nosuid,nodev,noexec - ext4 /dev/root rw\n",
            "5 1 0:5 / /workspace rw,nosuid,nodev,noexec - tmpfs tmpfs rw,noswap\n6 1 0:6 / /scratch rw,nosuid,nodev - tmpfs tmpfs rw,noswap\n");
    assert!(mounts(&scoped, &nodes(), Payload::WorkspaceTool).is_ok());
    assert!(mounts(&scoped, &nodes(), Payload::Receiver).is_err());
    assert!(mounts(&scoped.replace("rw,noswap", "rw"), &nodes(), Payload::WorkspaceTool).is_err());
    assert!(mounts(&format!("{scoped}{extension}"), &nodes(), Payload::WorkspaceTool).is_err());
    assert!(mounts(&scoped.replace("/scratch rw,nosuid,nodev", "/scratch rw,nosuid,nodev,noexec"), &nodes(), Payload::WorkspaceTool).is_err());
}

fn namespaces(proc: &Path, capture: &mut Evidence) -> io::Result<Value> {
    let net = capture.text("net.dev", proc.join("net/dev"), 4096);
    let route = capture.text("net.route", proc.join("net/route"), 4096);
    let inet6 = capture.text("net.if_inet6", proc.join("net/if_inet6"), 4096);
    // IPv6 routes are diagnostic input, not a changed admission predicate.
    let _ = capture.read("net.ipv6_route", proc.join("net/ipv6_route"), 8192);
    let mut names = BTreeMap::new();
    let mut mismatch = None;
    for name in ["pid", "mnt", "ipc", "uts", "net", "cgroup", "user", "time"] {
        let host = capture.sample(
            &format!("namespace.{name}.observer"),
            fs::metadata(format!("/proc/self/ns/{name}")).map(|m| identity(&m)),
        );
        let target = capture.sample(
            &format!("namespace.{name}.target"),
            fs::metadata(proc.join("ns").join(name)).map(|m| identity(&m)),
        );
        match (host, target) {
            (Ok(host), Ok(target)) => {
                if (host == target) != matches!(name, "user" | "time") {
                    mismatch.get_or_insert_with(|| {
                        invalid(format!("unexpected live {name} namespace"))
                    });
                }
                names.insert(name, target);
            }
            (Err(e), _) | (_, Err(e)) => {
                mismatch.get_or_insert(e);
            }
        }
    }
    if let Some(e) = mismatch {
        return Err(e);
    }
    let net = net?;
    let route = route?;
    let interfaces = net
        .lines()
        .skip(2)
        .map(|l| l.split_once(':').map(|(k, _)| k.trim()))
        .collect::<Vec<_>>();
    if interfaces != [Some("lo")] || route.lines().count() != 1 {
        return Err(invalid(
            "network namespace is not loopback-only and route-free",
        ));
    }
    // Stock runc brings `lo` up in its fresh network namespace. Kernels
    // with IPv6 enabled can therefore supply the local ::1/128 address.
    let ipv6 = match inet6 {
        Ok(s) => Some(s),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if ipv6.as_deref().is_some_and(|raw| !loopback_ipv6(raw)) {
        return Err(invalid("unexpected IPv6 addresses"));
    }
    Ok(json!({"namespaces":names,"interfaces":net,"routes":route,"ipv6Addresses":ipv6}))
}

fn loopback_ipv6(raw: &str) -> bool {
    let mut rows = raw.lines();
    match rows.next() {
        None => true,
        Some(row) => {
            rows.next().is_none()
                && matches!(row.split_ascii_whitespace().collect::<Vec<_>>().as_slice(),
                    ["00000000000000000000000000000001", index, "80", "10", flags, "lo"]
                    if u32::from_str_radix(index, 16).is_ok_and(|i| i > 0)
                        && u32::from_str_radix(flags, 16).is_ok())
        }
    }
}

// Linux UAPI BPF_PROG_QUERY, BPF_PROG_GET_FD_BY_ID, BPF_OBJ_GET_INFO_BY_FD.
fn bpf<T>(cmd: u32, attr: &mut T) -> io::Result<i32> {
    let r = unsafe { libc::syscall(libc::SYS_bpf, cmd, &raw mut *attr, size_of::<T>()) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r as i32)
    }
}

#[repr(C)]
struct Query {
    target_fd: u32,
    attach_type: u32,
    query_flags: u32,
    attach_flags: u32,
    ids: u64,
    count: u32,
    pad: u32,
}
#[repr(C)]
struct InfoRequest {
    fd: u32,
    size: u32,
    info: u64,
}
#[repr(C, align(8))]
#[derive(Default)]
struct Program {
    kind: u32,
    id: u32,
    tag: [u8; 8],
    jit_len: u32,
    xlat_len: u32,
    jit: u64,
    xlat: u64,
}

fn device_ids(dir: &File, capture: Option<&mut Evidence>) -> io::Result<([u32; 2], u32)> {
    let mut ids = [0_u32; 2];
    let mut query = Query {
        target_fd: dir.as_raw_fd() as u32,
        attach_type: 6,
        query_flags: 1,
        attach_flags: 0,
        ids: ids.as_mut_ptr() as u64,
        count: ids.len() as u32,
        pad: 0,
    };
    let result = bpf(16, &mut query);
    if let Some(evidence) = capture {
        evidence.value(
            "device.query",
            json!({"ids":ids,"count":query.count,"attachFlags":query.attach_flags}),
        );
        if let Err(e) = &result {
            evidence.error("device.query.syscall", e);
        }
    }
    result?;
    Ok((ids, query.count))
}

pub(super) fn no_device_program(dir: &File) -> io::Result<()> {
    if device_ids(dir, None)?.1 != 0 {
        return Err(invalid(
            "preparation cgroup inherits an effective device program",
        ));
    }
    Ok(())
}

fn device_info(fd: &File, mut capture: Option<&mut Evidence>) -> io::Result<(Program, String)> {
    let mut code = [0_u8; 65536];
    let mut program = Program {
        xlat_len: code.len() as u32,
        xlat: code.as_mut_ptr() as u64,
        ..Default::default()
    };
    let mut attr = InfoRequest {
        fd: fd.as_raw_fd() as u32,
        size: size_of::<Program>() as u32,
        info: &raw mut program as u64,
    };
    bpf(15, &mut attr)?;
    let n = program.xlat_len as usize;
    if let Some(capture) = &mut capture {
        capture.value("device.info", json!({"id":program.id,"kind":program.kind,"tag":super::resources::hex(&program.tag),"translatedLen":n,"infoLen":attr.size}));
        capture.bytes("device.translated", &code[..n.min(code.len())]);
    }
    if program.id == 0
        || program.kind != 15
        || attr.size < 40
        || n == 0
        || n > code.len()
        || n % 8 != 0
    {
        return Err(invalid("invalid translated device cgroup program readback"));
    }
    Ok((program, crate::digest(&code[..n])))
}

fn device_program(dir: &File, expected: &str, capture: &mut Evidence) -> io::Result<Value> {
    capture.value("device.expected", json!(expected));
    let (ids, count) = device_ids(dir, Some(capture))?;
    if count != 1 || ids[0] == 0 {
        return Err(invalid("expected one effective device BPF program"));
    }
    let fd = unsafe { File::from_raw_fd(bpf(13, &mut [ids[0], 0, 0_u32])?) };
    let (program, digest) = device_info(&fd, Some(capture))?;
    if program.id != ids[0] || digest != expected {
        return Err(invalid(
            "effective device cgroup program differs from the independent pin",
        ));
    }
    Ok(json!({"id":program.id,"kernelTag":super::resources::hex(&program.tag),"sha256":digest}))
}

/// Obtain the verifier-translated reference from the independently derived
/// stock bytes on this kernel. This never attaches, pins or runs the program.
/// The only caller validates the complete exact input before this boundary.
pub(super) fn reference_device(bytes: &[u8]) -> io::Result<String> {
    #[repr(C)]
    struct Load {
        kind: u32,
        count: u32,
        insns: u64,
        license: u64,
        log_level: u32,
        log_size: u32,
        log_buf: u64,
        kernel_version: u32,
        flags: u32,
        name: [u8; 16],
        ifindex: u32,
        expected_attach_type: u32,
    }
    let mut attr = Load {
        kind: 15, // BPF_PROG_TYPE_CGROUP_DEVICE
        count: (bytes.len() / 8) as u32,
        insns: bytes.as_ptr() as u64,
        license: c"Apache".as_ptr() as u64,
        log_level: 0,
        log_size: 0,
        log_buf: 0,
        kernel_version: 0,
        flags: 0,
        name: [0; 16],
        ifindex: 0,
        expected_attach_type: 0, // stock uses the unspecified attach type here
    };
    let fd = unsafe { File::from_raw_fd(bpf(5, &mut attr)?) }; // BPF_PROG_LOAD
    Ok(device_info(&fd, None)?.1)
}

fn ptrace(request: libc::c_uint, tid: u32, address: usize, data: usize) -> io::Result<usize> {
    let r = unsafe { libc::ptrace(request, tid as libc::pid_t, address, data) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r as usize)
    }
}

fn filter(
    tid: u32,
    cut: &Cut<'_>,
    capture: &mut Evidence,
    at_stop: impl FnOnce(&mut Evidence) -> io::Result<()>,
) -> io::Result<FilterMeasurement> {
    // PTRACE_SEIZE/INTERRUPT, scoped to this bound generation and thread
    // inventory, does not supply a release or exit observation. No injected
    // signal, register access, tracing options, EXITKILL, or recovery attach.
    let deadline = cut.deadline;
    let seize = || cut.admit_seize(|| ptrace(libc::PTRACE_SEIZE, tid, 0, 0));
    let stop = || {
        ptrace(libc::PTRACE_INTERRUPT, tid, 0, 0)?;
        loop {
            within(deadline)?;
            let mut status = 0;
            let got =
                unsafe { libc::waitpid(tid as i32, &mut status, libc::__WALL | libc::WNOHANG) };
            if got < 0 {
                return Err(io::Error::last_os_error());
            }
            if got > 0 {
                return Ok((got, status));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    const GET_FILTER: libc::c_uint = 0x420c;
    filter_readback(
        tid,
        deadline,
        capture,
        seize,
        stop,
        at_stop,
        || cut.check(),
        || ptrace(GET_FILTER, tid, 0, 0),
        |raw| ptrace(GET_FILTER, tid, 0, raw.as_mut_ptr() as usize),
        || ptrace(libc::PTRACE_DETACH, tid, 0, 0),
    )
}

// Only a completed acquisition or an attempted read/content failure may
// reach this channel. Unadmitted acquisition is a cut-wide safety refusal.
struct FilterMeasurement(io::Result<Vec<u8>>);

fn acquire_filter(
    source: &str,
    capture: &mut Evidence,
    mut admit: impl FnMut() -> io::Result<()>,
    read_size: impl FnOnce() -> io::Result<usize>,
    read_data: impl FnOnce(&mut [u64]) -> io::Result<usize>,
) -> io::Result<FilterMeasurement> {
    if let Err(e) = admit() {
        capture.error(&format!("{source}.sizeAdmission"), &e);
        capture.skipped(&format!("{source}.sizeRequest"), "size admission refused");
        capture.skipped(&format!("{source}.dataRequest"), "size admission refused");
        return Err(e);
    }
    let announced = read_size();
    capture.critical(&format!("{source}.sizeAdmission"), json!(true));
    let n = match capture.guard(&format!("{source}.announcedInstructions"), announced) {
        Ok(n) if (1..=4096).contains(&n) => n,
        Ok(_) => {
            capture.skipped(
                &format!("{source}.dataRequest"),
                "invalid observed filter size",
            );
            return Ok(FilterMeasurement(Err(invalid(
                "unexpected applied seccomp filter size",
            ))));
        }
        Err(e) => {
            capture.skipped(&format!("{source}.dataRequest"), "size request failed");
            return Ok(FilterMeasurement(Err(e)));
        }
    };
    let mut raw = vec![0_u64; 4096];
    if let Err(e) = admit() {
        capture.error(&format!("{source}.dataAdmission"), &e);
        capture.skipped(&format!("{source}.dataRequest"), "data admission refused");
        return Err(e);
    }
    let returned = read_data(&mut raw);
    capture.critical(&format!("{source}.dataAdmission"), json!(true));
    let read = match capture.guard(&format!("{source}.returnedInstructions"), returned) {
        Ok(read) => read,
        Err(e) => return Ok(FilterMeasurement(Err(e))),
    };
    let bytes = raw[..read.min(raw.len())]
        .iter()
        .flat_map(|x| x.to_ne_bytes())
        .collect::<Vec<_>>();
    if read != n {
        capture.bytes(&format!("{source}.anomalousBytes"), &bytes);
        return Ok(FilterMeasurement(Err(invalid(
            "applied seccomp changed during acquisition",
        ))));
    }
    Ok(FilterMeasurement(Ok(bytes)))
}

fn filter_readback(
    tid: u32,
    deadline: Instant,
    capture: &mut Evidence,
    seize: impl FnOnce() -> io::Result<usize>,
    stop: impl FnOnce() -> io::Result<(libc::pid_t, libc::c_int)>,
    at_stop: impl FnOnce(&mut Evidence) -> io::Result<()>,
    admit: impl FnMut() -> io::Result<()>,
    read_size: impl FnOnce() -> io::Result<usize>,
    read_data: impl FnOnce(&mut [u64]) -> io::Result<usize>,
    detach: impl FnOnce() -> io::Result<usize>,
) -> io::Result<FilterMeasurement> {
    let source = format!("seccomp.{tid}");
    within(deadline)
        .and_then(|_| seize())
        .inspect_err(|e| capture.error(&format!("{source}.seize"), e))?;
    let controlled_stop = stop().and_then(|(waited, status)| {
        capture.critical(&format!("{source}.waitTid"), json!(waited));
        capture.critical(&format!("{source}.waitStatus"), json!(status));
        if waited != tid as i32
            || !libc::WIFSTOPPED(status)
            || (status >> 16) != libc::PTRACE_EVENT_STOP
            || libc::WSTOPSIG(status) != libc::SIGTRAP
        {
            return Err(invalid("not the bounded observer stop"));
        }
        Ok(())
    });
    let safe = controlled_stop
        .inspect_err(|e| capture.error(&format!("{source}.stop"), e))
        .and_then(|_| within(deadline))
        .and_then(|_| at_stop(capture));
    let observed = match safe {
        Ok(()) => acquire_filter(&source, capture, admit, read_size, read_data),
        Err(e) => {
            capture.skipped(
                &format!("{source}.sizeRequest"),
                "safe bound stop unavailable",
            );
            capture.skipped(
                &format!("{source}.dataRequest"),
                "safe bound stop unavailable",
            );
            Err(e)
        }
    };
    // Once seized, nothing above exits before this scoped attempt. Detach
    // is not an optional acquisition and is never gated by the clock.
    let detached = detach();
    match &observed {
        Ok(FilterMeasurement(Ok(bytes))) => capture.bytes(&source, bytes),
        Ok(FilterMeasurement(Err(e))) => capture.error(&source, e),
        Err(e) => capture.error(&format!("{source}.safety"), e),
    }
    let detach = format!("{source}.detach");
    match &detached {
        Ok(_) => capture.critical(&detach, json!(true)),
        Err(e) => capture.error(&detach, e),
    }
    match (observed, detached) {
        (Err(prior) | Ok(FilterMeasurement(Err(prior))), Err(e)) if capture.diagnostic => {
            Err(ObservationRefusal::Paired {
                source_label: source,
                prior,
                detach: e,
            }
            .into_error())
        }
        (Err(prior) | Ok(FilterMeasurement(Err(prior))), Err(e)) => Err(invalid(format!(
            "{source} acquisition refused: {prior}; detach failed: {e}"
        ))),
        (Ok(FilterMeasurement(Ok(_))), Err(e)) if capture.diagnostic => {
            Err(io::Error::new(e.kind(), ObservationRefusal::Detach(e)))
        }
        (Ok(FilterMeasurement(Ok(_))), Err(e)) => Err(e),
        (observed, Ok(_)) => observed,
    }
}

fn tids(proc: &Path) -> io::Result<BTreeSet<u32>> {
    let mut ids = BTreeSet::new();
    for entry in fs::read_dir(proc.join("task"))? {
        let id: u32 = entry?
            .file_name()
            .to_str()
            .ok_or_else(|| invalid("invalid thread leaf"))?
            .parse()
            .map_err(invalid)?;
        if id <= 1 || !ids.insert(id) || ids.len() > 48 {
            return Err(invalid("thread inventory exceeds fixture"));
        }
    }
    Ok(ids)
}

pub(super) struct ObserverPolicy<'a> {
    pub selected: &'a PolicyPin,
    pub apparmor: &'a AppArmor,
}

pub(super) struct Subject<'a> {
    root: &'a File,
    output: Option<&'a File>,
    executable: FileOrRef<'a>,
    startup: &'a File,
    closure: &'a super::stock_runtime::Closure,
    principal: ReceiverPrincipal,
    payload: super::oci::Payload,
    hosted_plan: Option<&'a super::OciPlan>,
    workspace_tool: Option<&'a workspace_tool::Scope>,
}

enum FileOrRef<'a> {
    Prepared(&'a File),
    Payload(File),
}

impl FileOrRef<'_> {
    fn file(&self) -> &File {
        match self {
            Self::Prepared(file) => file,
            Self::Payload(file) => file,
        }
    }
}

impl<'a> Subject<'a> {
    /// Bind the exact inert executable inside an already owned immutable root.
    /// This does not attest scratch freshness, placement or policy-reference custody.
    pub(super) fn diagnostic(
        root: &'a File,
        output: &'a File,
        startup: &'a File,
        closure: &'a super::stock_runtime::Closure,
        principal: ReceiverPrincipal,
    ) -> io::Result<Self> {
        closure.require_diagnostic(startup)?;
        if !principal.valid() {
            return Err(invalid("invalid diagnostic canary principal"));
        }
        let canary = super::resources::diagnostic_canary(root)?;
        Ok(Self {
            root,
            output: Some(output),
            executable: FileOrRef::Payload(canary),
            startup,
            closure,
            principal,
            payload: Payload::RootDiagnostic,
            hosted_plan: None,
            workspace_tool: None,
        })
    }
}

impl<'a> Subject<'a> {
    pub(super) fn prepared(p: &'a Prepared, plan: &'a super::OciPlan) -> Self {
        Self {
            root: &p.root,
            output: Some(&p.output),
            executable: FileOrRef::Prepared(&p.node),
            startup: &p.runtime,
            closure: &p.closure,
            principal: p.principal(),
            payload: plan.payload(),
            hosted_plan: plan.is_hosted().then_some(plan),
            workspace_tool: None,
        }
    }

    pub(super) fn workspace_tool(
        prepared: &'a Prepared,
        root: &'a File,
        scope: &'a workspace_tool::Scope,
        plan: &super::OciPlan,
    ) -> io::Result<Self> {
        let path = workspace_tool::ENTRY[0].strip_prefix('/').ok_or_else(|| invalid("tool entry not absolute"))?;
        let bash = super::resources::root_file(root, path)?;
        if !plan.is_hosted() || !bash.metadata()?.is_file() {
            return Err(invalid("running workspace tool entry is not selected"));
        }
        Ok(Self {
            root,
            output: None,
            executable: FileOrRef::Payload(bash),
            startup: &prepared.runtime,
            closure: &prepared.closure,
            principal: plan.principal(),
            payload: Payload::WorkspaceTool,
            hosted_plan: None,
            workspace_tool: Some(scope),
        })
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ArchiveRef {
    pub sha256: String,
    pub length: usize,
}

#[derive(Clone, Copy)]
pub(super) struct Cut<'a> {
    pub sink: &'a File,
    pub observer: &'a InitGeneration,
    pub init: &'a InitGeneration,
    pub pipes: StdioIdentity,
    pub running: bool,
    pub deadline: Instant,
    pub wall_until_ms: u64,
}

impl Cut<'_> {
    pub(super) fn check(&self) -> io::Result<()> {
        super::observer::cut_clock(self.wall_until_ms, self.deadline)
    }

    fn admit_seize<T>(&self, seize: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        // Admission, not an assertion about when the kernel sees the call.
        self.check()?;
        seize()
    }
}

impl ObserverPolicy<'_> {
    pub(super) fn attest(
        &self,
        subject: &Subject<'_>,
        frontier: &mut Frontier,
        cut: Cut<'_>,
        entry: impl FnOnce(&mut Evidence, bool) -> io::Result<()>,
    ) -> io::Result<(Value, ArchiveRef)> {
        let mut capture = Evidence::new();
        capture.diagnostic = matches!(subject.payload, super::oci::Payload::RootDiagnostic);
        attest_cut_with_capture(
            capture,
            &cut,
            || InitGeneration::observe(&cut.init.runtime_id, cut.init.pid),
            entry,
            |capture| self.collect(subject, frontier, &cut, capture),
            |sample| sample.evaluate(subject.principal, self.selected, subject.payload, &cut),
        )
    }

    fn collect(
        &self,
        subject: &Subject<'_>,
        frontier: &mut Frontier,
        cut: &Cut<'_>,
        capture: &mut Evidence,
    ) -> io::Result<CutReadback<'_>> {
        let Cut {
            init,
            pipes,
            running,
            ..
        } = *cut;
        capture.guard("scope.clock", cut.check())?;
        if (subject.payload == Payload::WorkspaceTool) != frontier.cpu_required()
            || (subject.payload == Payload::WorkspaceTool) != subject.workspace_tool.is_some()
        {
            return Err(invalid("observer workload shape crosses its selected frontier"));
        }
        let dir = path_directory(&PathBuf::from(format!("/proc/{}", init.pid)), false)
            .inspect_err(|e| capture.error("scope.proc.open", e))?;
        let proc = super::resources::fd_path(&dir);
        let leaf = match scope("scope.initial", capture, init, &proc, frontier) {
            Ok(id) => id,
            Err(e) => {
                capture.skipped("applied", "exact init scope not established");
                return Err(e);
            }
        };
        let mountinfo = capture.text("mountinfo", proc.join("mountinfo"), 65536);
        let status = capture.text("status", proc.join("status"), 16384);
        let label = capture.text("apparmor.current", proc.join("attr/apparmor/current"), 256);
        let namespace = namespaces(&proc, capture);
        let live = live_fields("containment.initial", capture, frontier, init.pid);
        // BPF inspection only needs the already bound leaf, not passing
        // limits, process count or cgroup topology predicates.
        let devices = frontier.capture().and_then(|fd| {
            if super::DirectoryIdentity::observe(fd)? != leaf {
                return Err(invalid("device query scope crossed"));
            }
            device_program(fd, &self.selected.device_ebpf_sha256, capture)
        });
        let devices = capture.sample("device.policy", devices);
        let inventory = capture.guard("threads.initial", tids(&proc));
        let loaded = self.apparmor.check_captured(cut.deadline, |key, value| {
            capture.value(format!("apparmor.loaded.{key}"), value);
        });
        let loaded = capture.sample("apparmor.loaded", loaded);
        let pipe_identities = [pipes.input, pipes.stdout, pipes.stderr];
        let relay_selected = subject.payload == super::oci::Payload::HostedOneInit;
        let relay_shape = match (relay_selected, pipes.relay) {
            (true, Some(pin)) if !pipe_identities.contains(&pin) => Ok(()),
            (false, None) => Ok(()),
            _ => Err(invalid("relay presence or identity crosses the selected payload")),
        };
        let relay_shape = capture.guard("stdio.relaySelection", relay_shape);
        let pipe_samples = [
            (0, libc::O_RDONLY, pipes.input),
            (1, libc::O_WRONLY, pipes.stdout),
            (2, libc::O_WRONLY, pipes.stderr),
        ].into_iter().chain(pipes.relay.map(|pin| (3, libc::O_RDONLY, pin)))
        .map(|(n, mode, pin)| {
            let meta = fs::metadata(proc.join(format!("fd/{n}")));
            let _ = capture.sample(
                &format!("stdio.{n}.metadata"),
                meta.as_ref()
                    .map(|m| (m.dev(), m.ino(), m.mode(), m.uid(), m.gid()))
                    .map_err(invalid),
            );
            let info = capture.text(
                &format!("stdio.{n}.fdinfo"),
                proc.join(format!("fdinfo/{n}")),
                4096,
            );
            capture.value(
                format!("stdio.{n}.expected"),
                json!({"identity":pin,"kind":"fifo","access":mode}),
            );
            let meta = meta?;
            if pipe_readback(&meta, &info?, mode as u32)? != pin
                || (n == 3 && !root_pipe_seal(&meta))
            {
                return Err(invalid("exact target pipe crossed or relay not sealed"));
            }
            Ok(())
        }).chain(std::iter::once(relay_shape)).collect();
        let executable = (|| {
            // Take an O_PATH handle first so a wrong-file type cannot turn
            // opening the subject into a read of an arbitrary stream.
            let f = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_NONBLOCK)
                .open(proc.join("exe"))?;
            let meta = f.metadata()?;
            let seen = identity(&meta);
            capture.value(
                "executable.identity",
                json!({"identity":seen,"mode":meta.mode(),"uid":meta.uid(),"links":meta.nlink()}),
            );
            if !meta.is_file() {
                return Err(invalid("selected executable is not a regular file"));
            }
            if running {
                let expected = identity(&subject.executable.file().metadata()?);
                capture.value("executable.expected", json!(expected));
                if seen != expected {
                    return Err(invalid(
                        "running init is not the selected payload executable",
                    ));
                }
                if matches!(subject.payload, super::oci::Payload::RootDiagnostic) {
                    let maps = capture.read("maps", proc.join("maps"), 256 * 1024)?;
                    super::stock_runtime::check_diagnostic_payload_maps(&maps, &f)?;
                }
            } else {
                let f = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(super::resources::fd_path(&f))?;
                subject
                    .closure
                    .check_held_captured(&f, subject.startup, |key, value| {
                        capture.value(format!("executable.held.{key}"), value);
                    })?;
                let maps = capture.read("maps", proc.join("maps"), 256 * 1024)?;
                subject.closure.check_held_maps(&maps, &f)?;
            }
            Ok(seen)
        })();
        let executable = capture.guard("executable.bound", executable);
        let root = path_directory(&proc.join("root"), true);
        let root = measured_directory("directory.root", capture, root);
        let root_pin = capture.sample(
            "directory.root.expected",
            subject.root.metadata().map(|m| identity(&m)),
        );
        // Path traversal needs an exact root inode, not successful root
        // mount policy/readback. A flags read failure is independently retained.
        let rooted = executable.is_ok()
            && matches!((&root,&root_pin), (Ok(seen),Ok(expected)) if seen.inode.as_ref().is_ok_and(|i| i == expected));
        let (nodes, export, cwd, workspace, args) = if rooted {
            let root_fd = &root.as_ref().unwrap().fd;
            let below = super::resources::fd_path(root_fd);
            let nodes = Some(mount_nodes(&below, capture));
            let export = if let Some(tool) = subject.workspace_tool {
                let rows = mountinfo.as_ref().map_err(invalid);
                rows.and_then(|rows| tool_directories(tool, subject.principal, &below, rows, capture))
            } else { measured_directory(
                "directory.export",
                capture,
                path_directory(&below.join("export"), false),
            )
            .and_then(|got| {
                let expected = capture.sample(
                    "directory.export.expected",
                    subject.output.ok_or_else(|| invalid("receiver export backing missing"))?
                        .metadata().map(|m| identity(&m)),
                )?;
                if got.inode? != expected {
                    return Err(invalid("applied export crossed"));
                }
                got.mount?;
                got.flags?;
                Ok(())
            }) };
            let hosted = subject.hosted_plan.map_or(Ok(()), |plan| {
                let rows = mountinfo.as_ref().map_err(invalid)?;
                hosted_directories(plan, &below, rows, capture)
            });
            let export = export.and(hosted);
            let cwd = capture.sample(
                "directory.cwd",
                fs::metadata(proc.join("cwd")).map(|m| identity(&m)),
            );
            let workspace = capture.sample(
                "directory.workspace",
                fs::metadata(below.join("workspace")).map(|m| identity(&m)),
            );
            let args = if running {
                let args = checked_arguments(&proc, capture, subject.payload);
                if subject.workspace_tool.is_some() {
                    let fds = capture.sample("stdio.exactFdInventory", tool_fd_inventory(&proc));
                    args.and(fds)
                } else { args }
            } else {
                Ok(())
            };
            (nodes, export, cwd, workspace, args)
        } else {
            capture.skipped(
                "root.children",
                "exact executable or root identity not established; no target-root traversal",
            );
            capture.skipped(
                "arguments",
                "exact executable or root identity not established; no target data copied",
            );
            let e = || invalid("exact executable or root identity unavailable");
            (None, Err(e()), Err(e()), Err(e()), Err(e()))
        };

        // No policy mismatch above is consumed before independent thread
        // sampling. A trusted executable, protected scope, identity-stable
        // threads and clean detach (not passing mount/caps/device/etc.) gate
        // the sensitive ptrace read.
        let scan = route_thread_scan(cut, executable, inventory, capture, |exe, tid, ev| {
            ev.guard("seccomp.admissionClock", cut.check())?;
            let where_at = format!("thread.{tid}.scope");
            if scope(&where_at, ev, init, &proc, frontier)? != leaf {
                return Err(invalid("cgroup identity changed before thread observation"));
            }
            if capture_exe(&where_at, ev, &proc)? != exe {
                return Err(invalid("executable changed before thread observation"));
            }
            let source = proc.join("task").join(tid.to_string());
            let before = thread_ticks(ev, &format!("thread.{tid}.stat.before"), &source)?;
            let (status, raw) = if policy_thread(running, init.pid, tid) {
                let status = ev.text(
                    &format!("thread.{tid}.status"),
                    source.join("status"),
                    16384,
                );
                let raw = filter(tid, cut, ev, |ev| {
                    let stopped = format!("thread.{tid}.stopped");
                    let ticks = thread_ticks(ev, &format!("{stopped}.stat"), &source);
                    let observed_exe = capture_exe(&stopped, ev, &proc);
                    // Verify the exact thread's membership, not only
                    // the leader, at the consuming filter boundary.
                    let membership = ev
                        .read(
                            &format!("{stopped}.membership"),
                            source.join("cgroup"),
                            4096,
                        )
                        .and_then(|raw| super::resources::parse_membership(&raw));
                    let membership = ev.guard(&format!("{stopped}.parsedMembership"), membership);
                    if ticks? != before || observed_exe? != exe || membership? != frontier.path {
                        return Err(invalid("thread identity or scope crossed at ptrace stop"));
                    }
                    Ok(())
                })?;
                (Some(status), Some(raw.0))
            } else {
                (None, None)
            };
            let after = thread_ticks(ev, &format!("thread.{tid}.stat.after"), &source)?;
            if before != after {
                return Err(invalid("thread identity changed during readback"));
            }
            Ok(ThreadRead { status, raw })
        });

        let end_scope = scope("scope.final", capture, init, &proc, frontier);
        let end_inventory = capture.guard("threads.final", tids(&proc));
        let end_live = live_fields("containment.final", capture, frontier, init.pid);
        let end_exe = capture_exe("scope.final", capture, &proc);

        Ok(CutReadback {
            leaf,
            mountinfo,
            status,
            label,
            namespace,
            live,
            devices,
            loaded,
            pipe_samples,
            root,
            root_pin,
            nodes,
            export,
            cwd,
            workspace,
            args,
            scan,
            end_scope,
            end_inventory,
            end_live,
            end_exe,
        })
    }
}

#[cfg(test)]
pub(super) fn attest_cut<M, T>(
    cut: &Cut<'_>,
    current: impl FnMut() -> io::Result<InitGeneration>,
    entry: impl FnOnce(&mut Evidence, bool) -> io::Result<()>,
    collect: impl FnOnce(&mut Evidence) -> io::Result<M>,
    evaluate: impl FnOnce(M) -> io::Result<T>,
) -> io::Result<(T, ArchiveRef)> {
    attest_cut_with_capture(Evidence::new(), cut, current, entry, collect, evaluate)
}

fn attest_cut_with_capture<M, T>(
    mut capture: Evidence,
    cut: &Cut<'_>,
    mut current: impl FnMut() -> io::Result<InitGeneration>,
    entry: impl FnOnce(&mut Evidence, bool) -> io::Result<()>,
    collect: impl FnOnce(&mut Evidence) -> io::Result<M>,
    evaluate: impl FnOnce(M) -> io::Result<T>,
) -> io::Result<(T, ArchiveRef)> {
    let before = capture.guard("generation.before", current());
    let exact_before = before.as_ref().is_ok_and(|g| g == cut.init);
    let entry = entry(&mut capture, exact_before);
    let acquired = if exact_before && entry.is_ok() {
        collect(&mut capture)
    } else {
        capture.skipped(
            "applied",
            if exact_before {
                "cut entry refused before live observation"
            } else {
                "initial bound generation unavailable or crossed"
            },
        );
        entry.and(Err(invalid("proc generation crossed before observation")))
    };
    let after = capture.guard("generation.after", current());
    let generation_stable = exact_before && after.is_ok_and(|g| g == *cut.init);
    let verdict = acquired.and_then(evaluate);
    let clock = capture.guard("clock.beforePublish", cut.check());
    let result = verdict.and_then(|v| clock.map(|_| v));
    capture.finish(
        cut.sink,
        cut.init,
        cut.observer,
        cut.running,
        generation_stable,
        result,
    )
}

type Identity = (u64, u64);
type Threads = BTreeSet<u32>;
type ThreadReadback = BTreeMap<u32, ThreadRead>;
type LeafIdentity = super::DirectoryIdentity;

#[derive(Debug, thiserror::Error)]
enum ScanPrerequisite {
    #[error("initial executable binding unavailable: {0}")]
    Executable(#[source] io::Error),
    #[error("initial thread inventory unavailable: {0}")]
    Inventory(#[source] io::Error),
    #[error("initial thread inventory lacks bound leader {0}")]
    MissingLeader(u32),
}

// Only the diagnostic reply needs to preserve these individual causes
// under a second, smaller output budget. No predicate or priority changes.
#[derive(Debug, thiserror::Error)]
enum ObservationRefusal {
    #[error("{source_label} acquisition refused: {prior}; detach failed: {detach}")]
    Paired {
        source_label: String,
        prior: io::Error,
        detach: io::Error,
    },
    #[error("{0}")]
    Detach(io::Error),
    #[error("{0}")]
    ScanStopped(io::Error),
    #[error("diagnostic observation crossed generation or bound{suffix}", suffix = .0.as_ref().map(|e| format!("; prior cut refusal: {e}")).unwrap_or_default())]
    Scope(Option<io::Error>),
    #[error("{phase} observation archive failed: {write}{suffix}", suffix = prior.as_ref().map(|e| format!("; original refusal: {e}")).unwrap_or_default())]
    Archive {
        phase: &'static str,
        write: io::Error,
        prior: Option<io::Error>,
    },
}

impl ObservationRefusal {
    fn into_error(self) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, self)
    }
}

pub(super) fn diagnostic_causes(error: &io::Error) -> Vec<(&'static str, String)> {
    fn append(e: &io::Error, causes: &mut Vec<(&'static str, String)>) {
        match e
            .get_ref()
            .and_then(|e| e.downcast_ref::<ObservationRefusal>())
        {
            Some(ObservationRefusal::Paired {
                source_label,
                prior,
                detach,
            }) => {
                causes.push(("scan-stopped", format!("{source_label}: {prior}")));
                causes.push(("detach", detach.to_string()));
            }
            Some(ObservationRefusal::Detach(e)) => causes.push(("detach", e.to_string())),
            Some(ObservationRefusal::ScanStopped(e)) => {
                causes.push(("scan-stopped", e.to_string()))
            }
            Some(ObservationRefusal::Scope(prior)) => {
                causes.push(("cut-scope", "generation or capture bound crossed".into()));
                if let Some(prior) = prior {
                    append(prior, causes);
                }
            }
            Some(ObservationRefusal::Archive {
                phase,
                write,
                prior,
            }) => {
                causes.push((
                    if *phase == "held" {
                        "observed-held.json"
                    } else {
                        "observed-running.json"
                    },
                    write.to_string(),
                ));
                if let Some(prior) = prior {
                    append(prior, causes);
                }
            }
            None if e.get_ref().is_some_and(|e| e.is::<ScanPrerequisite>()) => {
                causes.push(("scan-not-entered", e.to_string()));
            }
            None => causes.push(("primary", e.to_string())),
        }
    }
    let mut causes = Vec::new();
    append(error, &mut causes);
    causes
}

enum ThreadScan {
    NotEntered(ScanPrerequisite),
    Stopped(io::Error),
    Sampled {
        executable: Identity,
        inventory: Threads,
        thread_data: ThreadReadback,
    },
}

fn route_thread_scan(
    cut: &Cut<'_>,
    executable: io::Result<Identity>,
    inventory: io::Result<Threads>,
    capture: &mut Evidence,
    mut measure: impl FnMut(Identity, u32, &mut Evidence) -> io::Result<ThreadRead>,
) -> ThreadScan {
    let leader = cut.init.pid;
    let (reason, omission) = match (executable, inventory) {
        (Err(e), _) => (
            ScanPrerequisite::Executable(e),
            "initial executable not bound",
        ),
        (_, Err(e)) => (
            ScanPrerequisite::Inventory(e),
            "initial thread inventory unreadable",
        ),
        (Ok(_), Ok(tids)) if !tids.contains(&leader) => (
            ScanPrerequisite::MissingLeader(leader),
            "initial thread inventory lacks bound leader",
        ),
        (Ok(exe), Ok(tids)) => {
            return match capture_threads(&tids, cut.running, leader, capture, |tid, ev| {
                measure(exe, tid, ev)
            }) {
                Ok(thread_data) => ThreadScan::Sampled {
                    executable: exe,
                    inventory: tids,
                    thread_data,
                },
                Err(e) => ThreadScan::Stopped(
                    if capture.diagnostic
                        && !e.get_ref().is_some_and(|e| e.is::<ObservationRefusal>())
                    {
                        io::Error::new(e.kind(), ObservationRefusal::ScanStopped(e))
                    } else {
                        e
                    },
                ),
            };
        }
    };
    capture.skipped("seccomp.thread-filters", omission);
    ThreadScan::NotEntered(reason)
}

// Deliberately contains results, not just values: ordinary policy drift
// does not short-circuit acquisition of later independent sources.
struct CutReadback<'a> {
    leaf: LeafIdentity,
    mountinfo: io::Result<String>,
    status: io::Result<String>,
    label: io::Result<String>,
    namespace: io::Result<Value>,
    live: io::Result<Value>,
    devices: io::Result<Value>,
    loaded: io::Result<&'a super::policy::LoadedProfile>,
    pipe_samples: Vec<io::Result<()>>,
    root: io::Result<DirectoryRead>,
    root_pin: io::Result<Identity>,
    nodes: Option<MountNodes>,
    export: io::Result<()>,
    cwd: io::Result<Identity>,
    workspace: io::Result<Identity>,
    args: io::Result<()>,
    scan: ThreadScan,
    end_scope: io::Result<LeafIdentity>,
    end_inventory: io::Result<Threads>,
    end_live: io::Result<Value>,
    end_exe: io::Result<Identity>,
}

impl CutReadback<'_> {
    fn evaluate(
        self,
        principal: ReceiverPrincipal,
        selected: &PolicyPin,
        payload: Payload,
        cut: &Cut<'_>,
    ) -> io::Result<Value> {
        let Cut {
            init,
            pipes,
            running,
            deadline,
            ..
        } = *cut;
        let Self {
            leaf,
            mountinfo,
            status,
            label,
            namespace,
            live,
            devices,
            loaded,
            pipe_samples,
            root,
            root_pin,
            nodes,
            export,
            cwd,
            workspace,
            args,
            scan,
            end_scope,
            end_inventory,
            end_live,
            end_exe,
        } = self;
        // Keep the collector's refusal visible even when ordinary policy
        // also differs. The origin is decided once at the scan boundary.
        let (exe, inventory, thread_data) = match scan {
            ThreadScan::NotEntered(reason) => {
                let kind = match &reason {
                    ScanPrerequisite::Executable(e) | ScanPrerequisite::Inventory(e) => e.kind(),
                    ScanPrerequisite::MissingLeader(_) => io::ErrorKind::InvalidData,
                };
                return Err(io::Error::new(kind, reason));
            }
            ThreadScan::Stopped(e) => return Err(e),
            ThreadScan::Sampled {
                executable,
                inventory,
                thread_data,
            } => (executable, inventory, thread_data),
        };
        let root = root?;
        if root.inode? != root_pin? || cwd? != workspace? {
            return Err(invalid("init root or cwd crossed"));
        }
        export?;
        args?;
        for pipe in pipe_samples {
            pipe?;
        }
        let status = status?;
        credentials(&status, principal)?;
        let mountinfo = mountinfo?;
        mounts(
            &mountinfo,
            &nodes.ok_or_else(|| invalid("selected root was not sampled"))?,
            payload,
        )?;
        if running && payload == Payload::WorkspaceTool
            && (inventory.len() != 1 || !inventory.contains(&init.pid))
        {
            return Err(invalid("workspace tool is not exactly its gated init"));
        }
        root_readback(&mountinfo, &root.mount?, root.flags?)?;
        let (namespace, devices, live) = (namespace?, devices?, live?);
        let (loaded, label) = (loaded?, label?);
        if running {
            loaded.identify_task(label.as_bytes())?;
        }
        let filters = evaluate_threads(thread_data, principal, &selected.seccomp)?;
        if end_scope? != leaf || end_inventory? != inventory || end_exe? != exe || end_live? != live
        {
            return Err(invalid(
                "applied process or containment changed during observation",
            ));
        }
        within(deadline)?;
        Ok(
            json!({"schema":1,"init":init,"running":running,"stdio":pipes,"credentials":status,"mounts":mountinfo,
            "namespace":namespace,"containment":live,"deviceBpf":devices,"threads":inventory,
            "seccompObservedThreadSha256":filters,"loadedAppArmor":loaded,"label":label,
            "seccompConversionSha256":selected.seccomp_conversion_sha256,
            "seccompKernelSuffixSha256":selected.seccomp.suffix_sha256}),
        )
    }
}

fn tool_fd_inventory(proc: &Path) -> io::Result<()> {
    let mut observed = BTreeSet::new();
    for fd in fs::read_dir(proc.join("fd"))? {
        let n = fd?.file_name();
        let n = n.to_str().and_then(|s| s.parse::<u8>().ok());
        if !matches!(n, Some(0..=2)) || !observed.insert(n.unwrap()) {
            return Err(invalid("workspace tool retained an unselected descriptor"));
        }
    }
    if observed != BTreeSet::from([0, 1, 2]) {
        return Err(invalid("workspace tool lost an exact stdio descriptor"));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn gated_workspace_tool_accepts_only_exact_stdio_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let fds = dir.path().join("fd");
    fs::create_dir(&fds).unwrap();
    for i in 0..3 { File::create(fds.join(i.to_string())).unwrap(); }
    assert!(tool_fd_inventory(dir.path()).is_ok());
    File::create(fds.join("3")).unwrap();
    assert!(tool_fd_inventory(dir.path()).is_err());
    fs::remove_file(fds.join("3")).unwrap();
    fs::remove_file(fds.join("0")).unwrap();
    assert!(tool_fd_inventory(dir.path()).is_err());
}

fn tool_directories(
    scope: &workspace_tool::Scope,
    principal: ReceiverPrincipal,
    below: &Path,
    rows: &str,
    ev: &mut Evidence,
) -> io::Result<()> {
    let slot = scope.site().allocation;
    let workspace_path = slot.parent().ok_or_else(|| invalid("tool has no keeper allocation"))?.join("workspace");
    let staged = super::resources::open(&workspace_path, true)?;
    let staged = ev.sample("directory.workspace.staged", super::DirectoryIdentity::observe(&staged))?;
    if &staged != scope.workspace() {
        return Err(invalid("selected keeper workspace was replaced"));
    }
    let chosen = [
        ("workspace", super::hosted::WORKSPACE_BYTES, super::hosted::WORKSPACE_INODES, false),
        ("tmp", workspace_tool::TMP_BYTES, workspace_tool::TMP_INODES, false),
        ("scratch", workspace_tool::SCRATCH_BYTES, workspace_tool::SCRATCH_INODES, true),
    ];
    let mut distinct = BTreeSet::new();
    for (target, bytes, inodes, executable) in chosen {
        let key = format!("directory.{target}");
        let got = measured_directory(&key, ev, path_directory(&below.join(target), false))?;
        let id = got.mount?;
        if !distinct.insert(id.device) || !directory_mount_row(rows, &id, &format!("/{target}"))
            || (target == "workspace" && (id.mount_id == staged.mount_id
                || (id.device, id.inode) != (staged.device, staged.inode)))
        {
            return Err(invalid("workspace tool applied backing does not match the retained mount"));
        }
        let flags = libc::ST_NOSUID | libc::ST_NODEV | if executable { 0 } else { libc::ST_NOEXEC };
        if got.flags? & (libc::ST_NOSUID | libc::ST_NODEV | libc::ST_NOEXEC | libc::ST_RDONLY) != flags {
            return Err(invalid("workspace tool applied VFS access differs"));
        }
        let meta = got.fd.metadata()?;
        let mut vfs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        super::zero(unsafe { libc::fstatvfs(got.fd.as_raw_fd(), vfs.as_mut_ptr()) })?;
        let vfs = unsafe { vfs.assume_init() };
        let capacity = ev.sample(&format!("{key}.capacity"), Ok((vfs.f_blocks.checked_mul(vfs.f_frsize), vfs.f_files)))?;
        if capacity != (Some(bytes), inodes)
            || (meta.uid(), meta.gid(), meta.mode() & 0o7777) != (principal.uid, principal.gid, 0o700)
        {
            return Err(invalid("workspace tool tmpfs owner or bounds differ"));
        }
    }
    Ok(())
}

fn directory_mount_row(rows: &str, id: &super::DirectoryIdentity, target: &str) -> bool {
    let device = format!("{}:{}", libc::major(id.device), libc::minor(id.device));
    rows.lines().any(|row| {
        let words = row.split_ascii_whitespace().take(5).collect::<Vec<_>>();
        matches!(words.as_slice(), [mount, _, dev, _, point] if
            mount.parse::<u64>() == Ok(id.mount_id) && *dev == device && *point == target)
    })
}

fn hosted_directories(
    plan: &super::OciPlan,
    below: &Path,
    rows: &str,
    ev: &mut Evidence,
) -> io::Result<()> {
    use super::resources::{hosted_spool, protected};
    let state = plan.allocation().join("pi-host");
    protected(&state, 0o700)?;
    for (target, source, readonly) in [
        ("spool", "coding-spool", false),
        ("profile", "coding-public", true),
        ("config", "coding-public-config", true),
    ] {
        let label = format!("directory.{target}");
        let source = if readonly { protected(&state.join(source), 0o755) } else { hosted_spool(plan) };
        let expected = ev.sample(&format!("{label}.expected"), source.and_then(|fd| {
            super::DirectoryIdentity::observe(&fd)
        }))?;
        let got = measured_directory(&label, ev, path_directory(&below.join(target), false))?;
        let id = got.mount?;
        let mandatory = libc::ST_NOSUID | libc::ST_NODEV | libc::ST_NOEXEC;
        let required = mandatory | if readonly { libc::ST_RDONLY } else { 0 };
        let mountpoint = format!("/{target}");
        if !directory_mount_row(rows, &id, &mountpoint) || id.mount_id == expected.mount_id
            || (id.device, id.inode) != (expected.device, expected.inode)
            || got.flags? & (mandatory | libc::ST_RDONLY) != required
        {
            return Err(invalid(format!("applied hosted mount {mountpoint} crossed")));
        }
    }
    Ok(())
}

fn root_readback(raw: &str, open_root: &LeafIdentity, flags: u64) -> io::Result<()> {
    let mandatory = libc::ST_RDONLY | libc::ST_NOSUID | libc::ST_NODEV;
    let expected_dev = format!(
        "{}:{}",
        libc::major(open_root.device),
        libc::minor(open_root.device)
    );
    // mounts() already required the unique, correctly shaped SquashFS row.
    // Independently bind it to the root descriptor and require the same VFS
    // protections there, rather than inferring effective flags from fstype.
    let joined = raw.lines().any(|row| {
        let words = row.split_ascii_whitespace().take(5).collect::<Vec<_>>();
        matches!(words.as_slice(), [mount, _, device, _, "/"]
            if mount.parse::<u64>() == Ok(open_root.mount_id) && *device == expected_dev)
    });
    if !joined || flags & mandatory != mandatory {
        return Err(invalid(
            "applied root fd differs from mount row or mandatory VFS flags",
        ));
    }
    Ok(())
}

fn path_directory(path: &Path, follow_leaf: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(
            libc::O_DIRECTORY | libc::O_NONBLOCK | if follow_leaf { 0 } else { libc::O_NOFOLLOW },
        )
        .open(path)
}

struct DirectoryRead {
    fd: File,
    inode: io::Result<(u64, u64)>,
    mount: io::Result<super::DirectoryIdentity>,
    flags: io::Result<u64>,
}

fn measured_directory(
    key: &str,
    ev: &mut Evidence,
    fd: io::Result<File>,
) -> io::Result<DirectoryRead> {
    let fd = fd.inspect_err(|e| ev.error(&format!("{key}.open"), e))?;
    let inode = ev.sample(&format!("{key}.inode"), fd.metadata().map(|m| identity(&m)));
    let mount = ev.sample(
        &format!("{key}.mount"),
        super::DirectoryIdentity::observe(&fd),
    );
    let flags = ev.sample(&format!("{key}.vfsFlags"), vfs_flags(&fd));
    Ok(DirectoryRead {
        fd,
        inode,
        mount,
        flags,
    })
}

fn capture_exe(label: &str, ev: &mut Evidence, proc: &Path) -> io::Result<(u64, u64)> {
    ev.guard(
        &format!("{label}.exe"),
        fs::metadata(proc.join("exe")).map(|m| identity(&m)),
    )
}

fn scope(
    label: &str,
    ev: &mut Evidence,
    init: &InitGeneration,
    proc: &Path,
    frontier: &mut Frontier,
) -> io::Result<super::DirectoryIdentity> {
    let generation = ev.guard(
        &format!("{label}.generation"),
        InitGeneration::observe(&init.runtime_id, init.pid),
    );
    let member = ev
        .read(&format!("{label}.membership"), proc.join("cgroup"), 4096)
        .and_then(|raw| super::resources::parse_membership(&raw));
    let member = ev.guard(&format!("{label}.parsedMembership"), member);
    ev.value(format!("{label}.expectedMembership"), json!(frontier.path));
    let id = ev.guard(
        &format!("{label}.leaf"),
        frontier
            .capture()
            .and_then(super::DirectoryIdentity::observe),
    );
    if generation? != *init || member? != frontier.path {
        return Err(invalid(
            "init generation outside exact workload containment",
        ));
    }
    id
}

fn live_fields(
    label: &str,
    ev: &mut Evidence,
    frontier: &mut Frontier,
    pid: u32,
) -> io::Result<Value> {
    let cpu_required = frontier.cpu_required();
    let measured = frontier.capture().map(|fd| {
        LiveFields::read(fd, cpu_required, |dir, name| {
            let raw = ev.read_opened(
                &format!("{label}.{name}"),
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(super::resources::fd_path(dir).join(name)),
                16 * 1024,
            )?;
            String::from_utf8(raw).map_err(invalid)
        })
    });
    let measured = measured.inspect_err(|e| ev.error(&format!("{label}.open"), e))?;
    let _ = ev.sample(&format!("{label}.leaf"), measured.identity());
    let _ = ev.sample(&format!("{label}.children"), measured.children());
    ev.sample(label, measured.verify(pid))
}

fn checked_arguments(
    proc: &Path,
    ev: &mut Evidence,
    payload: super::oci::Payload,
) -> io::Result<()> {
    // Only persist the exact expected synthetic tuple on success. An exec
    // race or mismatch is represented by hash/length or read error, never
    // foreign values (even in the private sink).
    let sample = |key: &str, ev: &mut Evidence, check: &dyn Fn(&[u8]) -> bool| {
        let raw = super::resources::read_limit(File::open(proc.join(key))?, 4096)?;
        let matches = check(&raw);
        if matches {
            ev.bytes(key, &raw);
        } else {
            ev.value(
                key,
                json!({"sha256":crate::digest(&raw), "length":raw.len(), "redacted":true}),
            );
        }
        if matches {
            Ok(())
        } else {
            Err(invalid("running argument vector or environment differs"))
        }
    };
    let selected = if payload == Payload::WorkspaceTool {
        workspace_tool::ENV
    } else {
        &["HOME=/tmp", "PATH=/usr/bin", "PI_OFFLINE=1", "WE_DIRECT_RUNC_STDIN=1"]
    };
    let mut expected = selected.iter().map(|s| s.as_bytes()).collect::<Vec<_>>();
    expected.sort_unstable();
    let env = sample("environ", ev, &|raw| {
        raw.strip_suffix(b"\0").is_some_and(|env| {
            let mut vars = env.split(|b| *b == 0).collect::<Vec<_>>();
            vars.sort_unstable();
            vars == expected
        })
    });
    let argv = sample("cmdline", ev, &|raw| raw == payload.proc_argv());
    let env = ev.sample("environ.check", env);
    let argv = ev.sample("cmdline.check", argv);
    env.and(argv)
}

fn thread_ticks(ev: &mut Evidence, key: &str, source: &Path) -> io::Result<u64> {
    let stat = ev.text(key, source.join("stat"), 4096)?;
    let ticks = stat
        .rsplit_once(") ")
        .and_then(|(_, tail)| tail.split_ascii_whitespace().nth(19))
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| invalid("thread identity unreadable"));
    ev.guard(&format!("{key}.startTicks"), ticks)
}

struct ThreadRead {
    status: Option<io::Result<String>>,
    raw: Option<io::Result<Vec<u8>>>,
}

fn capture_threads(
    tids: &BTreeSet<u32>,
    running: bool,
    leader: u32,
    ev: &mut Evidence,
    mut measure: impl FnMut(u32, &mut Evidence) -> io::Result<ThreadRead>,
) -> io::Result<BTreeMap<u32, ThreadRead>> {
    let mut data = BTreeMap::new();
    let mut unsafe_to_continue = None;
    for tid in tids.iter().copied() {
        if unsafe_to_continue.is_some() {
            ev.skipped(
                &format!("thread.{tid}"),
                "prior safety or detach refusal; no further ptrace",
            );
            continue;
        }
        if !policy_thread(running, leader, tid) {
            ev.skipped(
                &format!("seccomp.{tid}"),
                "stock pre-exec helper is not the held startup thread",
            );
        }
        match measure(tid, ev) {
            Ok(read) => {
                data.insert(tid, read);
            }
            Err(e) => {
                ev.error(&format!("thread.{tid}.safety"), &e);
                unsafe_to_continue = Some(e);
            }
        }
    }
    unsafe_to_continue.map_or(Ok(data), Err)
}

fn evaluate_threads(
    data: ThreadReadback,
    principal: ReceiverPrincipal,
    expected: &seccomp::Reference,
) -> io::Result<BTreeMap<u32, String>> {
    let mut filters = BTreeMap::new();
    for (tid, entry) in data {
        match (entry.status, entry.raw) {
            (Some(status), Some(raw)) => {
                credentials(&status?, principal)?;
                let raw = raw?;
                expected.verify(&raw)?;
                filters.insert(tid, crate::digest(&raw));
            }
            (None, None) => (),
            _ => return Err(invalid("incomplete observed thread policy")),
        }
    }
    Ok(filters)
}

#[cfg(test)]
#[path = "observe/cut_tests.rs"]
mod cut_tests;

// The pinned runc init locks its startup thread and patchbpf loads cBPF on
// that thread (no TSYNC). Go's pre-exec helper threads are part of the already
// verified stock executable, not receiver threads, and are destroyed by exec.
// After exec the independently observed receiver must have the exact filter
// and credentials on *every* live thread, with no stacked filter.
fn policy_thread(running: bool, init_pid: u32, thread_id: u32) -> bool {
    running || thread_id == init_pid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_ipv6_loopback_from_the_stock_network_namespace() {
        let lo = "00000000000000000000000000000001 01 80 10 80       lo\n";
        assert!(loopback_ipv6(""));
        assert!(loopback_ipv6(lo));
        assert!(!loopback_ipv6(&format!("{lo}{lo}")));
        assert!(!loopback_ipv6(&lo.replace(" lo", " eth0")));
        assert!(!loopback_ipv6(&lo.replace("00000001", "00000002")));
        assert!(!loopback_ipv6(&lo.replace("80 10", "40 00")));
    }

    #[test]
    fn created_checks_stock_exec_thread_and_running_checks_every_thread() {
        assert!(policy_thread(false, 41, 41));
        assert!(!policy_thread(false, 41, 42));
        assert!(policy_thread(true, 41, 41));
        assert!(policy_thread(true, 41, 42));
    }
}

impl PolicyPin {
    pub(super) fn validate(&self, selected: &str) -> io::Result<()> {
        self.seccomp.validate()?;
        if self.seccomp_conversion_sha256 != selected || !is_sha(&self.device_ebpf_sha256) {
            return Err(invalid(
                "independent effective-policy pins missing or crossed",
            ));
        }
        Ok(())
    }
}
