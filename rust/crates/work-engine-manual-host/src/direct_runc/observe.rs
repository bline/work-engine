//! Observer-side evidence: actual procfs, cgroupfs, AppArmor and installed
//! kernel programs, not runc `state`/OCI request JSON. This module never
//! launches, writes workload input, authorizes cleanup, or consumes exit.
use super::containment::Frontier;
use super::policy::AppArmor;
use super::resources::{Prepared, is_sha, read_limit};
use super::{InitGeneration, InputIdentity, ReceiverPrincipal, invalid, seccomp, within};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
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
}

fn read(path: impl AsRef<Path>, limit: u64) -> io::Result<String> {
    String::from_utf8(read_limit(File::open(path)?, limit)?).map_err(invalid)
}

fn identity(m: &fs::Metadata) -> (u64, u64) {
    (m.dev(), m.ino())
}

pub(super) fn stdio(pid: u32, n: u8, mode: u32) -> io::Result<InputIdentity> {
    let m = fs::metadata(format!("/proc/{pid}/fd/{n}"))?;
    let info = read(format!("/proc/{pid}/fdinfo/{n}"), 4096)?;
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

fn mounts(proc: &Path, raw: &str) -> io::Result<()> {
    let mut seen = BTreeSet::new();
    let below = proc.join("root");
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
        let null = |p: &str| -> io::Result<bool> {
            let a = fs::metadata(below.join(p.trim_start_matches('/')))?;
            let b = fs::metadata(below.join("dev/null"))?;
            Ok(a.file_type().is_char_device()
                && (a.dev(), a.ino(), a.rdev()) == (b.dev(), b.ino(), b.rdev()))
        };
        let okay = match *target {
            "/" => *kind == "squashfs" && *root == "/" && has(&["ro", "nosuid", "nodev"]),
            "/proc" => *kind == "proc" && *root == "/" && has(&["ro", "nosuid", "nodev", "noexec"]),
            "/dev" => *kind == "tmpfs" && *root == "/" && has(&["rw", "nosuid", "noexec"]),
            "/tmp" => *kind == "tmpfs" && *root == "/" && has(&["rw", "nosuid", "nodev", "noexec"]),
            "/export" => has(&["rw", "nosuid", "nodev", "noexec"]),
            p if MASKED.contains(&p) => {
                (*kind == "tmpfs"
                    && *root == "/"
                    && has(&["ro"])
                    && fs::read_dir(below.join(p.trim_start_matches('/')))?
                        .next()
                        .is_none())
                    || null(p)?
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
    if !["/", "/proc", "/dev", "/tmp", "/export"]
        .iter()
        .all(|p| seen.contains(p))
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
        match fs::symlink_metadata(below.join(p.trim_start_matches('/'))) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
            Ok(_) => {
                return Err(invalid(format!(
                    "existing proc path lacks required mask: {p}"
                )));
            }
        }
    }
    Ok(())
}

fn namespaces(proc: &Path) -> io::Result<Value> {
    let mut names = BTreeMap::new();
    for name in ["pid", "mnt", "ipc", "uts", "net", "cgroup", "user", "time"] {
        let host = fs::metadata(format!("/proc/self/ns/{name}"))?;
        let target = fs::metadata(proc.join("ns").join(name))?;
        let shared = identity(&host) == identity(&target);
        if shared != matches!(name, "user" | "time") {
            return Err(invalid(format!("unexpected live {name} namespace")));
        }
        names.insert(name, identity(&target));
    }
    let net = read(proc.join("net/dev"), 4096)?;
    let interfaces = net
        .lines()
        .skip(2)
        .map(|l| l.split_once(':').map(|(k, _)| k.trim()))
        .collect::<Vec<_>>();
    let route = read(proc.join("net/route"), 4096)?;
    if interfaces != [Some("lo")] || route.lines().count() != 1 {
        return Err(invalid(
            "network namespace is not loopback-only and route-free",
        ));
    }
    // Stock runc brings `lo` up in its fresh network namespace. Kernels
    // with IPv6 enabled can therefore supply the local ::1/128 address.
    let ipv6 = match read(proc.join("net/if_inet6"), 4096) {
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

fn device_ids(dir: &File) -> io::Result<([u32; 2], u32)> {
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
    bpf(16, &mut query)?;
    Ok((ids, query.count))
}

pub(super) fn no_device_program(dir: &File) -> io::Result<()> {
    if device_ids(dir)?.1 != 0 {
        return Err(invalid(
            "preparation cgroup inherits an effective device program",
        ));
    }
    Ok(())
}

fn device_info(fd: &File) -> io::Result<(Program, String)> {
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

fn device_program(dir: &File, expected: &str) -> io::Result<Value> {
    let (ids, count) = device_ids(dir)?;
    if count != 1 || ids[0] == 0 {
        return Err(invalid("expected one effective device BPF program"));
    }
    let fd = unsafe { File::from_raw_fd(bpf(13, &mut [ids[0], 0, 0_u32])?) };
    let (program, digest) = device_info(&fd)?;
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
    Ok(device_info(&fd)?.1)
}

fn ptrace(request: libc::c_uint, tid: u32, address: usize, data: usize) -> io::Result<usize> {
    let r = unsafe { libc::ptrace(request, tid as libc::pid_t, address, data) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r as usize)
    }
}

fn filter(tid: u32, expected: &seccomp::Reference, deadline: Instant) -> io::Result<String> {
    // PTRACE_SEIZE/INTERRUPT, scoped to this bound generation and thread
    // inventory, does not supply a release or exit observation. No injected
    // signal, register access, tracing options, EXITKILL, or recovery attach.
    within(deadline)?;
    ptrace(libc::PTRACE_SEIZE, tid, 0, 0)?;
    let observed = (|| {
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
                if !libc::WIFSTOPPED(status)
                    || (status >> 16) != 128
                    || libc::WSTOPSIG(status) != libc::SIGTRAP
                {
                    return Err(invalid("not the bounded observer stop"));
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        const GET_FILTER: libc::c_uint = 0x420c;
        let n = ptrace(GET_FILTER, tid, 0, 0)?;
        if !(1..=4096).contains(&n) {
            return Err(invalid("unexpected applied seccomp filter size"));
        }
        let mut raw = vec![0_u64; n];
        if ptrace(GET_FILTER, tid, 0, raw.as_mut_ptr() as usize)? != n {
            return Err(invalid("applied seccomp changed during acquisition"));
        }
        let bytes = raw.iter().flat_map(|x| x.to_ne_bytes()).collect::<Vec<_>>();
        expected.verify(&bytes)?;
        Ok(crate::digest(&bytes))
    })();
    let detached = ptrace(libc::PTRACE_DETACH, tid, 0, 0);
    // On any unexpected stop or detach failure the observer exits and the
    // protected supervisor takes only the cleanup path. Do not continue.
    observed.and_then(|sha| detached.map(|_| sha))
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

impl ObserverPolicy<'_> {
    pub(super) fn attest(
        &self,
        prepared: &Prepared,
        frontier: &mut Frontier,
        init: &InitGeneration,
        pipes: StdioIdentity,
        running: bool,
        deadline: Instant,
    ) -> io::Result<Value> {
        within(deadline)?;
        let proc = PathBuf::from(format!("/proc/{}", init.pid));
        let dir = File::open(&proc)?;
        let proc = super::resources::fd_path(&dir);
        if InitGeneration::observe(&init.runtime_id, init.pid)? != *init {
            return Err(invalid("proc generation crossed"));
        }
        let containment = frontier.live(init)?;
        let executable = File::open(proc.join("exe"))?;
        if running {
            if identity(&executable.metadata()?) != identity(&prepared.node.metadata()?) {
                return Err(invalid(
                    "running init is not the selected receiver executable",
                ));
            }
        } else {
            super::stock_runtime::Closure::check_held(&executable)?;
            prepared.closure.check_held_maps(&proc, &executable)?;
        }
        if identity(&fs::metadata(proc.join("root"))?) != identity(&prepared.root.metadata()?)
            || identity(&fs::metadata(proc.join("root/export"))?)
                != identity(&prepared.output.metadata()?)
            || identity(&fs::metadata(proc.join("cwd"))?)
                != identity(&fs::metadata(proc.join("root/workspace"))?)
        {
            return Err(invalid(
                "init executable, root, cwd or applied export crossed",
            ));
        }
        if running {
            let environment = read_limit(File::open(proc.join("environ"))?, 4096)?;
            let env = environment
                .strip_suffix(b"\0")
                .ok_or_else(|| invalid("noncanonical receiver environment"))?;
            let mut vars = env.split(|b| *b == 0).collect::<Vec<_>>();
            vars.sort_unstable();
            let exact: [&[u8]; 4] = [
                b"HOME=/tmp",
                b"PATH=/usr/bin",
                b"PI_OFFLINE=1",
                b"WE_DIRECT_RUNC_STDIN=1",
            ];
            if vars != exact || read_limit(File::open(proc.join("cmdline"))?, 4096)?
                != b"/usr/bin/node\0/receiver/pi-coding.mjs\0--lifecycle-bridge\0--governed-synthetic\0" {
                return Err(invalid("running executable argument vector or environment differs"));
            }
        }
        for (fd, mode, pin) in [
            (0, libc::O_RDONLY, pipes.input),
            (1, libc::O_WRONLY, pipes.stdout),
            (2, libc::O_WRONLY, pipes.stderr),
        ] {
            if stdio(init.pid, fd, mode as u32)? != pin {
                return Err(invalid("exact target pipe crossed"));
            }
        }
        let status = read(proc.join("status"), 16384)?;
        credentials(&status, prepared.principal())?;
        let mountinfo = read(proc.join("mountinfo"), 65536)?;
        mounts(&proc, &mountinfo)?;
        let namespace = namespaces(&proc)?;
        let devices = device_program(frontier.capture()?, &self.selected.device_ebpf_sha256)?;
        let inventory = tids(&proc)?;
        if !inventory.contains(&init.pid) {
            return Err(invalid("thread leader missing"));
        }
        let mut filter_threads = BTreeMap::new();
        for tid in &inventory {
            // Access through /proc/<leader>/task, not an unrelated numeric
            // pid lookup. A thread replacement also crosses the snapshot.
            let source = proc.join("task").join(tid.to_string());
            let start = read(source.join("stat"), 4096)?;
            if policy_thread(running, init.pid, *tid) {
                credentials(&read(source.join("status"), 16384)?, prepared.principal())?;
                filter_threads.insert(*tid, filter(*tid, &self.selected.seccomp, deadline)?);
            }
            let start_ticks = |s: &str| {
                s.rsplit_once(") ")
                    .and_then(|(_, tail)| tail.split_ascii_whitespace().nth(19))
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|v| *v > 0)
            };
            if start_ticks(&start).is_none()
                || start_ticks(&start) != start_ticks(&read(source.join("stat"), 4096)?)
            {
                return Err(invalid("thread identity changed during filter readback"));
            }
        }
        if tids(&proc)? != inventory
            || InitGeneration::observe(&init.runtime_id, init.pid)? != *init
            || frontier.live(init)? != containment
        {
            return Err(invalid(
                "applied process or containment changed during observation",
            ));
        }
        let loaded = self.apparmor.check(deadline)?;
        let label = read(proc.join("attr/apparmor/current"), 256)?;
        if running {
            loaded.identify_task(label.as_bytes())?;
        }
        within(deadline)?;
        Ok(
            json!({"schema":1,"init":init,"running":running,"stdio":pipes,"credentials":status,"mounts":mountinfo,
            "namespace":namespace,"containment":containment,"deviceBpf":devices,"threads":inventory,
            "seccompObservedThreadSha256":filter_threads,
            "loadedAppArmor":loaded,"label":label,"seccompConversionSha256":self.selected.seccomp_conversion_sha256,
            "seccompKernelSuffixSha256":self.selected.seccomp.suffix_sha256}),
        )
    }
}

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
