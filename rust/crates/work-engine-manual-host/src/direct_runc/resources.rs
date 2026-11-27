//! The launcher consumes a separately prepared read-only SquashFS view over
//! an ext4 immutable inode pinned under the trusted Host administrator.
//! A read-only bind of mutable data is not accepted.
use super::stock_runtime::{Closure, RUNC_LIMIT};
use super::{
    DirectoryIdentity, InitGeneration, InputIdentity, OciPlan, ReceiverPrincipal, ResourcePins,
    invalid, zero,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const SQUASHFS: i64 = 0x73717368;
const CGROUP2: i64 = 0x63677270;
const EXT4: i64 = 0xef53;
// x86_64 FS_IOC_GETFLAGS; the Linux ext4 handler returns a 32-bit flag word.
const FS_IOC_GETFLAGS: libc::c_ulong = 0x8008_6601;
const IMMUTABLE: libc::c_long = 0x10;
pub(super) const IMAGE_SHA256: &str =
    "ab34a39f36e40ea2eed7b4e16875b49c2c785155134ed6f85df16a00d9da5fb8";
pub(super) const IMAGE_LEN: u64 = 74_567_680;
const LOOP_GET_STATUS64: libc::c_ulong = 0x4c05;
const READ_ONLY_AUTOCLEAR: u32 = 1 | 4;
pub(super) const FIXTURE_PROVENANCE_SHA256: &str =
    "6f097d0520158523f9411fe5d1670a003e89d7fd3a688d33fe6d42ec78213e65";
pub(super) const STARTUP_CLOSURE_SHA256: &str =
    "6f004fa3d4203afa4c0cd048eb95df01adb9d7c962205b1a69b4959c88b8a798";
pub(super) const NODE_SHA256: &str =
    "3517c2df0b2f8cd7f422b4b8450ef81c6889f08eb03e281d6de9079b15e6a327";
const RECEIVER_BYTES: &[u8] = include_bytes!("../../receiver/pi-coding.mjs");

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RootReceipt {
    pub schema: u32,
    // Produced by the separate provisioner after verifying the image and the
    // closed fixture overlay. Runtime verifies the same sealed byte source.
    pub fixture_provenance_sha256: String,
    pub startup_closure_sha256: String,
    pub image_sha256: String,
    pub backing: InputIdentity,
    pub reservation_sha256: String,
    pub loop_number: u32,
    pub loop_rdev: u64,
    pub root: DirectoryIdentity,
    pub node_sha256: String,
    pub receiver_sha256: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reservation {
    pub schema: u32,
    pub attempt_id: String,
    pub principal: ReceiverPrincipal,
    pub owner_reference: String,
}

pub(super) fn immutable(file: &File, expected: InputIdentity) -> io::Result<()> {
    let m = file.metadata()?;
    let mut flags: libc::c_long = 0;
    if fs_type(file)? != EXT4
        || !m.is_file()
        || m.uid() != 0
        || m.gid() != 0
        || m.nlink() != 1
        || m.mode() & 0o7777 != 0o400
        || m.len() != IMAGE_LEN
        || (m.dev(), m.ino()) != (expected.device, expected.inode)
    {
        return Err(invalid("unprotected or crossed ext4 backing file"));
    }
    zero(unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_GETFLAGS, &raw mut flags) })?;
    if flags & IMMUTABLE == 0 {
        return Err(invalid("backing inode not kernel immutable"));
    }
    Ok(())
}

fn principal_reserved(plan: &OciPlan, receipt: &RootReceipt) -> io::Result<()> {
    let raw = read_private(&plan.allocation().join("receiver-reservation.json"), 4096)?;
    let reservation: Reservation = serde_json::from_slice(&raw)?;
    if crate::digest(&raw) != receipt.reservation_sha256
        || reservation.schema != 1
        || reservation.attempt_id != plan.attempt_id()
        || reservation.principal != plan.principal()
    {
        return Err(invalid("receiver reservation crosses protected selection"));
    }
    check_principal(reservation.principal, &reservation.owner_reference)
}

pub(super) fn check_principal(
    principal: ReceiverPrincipal,
    owner_reference: &str,
) -> io::Result<()> {
    let uid_overflow: u32 = fs::read_to_string("/proc/sys/kernel/overflowuid")?
        .trim()
        .parse()
        .map_err(invalid)?;
    let gid_overflow: u32 = fs::read_to_string("/proc/sys/kernel/overflowgid")?
        .trim()
        .parse()
        .map_err(invalid)?;
    if !principal.valid()
        || owner_reference.trim().is_empty()
        || owner_reference.len() > 512
        || owner_reference.chars().any(char::is_control)
        || principal.uid == uid_overflow
        || principal.gid == gid_overflow
    {
        return Err(invalid(
            "receiver is not the selected reserved Host principal",
        ));
    }
    Ok(())
}

#[repr(C)]
pub(super) struct LoopInfo64 {
    device: u64,
    inode: u64,
    rdevice: u64,
    offset: u64,
    size_limit: u64,
    number: u32,
    encryption: u32,
    key_size: u32,
    pub(super) flags: u32,
    file_name: [u8; 64],
    crypt_name: [u8; 64],
    key: [u8; 32],
    init: [u64; 2],
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn is_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn open(path: &Path, directory: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(
            libc::O_NOFOLLOW | libc::O_NONBLOCK | if directory { libc::O_DIRECTORY } else { 0 },
        )
        .open(path)
}

pub(super) fn fd_path(fd: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

pub(super) fn fs_type(fd: &File) -> io::Result<i64> {
    let mut s = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: fd remains open and s is writable.
    zero(unsafe { libc::fstatfs(fd.as_raw_fd(), s.as_mut_ptr()) })?;
    Ok(unsafe { s.assume_init() }.f_type)
}

pub(super) fn read_limit(file: File, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("observation exceeds its bound"));
    }
    Ok(bytes)
}

pub(super) fn read_private(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = open(path, false)?;
    let m = file.metadata()?;
    if !m.is_file()
        || m.uid() != 0
        || m.nlink() != 1
        || m.mode() & 0o7177 != 0
        || !(1..=limit).contains(&m.len())
    {
        return Err(invalid("not a bounded private root-owned file"));
    }
    let len = m.len();
    let bytes = read_limit(file, limit)?;
    if bytes.len() as u64 != len {
        return Err(invalid("protected file changed during read"));
    }
    Ok(bytes)
}

pub(super) fn root_file(root: &File, name: &str) -> io::Result<File> {
    use std::os::fd::FromRawFd;
    // openat2 RESOLVE_IN_ROOT | NO_MAGICLINKS | NO_XDEV. Absolute links are
    // resolved inside the retained mount; no host or nested mount fallback.
    let path = CString::new(name).map_err(|_| invalid("invalid root-relative file"))?;
    let how = [
        (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK) as u64,
        0,
        0x10 | 0x02 | 0x01,
    ];
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            path.as_ptr(),
            how.as_ptr(),
            size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

pub(super) fn hash(file: &File, limit: u64) -> io::Result<String> {
    let meta = file.metadata()?;
    if !meta.is_file() || !(1..=limit).contains(&meta.len()) {
        return Err(invalid("executable is not a bounded regular file"));
    }
    let mut out = Sha256::new();
    let mut off = 0;
    let mut buf = [0; 65536];
    loop {
        let n = file.read_at(&mut buf, off)?;
        if n == 0 {
            break;
        }
        off += n as u64;
        if off > meta.len() {
            return Err(invalid("executable changed"));
        }
        out.update(&buf[..n]);
    }
    if off != meta.len() {
        return Err(invalid("executable length changed"));
    }
    Ok(hex(&out.finalize()))
}

pub(super) fn protected(path: &Path, mode: u32) -> io::Result<File> {
    if !path.is_absolute() || path.canonicalize()? != path {
        return Err(invalid("protected resource path is not canonical"));
    }
    for parent in path.ancestors() {
        let meta = fs::symlink_metadata(parent)?;
        if !meta.is_dir()
            || meta.uid() != 0
            || meta.mode() & 0o022 != 0
            || (parent == path && meta.mode() & 0o7777 != mode)
        {
            return Err(invalid("resource directory is not in protected custody"));
        }
    }
    open(path, true)
}

pub(super) fn verify_fixture(root: &File) -> io::Result<File> {
    let node = root_file(root, "usr/bin/node")?;
    let receiver = root_file(root, "receiver/pi-coding.mjs")?;
    if !receiver.metadata()?.is_file()
        || hash(&node, RUNC_LIMIT * 4)? != NODE_SHA256
        || read_limit(receiver, 1024 * 1024)? != RECEIVER_BYTES
    {
        return Err(invalid("exact startup fixture bytes differ"));
    }
    Ok(node)
}

pub(super) fn receiver_sha256() -> String {
    crate::digest(RECEIVER_BYTES)
}

pub(super) struct Prepared {
    pub(super) dir: File,
    pub(super) bundle: File,
    pub(super) root: File,
    pub(super) output: File,
    pub(super) node: File,
    pub(super) runtime: File,
    pub(super) closure: Closure,
    principal: ReceiverPrincipal,
    receipt: RootReceipt,
    backing: File,
    loop_dev: File,
}

impl Prepared {
    pub(super) fn open(plan: &OciPlan, pins: &ResourcePins) -> io::Result<Self> {
        let a = plan.allocation();
        let dir = protected(a, 0o700)?;
        let bundle = protected(&a.join("b"), 0o700)?;
        let root = open(&a.join("b/rootfs"), true)?;
        let output = open(&a.join("out"), true)?;
        let raw = read_private(&a.join("prepared-root.json"), 16 * 1024)?;
        let receipt: RootReceipt = serde_json::from_slice(&raw)?;
        if crate::digest(&raw) != pins.protected_root_receipt_sha256
            || receipt.schema != 2
            || receipt.root != pins.root
            || receipt.fixture_provenance_sha256 != FIXTURE_PROVENANCE_SHA256
            || receipt.fixture_provenance_sha256 != pins.fixture_provenance_sha256
            || receipt.startup_closure_sha256 != STARTUP_CLOSURE_SHA256
            || receipt.startup_closure_sha256 != pins.startup_closure_sha256
            || receipt.image_sha256 != IMAGE_SHA256
            || !is_sha(&receipt.reservation_sha256)
            || receipt.receiver_sha256 != receiver_sha256()
            || receipt.node_sha256 != NODE_SHA256
        {
            return Err(invalid(
                "prepared root receipt crosses the closed OCI selection",
            ));
        }
        principal_reserved(plan, &receipt)?;
        let backing = open(&a.join("root.squashfs"), false)?;
        immutable(&backing, receipt.backing)?;
        if hash(&backing, IMAGE_LEN)? != IMAGE_SHA256 {
            return Err(invalid("prepared immutable image bytes differ"));
        }
        immutable(&backing, receipt.backing)?;
        let loop_dev = open(
            Path::new(&format!("/dev/loop{}", receipt.loop_number)),
            false,
        )?;
        let node = verify_fixture(&root)?;
        let closure = Closure::open(&pins.runc_executable_sha256)?;
        let runtime = closure.sealed_executable()?;
        let result = Self {
            dir,
            bundle,
            root,
            output,
            node,
            runtime,
            closure,
            principal: plan.principal(),
            receipt,
            backing,
            loop_dev,
        };
        result.recheck(plan)?;
        if fs::read_dir(fd_path(&result.output))?.next().is_some() {
            return Err(invalid("prepared output is not fresh and exclusive"));
        }
        Ok(result)
    }

    pub(super) fn principal(&self) -> ReceiverPrincipal {
        self.principal
    }

    pub(super) fn recheck(&self, plan: &OciPlan) -> io::Result<()> {
        plan.recheck_prepared(&self.root, &self.output)?;
        verify_root_device(&self.root, &self.backing, &self.loop_dev, &self.receipt)?;
        let text = String::from_utf8(read_limit(
            File::open("/proc/self/mountinfo")?,
            1024 * 1024,
        )?)
        .map_err(invalid)?;
        let root = plan.allocation().join("b/rootfs");
        let target = root
            .to_str()
            .ok_or_else(|| invalid("invalid prepared mount path"))?;
        prepared_mount(&text, target, self.receipt.root.mount_id)
    }

    /// Release only the selected mount, not the source image. No lazy or
    /// forced detach; the last loop reference must autoclear.
    pub(super) fn finish_mount_release(self, plan: &OciPlan) -> io::Result<()> {
        self.recheck(plan)?;
        let path = plan.allocation().join("b/rootfs");
        let target = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| invalid("invalid mount path"))?;
        let prior = self.receipt.root;
        drop(self.root);
        drop(self.node);
        drop(self.loop_dev);
        zero(unsafe { libc::umount2(target.as_ptr(), 0) })?;
        if DirectoryIdentity::observe(&open(&path, true)?)?.mount_id == prior.mount_id {
            return Err(invalid("selected root mount still present"));
        }
        Ok(())
    }
}

pub(super) fn verify_root_device(
    root: &File,
    backing_file: &File,
    loop_dev: &File,
    receipt: &RootReceipt,
) -> io::Result<()> {
    immutable(backing_file, receipt.backing)?;
    let loop_meta = loop_dev.metadata()?;
    let backing = backing_file.metadata()?;
    if fs_type(root)? != SQUASHFS
        || !loop_meta.file_type().is_block_device()
        || loop_meta.rdev() != receipt.loop_rdev
        || root.metadata()?.dev() != loop_meta.rdev()
    {
        return Err(invalid(
            "prepared root is not the selected SquashFS loop filesystem",
        ));
    }
    let mut status = std::mem::MaybeUninit::<LoopInfo64>::zeroed();
    // SAFETY: live descriptor and the kernel's fixed UAPI structure.
    zero(unsafe { libc::ioctl(loop_dev.as_raw_fd(), LOOP_GET_STATUS64, status.as_mut_ptr()) })?;
    let status = unsafe { status.assume_init() };
    if (status.device, status.inode) != (backing.dev(), backing.ino())
        || status.number != receipt.loop_number
        || status.flags != READ_ONLY_AUTOCLEAR
        || status.offset != 0
        || status.size_limit != 0
        || status.encryption != 0
        || status.key_size != 0
    {
        return Err(invalid("loop does not bind the immutable prepared image"));
    }
    Ok(())
}

/// The exact mount and its immediate propagation boundary must permit an
/// ordinary local unmount. Remove no other mount and assume no shared peer is
/// implicitly in the cleanup grant.
pub(super) fn prepared_mount(raw: &str, target: &str, selected: u64) -> io::Result<()> {
    let mut parent = None;
    let rows = || raw.lines().map(|row| row.split_once(" - "));
    for row in rows() {
        let (left, right) = row.ok_or_else(|| invalid("invalid Host mountinfo separator"))?;
        let fields = left.split_ascii_whitespace().collect::<Vec<_>>();
        let [id, p, _, root, point, options, optional @ ..] = fields.as_slice() else {
            return Err(invalid("invalid Host mountinfo fields"));
        };
        if *point == target {
            let flags = options.split(',').collect::<Vec<_>>();
            if parent.is_some()
                || id.parse::<u64>().ok() != Some(selected)
                || *root != "/"
                || !optional.is_empty()
                || right.split_ascii_whitespace().next() != Some("squashfs")
                || !["ro", "nosuid", "nodev"].iter().all(|f| flags.contains(f))
                || flags.contains(&"noexec")
            {
                return Err(invalid("crossed prepared root, mount flags or propagation"));
            }
            parent = Some(*p);
        } else if point
            .strip_prefix(target)
            .is_some_and(|tail| tail.starts_with('/'))
        {
            return Err(invalid("nested mount in prepared immutable root"));
        }
    }
    let p = parent.ok_or_else(|| invalid("prepared immutable mount not observed"))?;
    if p.parse::<u64>()
        .ok()
        .is_none_or(|id| id == 0 || id == selected)
    {
        return Err(invalid("invalid prepared mount parent"));
    }
    let mut seen = false;
    for (left, _) in rows().flatten() {
        let mut fields = left.split_ascii_whitespace();
        if fields.next() == Some(p) {
            if seen || fields.skip(5).any(|flag| flag.starts_with("shared:")) {
                return Err(invalid(
                    "prepared root parent permits shared unmount propagation",
                ));
            }
            seen = true;
        }
    }
    if !seen {
        return Err(invalid("prepared mount parent not independently observed"));
    }
    Ok(())
}

#[cfg(test)]
mod mount_tests {
    use super::*;

    #[test]
    fn prepared_root_rejects_propagation_stack_and_substitution() {
        const TARGET: &str = "/private/b/rootfs";
        const SAFE: &str = "1 99 8:1 / / rw - ext4 /dev/root rw\n2 1 7:1 / /private/b/rootfs ro,nosuid,nodev - squashfs /dev/loop1 ro\n";
        assert!(prepared_mount(SAFE, TARGET, 2).is_ok());
        assert!(prepared_mount(&SAFE.replace("/ rw -", "/ rw master:7 -"), TARGET, 2).is_ok());
        assert!(prepared_mount(&SAFE.replace("/ rw -", "/ rw shared:7 -"), TARGET, 2).is_err());
        assert!(prepared_mount(&SAFE.replace("nodev -", "nodev master:8 -"), TARGET, 2).is_err());
        assert!(prepared_mount(&SAFE.replace("nodev -", "nodev,noexec -"), TARGET, 2).is_err());
        assert!(prepared_mount(&SAFE.replace("- squashfs", "- tmpfs"), TARGET, 2).is_err());
        assert!(prepared_mount(&SAFE[SAFE.find('\n').unwrap() + 1..], TARGET, 2).is_err());
        let nested = format!("{SAFE}3 2 1:1 / {TARGET}/usr rw - tmpfs tmpfs rw\n");
        assert!(prepared_mount(&nested, TARGET, 2).is_err());
        assert!(prepared_mount(&format!("{SAFE}{SAFE}"), TARGET, 2).is_err());
        assert!(prepared_mount(SAFE, TARGET, 3).is_err());
    }
}

pub(super) fn check_loop_inactive(plan: &OciPlan, pins: &ResourcePins) -> io::Result<()> {
    let raw = read_private(&plan.allocation().join("prepared-root.json"), 16 * 1024)?;
    let receipt: RootReceipt = serde_json::from_slice(&raw)?;
    if crate::digest(&raw) != pins.protected_root_receipt_sha256 {
        return Err(invalid(
            "prepared loop receipt changed before cleanup observation",
        ));
    }
    let loop_dev = open(
        Path::new(&format!("/dev/loop{}", receipt.loop_number)),
        false,
    )?;
    let m = loop_dev.metadata()?;
    if !m.file_type().is_block_device() || m.rdev() != receipt.loop_rdev {
        return Err(invalid("selected loop node was substituted"));
    }
    let mut status = std::mem::MaybeUninit::<LoopInfo64>::zeroed();
    match zero(unsafe { libc::ioctl(loop_dev.as_raw_fd(), LOOP_GET_STATUS64, status.as_mut_ptr()) })
    {
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => Ok(()),
        Err(e) => Err(e),
        Ok(()) => Err(invalid(
            "selected loop backing still active (or already reassigned)",
        )),
    }
}

pub(super) fn group_file(path: &Path) -> io::Result<File> {
    let f = open(path, true)?;
    if fs_type(&f)? != CGROUP2 {
        return Err(invalid("not the Host cgroup v2 hierarchy"));
    }
    Ok(f)
}

pub(super) fn membership(pid: u32) -> io::Result<PathBuf> {
    let bytes = read_limit(File::open(format!("/proc/{pid}/cgroup"))?, 4096)?;
    let s = std::str::from_utf8(&bytes).map_err(|_| invalid("non-UTF-8 cgroup membership"))?;
    let p = s
        .strip_prefix("0::/")
        .and_then(|v| v.strip_suffix('\n'))
        .filter(|v| !v.contains('\n') && !v.is_empty())
        .ok_or_else(|| invalid("no single non-root cgroup v2 membership"))?;
    let path = PathBuf::from("/sys/fs/cgroup").join(p);
    if !path.starts_with("/sys/fs/cgroup")
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(invalid("cgroup membership escaped Host hierarchy"));
    }
    Ok(path)
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PlacementPin {
    pub controller: InitGeneration,
    pub controller_teardown: PathBuf,
    pub teardown_dir: DirectoryIdentity,
    pub supervisor_cgroup: PathBuf,
    pub supervisor_dir: DirectoryIdentity,
    pub mount_keeper: InitGeneration,
    pub mount_namespace: InputIdentity,
    pub cli_cgroup: PathBuf,
    pub cli_dir: DirectoryIdentity,
    pub workload_parent: DirectoryIdentity,
}

pub(super) fn service_cgroup(attempt: &str) -> io::Result<PathBuf> {
    if !is_sha(attempt) {
        return Err(invalid("invalid systemd preparation unit identity"));
    }
    Ok(Path::new("/sys/fs/cgroup/system.slice").join(format!("we-direct-{attempt}.service")))
}

pub(super) fn mount_ns(path: &Path) -> io::Result<(File, InputIdentity)> {
    let fd = File::open(path)?;
    let m = fd.metadata()?;
    Ok((
        fd,
        InputIdentity {
            device: m.dev(),
            inode: m.ino(),
        },
    ))
}

impl PlacementPin {
    pub(super) fn keeper_namespace(&self, attempt: &str) -> io::Result<File> {
        let service = service_cgroup(attempt)?;
        if self.supervisor_cgroup != service.join("supervisor")
            || self.cli_cgroup != service.join(format!("cli-{attempt}"))
            || self.controller.runtime_id != attempt
            || self.mount_keeper.runtime_id != attempt
            || self.controller_teardown.starts_with(&service)
            || service.starts_with(&self.controller_teardown)
            || InitGeneration::observe(attempt, self.mount_keeper.pid)? != self.mount_keeper
            || membership(self.mount_keeper.pid)? != self.supervisor_cgroup
        {
            return Err(invalid(
                "not the selected surviving systemd preparation unit",
            ));
        }
        let (ns, actual) = mount_ns(
            &Path::new("/proc")
                .join(self.mount_keeper.pid.to_string())
                .join("ns/mnt"),
        )?;
        if actual != self.mount_namespace
            || actual == mount_ns(Path::new("/proc/1/ns/mnt"))?.1
            || InitGeneration::observe(attempt, self.mount_keeper.pid)? != self.mount_keeper
        {
            return Err(invalid(
                "the prepared namespace keeper was replaced or not private",
            ));
        }
        Ok(ns)
    }

    /// A separately approved supervisor places only *itself*. The service,
    /// controller and every other process are untouched. The preparation
    /// keeper does not process launch requests and cannot spend an attempt.
    pub(super) fn join(&self, attempt: &str) -> io::Result<()> {
        use std::io::Write;
        let ns = self.keeper_namespace(attempt)?;
        if mount_ns(Path::new("/proc/self/ns/mnt"))?.1 != self.mount_namespace {
            zero(unsafe { libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNS) })?;
        }
        // The directory pin contains a VFS mount ID recorded in the keeper's
        // view. Check it after setns, before any cgroup write.
        let group = checked_group(&self.supervisor_cgroup, &self.supervisor_dir)?;
        if membership(std::process::id())? != self.supervisor_cgroup {
            super::runtime::control(&group, "cgroup.procs")?.write_all(b"0")?;
        }
        Ok(())
    }
}

pub(super) struct Placement {
    pin: PlacementPin,
    pub supervisor: InitGeneration,
    pub workload_parent: File,
}

impl Placement {
    pub(super) fn enter(pin: PlacementPin, attempt: &str) -> io::Result<Self> {
        if pin.controller.runtime_id != attempt {
            return Err(invalid("controller pin crosses attempts"));
        }
        let workload_parent = group_file(&service_cgroup(attempt)?.join("workload"))?;
        let supervisor = InitGeneration::observe(attempt, std::process::id())?;
        let result = Self {
            pin,
            supervisor,
            workload_parent,
        };
        result.gate()?;
        Ok(result)
    }

    pub(super) fn gate(&self) -> io::Result<()> {
        self.survivor()?;
        let p = &self.pin;
        let status = fs::read_to_string(format!("/proc/{}/stat", p.controller.pid))?;
        let state = status
            .rsplit_once(") ")
            .and_then(|(_, s)| s.as_bytes().first());
        if InitGeneration::observe(&p.controller.runtime_id, p.controller.pid)? != p.controller
            || !matches!(state, Some(b'R' | b'S' | b'D' | b'T' | b't' | b'I'))
            || membership(p.controller.pid)? != p.controller_teardown
            || checked_group(&p.controller_teardown, &p.teardown_dir).is_err()
        {
            return Err(invalid(
                "the exact controller teardown owner is no longer live",
            ));
        }
        Ok(())
    }

    pub(super) fn survivor(&self) -> io::Result<()> {
        let p = &self.pin;
        let actual = membership(self.supervisor.pid)?;
        let workload = service_cgroup(&self.supervisor.runtime_id)?.join("workload");
        p.keeper_namespace(&self.supervisor.runtime_id)?;
        if mount_ns(Path::new("/proc/self/ns/mnt"))?.1 != p.mount_namespace {
            return Err(invalid(
                "supervisor outside selected preparation mount namespace",
            ));
        }
        let workload = workload.as_path();
        let disjoint = |a: &Path, b: &Path| !a.starts_with(b) && !b.starts_with(a);
        if self.supervisor.pid == p.controller.pid
            || self.supervisor.boot_id != p.controller.boot_id
            || InitGeneration::observe(&self.supervisor.runtime_id, self.supervisor.pid)?
                != self.supervisor
            || actual != p.supervisor_cgroup
            || !disjoint(&actual, &p.controller_teardown)
            || !disjoint(workload, &p.controller_teardown)
            || !disjoint(workload, &actual)
            || !disjoint(&p.cli_cgroup, workload)
            || !disjoint(&p.cli_cgroup, &actual)
            || !disjoint(&p.cli_cgroup, &p.controller_teardown)
            || p.cli_cgroup.parent() != actual.parent()
            || p.cli_cgroup.file_name().and_then(|n| n.to_str())
                != Some(&format!("cli-{}", self.supervisor.runtime_id))
            || checked_group(&actual, &p.supervisor_dir).is_err()
            || checked_group(workload, &p.workload_parent).is_err()
            || DirectoryIdentity::observe(&self.workload_parent)? != p.workload_parent
        {
            return Err(invalid(
                "supervisor/workload/CLI not outside the exact controller teardown cgroup",
            ));
        }
        Ok(())
    }
}

pub(super) fn checked_group(path: &Path, identity: &DirectoryIdentity) -> io::Result<File> {
    let root = Path::new("/sys/fs/cgroup");
    if path == root || !path.starts_with(root) || path.canonicalize()? != path {
        return Err(invalid("group outside canonical Host cgroup hierarchy"));
    }
    let dir = group_file(path)?;
    if &DirectoryIdentity::observe(&dir)? != identity {
        return Err(invalid("protected cgroup was replaced"));
    }
    Ok(dir)
}
