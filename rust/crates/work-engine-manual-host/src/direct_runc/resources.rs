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
use slice_campaign::controlled_builder_admission::direct_runc::{DeploymentScope, PreparedLoop};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(super) mod workspace_tool;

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
// This closure is the exact historical inert image, not whatever happens
// to be the current hosted receiver source in the build checkout.
const INERT_RECEIVER_SHA256: &str =
    "74df38d3c1d03a1a80632a00b577e1cc85d4bef2287c429afc4961bf440de820";

/// Only the two exact attempt images. The diagnostic uses a separate
/// receipt, image and preparation owner, never these profiles.
#[derive(Clone, Copy)]
pub(super) struct AttemptImage {
    pub len: u64,
    pub sha256: &'static str,
    pub provenance: (&'static str, &'static str),
    pub inventory: (&'static str, &'static str),
    pub source: &'static str,
    pub receiver: &'static str,
    pub root_schema: u32,
}

impl AttemptImage {
    pub(super) const fn selected(hosted: bool) -> Self {
        if hosted {
            Self {
                len: 74_575_872,
                sha256: "41864b7028a01dacb7e51446bbf21ba9d258a1a6abeecb13bc97e0a1063a1a11",
                provenance: (
                    "hosted-image.json",
                    "dd281355aa4b39821f3d6cffdb6f9e0a43c7e18c4a2f87ba2e463004940a309c",
                ),
                inventory: (
                    "hosted-startup-inventory.json",
                    "8522c4eeec15f0ce779565b396507cdb3b89c763adfe5bb9e21a130d73dd4976",
                ),
                source: "hosted.squashfs",
                receiver: "8a7caafcdb943f76f31574a8a6e3fa00694129f2e21ce92e61fd3a13349dcc20",
                root_schema: 3,
            }
        } else {
            Self {
                len: IMAGE_LEN,
                sha256: IMAGE_SHA256,
                provenance: ("fixture-provenance.json", FIXTURE_PROVENANCE_SHA256),
                inventory: ("startup-inventory.json", STARTUP_CLOSURE_SHA256),
                source: "fixture.squashfs",
                receiver: INERT_RECEIVER_SHA256,
                root_schema: 2,
            }
        }
    }

    pub(super) fn matches_pins(self, pins: &ResourcePins) -> bool {
        pins.fixture_provenance_sha256 == self.provenance.1
            && pins.startup_closure_sha256 == self.inventory.1
    }

    fn matches_receipt(self, receipt: &RootReceipt) -> bool {
        receipt.schema == self.root_schema
            && receipt.image_sha256 == self.sha256
            && receipt.fixture_provenance_sha256 == self.provenance.1
            && receipt.startup_closure_sha256 == self.inventory.1
            && receipt.receiver_sha256 == self.receiver
            && receipt.node_sha256 == NODE_SHA256
            && is_sha(&receipt.reservation_sha256)
    }
}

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
    immutable_image(file, expected, IMAGE_LEN)
}

pub(super) fn immutable_image(file: &File, expected: InputIdentity, length: u64) -> io::Result<()> {
    let m = file.metadata()?;
    let mut flags: libc::c_long = 0;
    if fs_type(file)? != EXT4
        || !m.is_file()
        || m.uid() != 0
        || m.gid() != 0
        || m.nlink() != 1
        || m.mode() & 0o7777 != 0o400
        || m.len() != length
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

impl LoopInfo64 {
    pub(super) fn backs(&self, backing: InputIdentity) -> bool {
        (self.device, self.inode) == (backing.device, backing.inode)
    }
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

pub(super) fn check_prepared_loop(
    scope: DeploymentScope,
    role: PreparedLoop,
    number: u32,
    rdev: u64,
) -> io::Result<()> {
    if scope.exact_prepared_loop(role).is_none_or(|exact| exact == (number, rdev)) {
        Ok(())
    } else {
        Err(invalid(format!("prepared {role:?} loop crosses deployment scope")))
    }
}

pub(super) fn open_prepared_loop(
    scope: DeploymentScope,
    role: PreparedLoop,
    number: u32,
    rdev: u64,
) -> io::Result<File> {
    check_prepared_loop(scope, role, number, rdev)?;
    let path = PathBuf::from(format!("/dev/loop{number}"));
    if scope == DeploymentScope::Legacy {
        return open(&path, false);
    }
    open_exact_loop_node(&path, role, rdev)
}

fn open_exact_loop_node(path: &Path, role: PreparedLoop, rdev: u64) -> io::Result<File> {
    // Inspect the pinned node without opening a block device first. Do not
    // re-resolve /dev/loopN after validating it, and do not follow node aliases.
    let node = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    let m = node.metadata()?;
    if !m.file_type().is_block_device() || m.rdev() != rdev {
        return Err(invalid(format!("prepared {role:?} loop node was substituted")));
    }
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fd_path(&node))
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

pub(super) const HOSTED_SPOOL_BYTES: u64 = 256 * 1024 * 1024;

/// Acquire the exact staged volatile source, not an ordinary directory
/// beneath the journal and not a caller-specified path.
pub(super) fn hosted_spool(plan: &OciPlan) -> io::Result<File> {
    if !plan.is_hosted() {
        return Err(invalid("volatile coding spool outside hosted selection"));
    }
    let parent = plan.allocation().join("pi-host");
    let state = protected(&parent, 0o700)?;
    let dir = open(&parent.join("coding-spool"), true)?;
    let m = dir.metadata()?;
    let id = DirectoryIdentity::observe(&dir)?;
    let mut vfs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    zero(unsafe { libc::fstatvfs(dir.as_raw_fd(), vfs.as_mut_ptr()) })?;
    let vfs = unsafe { vfs.assume_init() };
    let required = libc::ST_NOSUID | libc::ST_NODEV | libc::ST_NOEXEC;
    if fs_type(&dir)? != libc::TMPFS_MAGIC
        || id.mount_id == DirectoryIdentity::observe(&state)?.mount_id
        || (m.uid(), m.gid(), m.mode() & 0o7777)
            != (plan.principal().uid, plan.principal().gid, 0o700)
        || vfs.f_flag & (required | libc::ST_RDONLY) != required
        || !vfs
            .f_blocks
            .checked_mul(vfs.f_frsize)
            .is_some_and(|size| (1..=HOSTED_SPOOL_BYTES).contains(&size))
        || vfs.f_files == 0
        || vfs.f_files > 2048
    {
        return Err(invalid("coding spool is not the bounded volatile resource"));
    }
    Ok(dir)
}

pub(super) fn verify_fixture(root: &File, hosted: bool) -> io::Result<File> {
    let image = AttemptImage::selected(hosted);
    let node = root_file(root, "usr/bin/node")?;
    let receiver = root_file(root, if hosted {
        "receiver/pi-one-init-core.mjs"
    } else {
        "receiver/pi-coding.mjs"
    })?;
    if hash(&node, RUNC_LIMIT * 4)? != NODE_SHA256
        || hash(&receiver, 1024 * 1024)? != image.receiver
    {
        return Err(invalid("exact startup fixture bytes differ"));
    }
    if hosted {
        for (path, source) in [
            (
                "receiver/pi-one-init-core.mjs",
                &include_bytes!("../../receiver/pi-one-init-core.mjs")[..],
            ),
            (
                "receiver/pi-one-init-input.mjs",
                &include_bytes!("../../receiver/pi-one-init-input.mjs")[..],
            ),
            (
                "receiver/pi-native-tools.mjs",
                &include_bytes!("../../receiver/pi-native-tools.mjs")[..],
            ),
        ] {
            if hash(&root_file(root, path)?, 1024 * 1024)? != crate::digest(source) {
                return Err(invalid("hosted startup shim differs from compiled source"));
            }
        }
        for leaf in ["profile", "config", "spool"] {
            let dir = root_file(root, leaf)?;
            if !dir.metadata()?.is_dir() || fs::read_dir(fd_path(&dir))?.next().is_some() {
                return Err(invalid("hosted image contains unprepared startup state"));
            }
        }
    }
    Ok(node)
}

pub(super) fn diagnostic_canary(root: &File) -> io::Result<File> {
    let canary = root_file(root, "usr/bin/we-root-canary")?;
    if hash(&canary, 1024 * 1024)? != CANARY_SHA256 {
        return Err(invalid("not the exact selected diagnostic canary"));
    }
    Ok(canary)
}

pub(super) const CANARY_SHA256: &str =
    "858cf0cc71cbf1d4d51c293d38020c8b405301c46780cabe733a3d8d811cb46d";
pub(super) const DIAGNOSTIC_IMAGE_LEN: u64 = 4096;
pub(super) const DIAGNOSTIC_IMAGE_SHA256: &str =
    "0e63de3dcc5baa6883788dfb286989f37fc26a1e8a0b9e02feb4c47e8dbef818";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiagnosticRootReceipt {
    schema: String,
    id: String,
    image_sha256: String,
    canary_sha256: String,
    backing: InputIdentity,
    reservation_sha256: String,
    loop_number: u32,
    loop_rdev: u64,
    root: DirectoryIdentity,
}

fn diagnostic_receipt(plan: &OciPlan, pins: &ResourcePins) -> io::Result<DiagnosticRootReceipt> {
    let raw = read_private(&plan.allocation().join("diagnostic-root.json"), 16 * 1024)?;
    let receipt: DiagnosticRootReceipt = serde_json::from_slice(&raw)?;
    if !plan.is_diagnostic()
        || crate::digest(&raw) != pins.protected_root_receipt_sha256
        || receipt.schema != "work-engine.root-diagnostic.prepared-root.v1"
        || receipt.id != plan.attempt_id()
        || receipt.root != pins.root
        || receipt.image_sha256 != DIAGNOSTIC_IMAGE_SHA256
        || receipt.canary_sha256 != CANARY_SHA256
        || pins.fixture_provenance_sha256 != DIAGNOSTIC_IMAGE_SHA256
        || pins.startup_closure_sha256 != super::stock_runtime::DIAGNOSTIC_RUNC_SHA256
    {
        return Err(invalid(
            "prepared diagnostic root receipt crosses the closed plan",
        ));
    }
    Ok(receipt)
}

struct BackingPin {
    root: DirectoryIdentity,
    backing: InputIdentity,
    loop_number: u32,
    loop_rdev: u64,
    length: u64,
}

impl From<&RootReceipt> for BackingPin {
    fn from(r: &RootReceipt) -> Self {
        Self {
            root: r.root.clone(),
            backing: r.backing,
            loop_number: r.loop_number,
            loop_rdev: r.loop_rdev,
            length: AttemptImage::selected(r.schema == 3).len,
        }
    }
}

impl From<&DiagnosticRootReceipt> for BackingPin {
    fn from(r: &DiagnosticRootReceipt) -> Self {
        Self {
            root: r.root.clone(),
            backing: r.backing,
            loop_number: r.loop_number,
            loop_rdev: r.loop_rdev,
            length: DIAGNOSTIC_IMAGE_LEN,
        }
    }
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
    receipt: BackingPin,
    backing: File,
    loop_dev: File,
}

impl Prepared {
    pub(super) fn open(plan: &OciPlan, pins: &ResourcePins) -> io::Result<Self> {
        use super::preflight_trace::step;
        let a = plan.allocation();
        let image = AttemptImage::selected(plan.is_hosted());
        let (dir, bundle, root, output, receipt) =
            step("resources.allocation-and-root-receipt", || {
                let dir = protected(a, 0o700)?;
                let bundle = protected(&a.join("b"), 0o700)?;
                let root = open(&a.join("b/rootfs"), true)?;
                let output = open(&a.join("out"), true)?;
                let raw = read_private(&a.join("prepared-root.json"), 16 * 1024)?;
                let receipt: RootReceipt = serde_json::from_slice(&raw)?;
                if crate::digest(&raw) != pins.protected_root_receipt_sha256
                    || receipt.root != pins.root
                    || !image.matches_pins(pins)
                    || !image.matches_receipt(&receipt)
                {
                    return Err(invalid(
                        "prepared root receipt crosses the closed OCI selection",
                    ));
                }
                principal_reserved(plan, &receipt)?;
                Ok((dir, bundle, root, output, receipt))
            })?;
        let (backing, loop_dev) = step("resources.immutable-backing-and-loop-open", || {
            let backing = open(&a.join("root.squashfs"), false)?;
            immutable_image(&backing, receipt.backing, image.len)?;
            if step("resources.squashfs-sha256", || hash(&backing, image.len))? != image.sha256 {
                return Err(invalid("prepared immutable image bytes differ"));
            }
            immutable_image(&backing, receipt.backing, image.len)?;
            let loop_dev = open_prepared_loop(
                plan.deployment_scope(),
                PreparedLoop::Receiver,
                receipt.loop_number,
                receipt.loop_rdev,
            )?;
            Ok((backing, loop_dev))
        })?;
        let node = step("resources.fixture-node-and-receiver", || {
            verify_fixture(&root, plan.is_hosted())
        })?;
        let closure = step("resources.stock-closure", || {
            Closure::open_governed(plan.deployment_scope(), &pins.runc_executable_sha256)
        })?;
        let runtime = step("resources.sealed-runtime-memfd", || {
            closure.sealed_executable()
        })?;
        let result = Self {
            dir,
            bundle,
            root,
            output,
            node,
            runtime,
            closure,
            principal: plan.principal(),
            receipt: (&receipt).into(),
            backing,
            loop_dev,
        };
        step("resources.mount-loop-and-output-identities", || {
            result.recheck(plan)
        })?;
        step("resources.output-emptiness", || {
            if fs::read_dir(fd_path(&result.output))?.next().is_some() {
                return Err(invalid("prepared output is not fresh and exclusive"));
            }
            Ok(())
        })?;
        Ok(result)
    }

    // Only the supervisor creates the sealed executable. The observer imports
    // a duplicate of precisely that inode, never a byte-identical second copy.
    pub(super) fn open_diagnostic(
        plan: &OciPlan,
        pins: &ResourcePins,
        original_startup: Option<File>,
    ) -> io::Result<Self> {
        let a = plan.allocation();
        let receipt = diagnostic_receipt(plan, pins)?;
        let raw = read_private(&a.join("diagnostic-reservation.json"), 4096)?;
        let reservation: Reservation = serde_json::from_slice(&raw)?;
        if crate::digest(&raw) != receipt.reservation_sha256
            || reservation.schema != 1
            || reservation.attempt_id != plan.attempt_id()
            || reservation.principal != plan.principal()
        {
            return Err(invalid(
                "fresh diagnostic reservation crosses prepared root",
            ));
        }
        check_principal(reservation.principal, &reservation.owner_reference)?;
        let dir = protected(a, 0o700)?;
        let bundle = protected(&a.join("b"), 0o700)?;
        let root = open(&a.join("b/rootfs"), true)?;
        let output = open(&a.join("out"), true)?;
        let backing = open(&a.join("root.squashfs"), false)?;
        immutable_image(&backing, receipt.backing, DIAGNOSTIC_IMAGE_LEN)?;
        if hash(&backing, DIAGNOSTIC_IMAGE_LEN)? != DIAGNOSTIC_IMAGE_SHA256 {
            return Err(invalid("diagnostic immutable image bytes differ"));
        }
        let loop_dev = open(
            Path::new(&format!("/dev/loop{}", receipt.loop_number)),
            false,
        )?;
        let node = diagnostic_canary(&root)?;
        let closure = Closure::open_diagnostic(&a.join("runc-v1.5.3"))?;
        let runtime = match original_startup {
            Some(fd) => fd,
            None => closure.sealed_executable()?,
        };
        closure.require_diagnostic(&runtime)?;
        let result = Self {
            dir,
            bundle,
            root,
            output,
            node,
            runtime,
            closure,
            principal: plan.principal(),
            receipt: (&receipt).into(),
            backing,
            loop_dev,
        };
        result.recheck(plan)?;
        if fs::read_dir(fd_path(&result.output))?.next().is_some() {
            return Err(invalid("diagnostic output is not fresh and exclusive"));
        }
        Ok(result)
    }

    pub(super) fn archive_prepared_mount(&self, plan: &OciPlan, sink: &File) -> io::Result<()> {
        if !plan.is_diagnostic() {
            return Err(invalid(
                "prepared diagnostic readback needs a diagnostic plan",
            ));
        }
        self.recheck(plan)?;
        let raw = read_limit(File::open("/proc/self/mountinfo")?, 1024 * 1024)?;
        let target = plan.allocation().join("b/rootfs");
        prepared_mount(
            std::str::from_utf8(&raw).map_err(invalid)?,
            target
                .to_str()
                .ok_or_else(|| invalid("invalid prepared target"))?,
            self.receipt.root.mount_id,
        )?;
        let flags = super::observe::vfs_flags(&self.root)?;
        let required = (libc::ST_RDONLY | libc::ST_NOSUID | libc::ST_NODEV) as u64;
        if flags & required != required || flags & libc::ST_NOEXEC as u64 != 0 {
            return Err(invalid(
                "VFS flags contradict selected prepared diagnostic mount",
            ));
        }
        let mountinfo = super::archive::save(sink, "prepared-mountinfo.raw", &raw)?;
        super::archive::save_json(
            sink,
            "prepared-mount.json",
            &serde_json::json!({
                "schema":1, "id":plan.attempt_id(), "root":self.receipt.root,
                "backing":self.receipt.backing, "loopRdev":self.receipt.loop_rdev,
                "vfsFlags":flags,"mountinfoSha256":mountinfo
            }),
        )?;
        Ok(())
    }

    pub(super) fn principal(&self) -> ReceiverPrincipal {
        self.principal
    }

    pub(super) fn recheck(&self, plan: &OciPlan) -> io::Result<()> {
        plan.recheck_prepared(&self.root, &self.output)?;
        verify_root_backing(&self.root, &self.backing, &self.loop_dev, &self.receipt)?;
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
        let prior = self.receipt.root;
        drop(self.root);
        drop(self.node);
        drop(self.loop_dev);
        release_prepared_mount(&path, prior.mount_id).map(|_| ())
    }
}

// Also used by the distinct hosted-tool mount. The caller owns both the
// checked subject and the cleanup grant, and has dropped its mount FDs.
fn release_prepared_mount(path: &Path, prior: u64) -> io::Result<DirectoryIdentity> {
    let target = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| invalid("invalid mount path"))?;
    zero(unsafe { libc::umount2(target.as_ptr(), 0) })?;
    let uncovered = DirectoryIdentity::observe(&open(path, true)?)?;
    if uncovered.mount_id == prior {
        return Err(invalid("selected root mount still present"));
    }
    Ok(uncovered)
}

pub(super) fn verify_root_device(
    root: &File,
    backing_file: &File,
    loop_dev: &File,
    receipt: &RootReceipt,
) -> io::Result<()> {
    verify_root_backing(root, backing_file, loop_dev, &receipt.into())
}

fn verify_root_backing(
    root: &File,
    backing_file: &File,
    loop_dev: &File,
    receipt: &BackingPin,
) -> io::Result<()> {
    immutable_image(backing_file, receipt.backing, receipt.length)?;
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
    #[ignore = "requires the exact offline hosted image; no mounts or runtime effects"]
    fn hosted_preparation_image_pins_match_the_offline_artifact() {
        let directory = PathBuf::from(std::env::var_os("WE_A11_HOSTED_IMAGE").unwrap());
        let image = AttemptImage::selected(true);
        let inert = AttemptImage::selected(false);
        assert_ne!(image.root_schema, inert.root_schema);
        assert_ne!(image.provenance.1, inert.provenance.1);
        assert_ne!(image.inventory.1, inert.inventory.1);
        let backing = File::open(directory.join(image.source)).unwrap();
        assert_eq!(backing.metadata().unwrap().len(), image.len);
        assert_eq!(hash(&backing, image.len).unwrap(), image.sha256);
        for (leaf, expected) in [image.provenance, image.inventory] {
            let path = directory.join(leaf);
            assert_eq!(crate::digest(&fs::read(path).unwrap()), expected);
        }
        assert_eq!(
            crate::digest(include_bytes!("../../receiver/pi-one-init-core.mjs")),
            image.receiver
        );
    }

    #[test]
    fn exact_loop_node_refuses_missing_regular_and_symbolic_paths() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("loop49");
        let resolve = || open_exact_loop_node(&path, PreparedLoop::Receiver, libc::makedev(7, 49));
        assert_eq!(resolve().unwrap_err().kind(), io::ErrorKind::NotFound);
        fs::write(&path, b"not a block device").unwrap();
        assert!(resolve().unwrap_err().to_string().contains("substituted"));
        fs::rename(&path, temp.path().join("arbitrary")).unwrap();
        std::os::unix::fs::symlink("arbitrary", &path).unwrap();
        assert!(resolve().unwrap_err().to_string().contains("substituted"));
    }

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
    let receipt = if plan.is_diagnostic() {
        BackingPin::from(&diagnostic_receipt(plan, pins)?)
    } else {
        let raw = read_private(&plan.allocation().join("prepared-root.json"), 16 * 1024)?;
        let receipt: RootReceipt = serde_json::from_slice(&raw)?;
        if crate::digest(&raw) != pins.protected_root_receipt_sha256
            || !AttemptImage::selected(plan.is_hosted()).matches_receipt(&receipt)
            || (plan.deployment_scope() == DeploymentScope::A11h && receipt.root != pins.root)
        {
            return Err(invalid(
                "prepared loop receipt changed before cleanup observation",
            ));
        }
        BackingPin::from(&receipt)
    };
    check_loop_inactive_identity(
        plan.deployment_scope(), PreparedLoop::Receiver, receipt.loop_number, receipt.loop_rdev,
    )
}

fn check_loop_inactive_identity(
    scope: DeploymentScope, role: PreparedLoop, number: u32, rdev: u64,
) -> io::Result<()> {
    let loop_dev = open_prepared_loop(scope, role, number, rdev)?;
    let m = loop_dev.metadata()?;
    if !m.file_type().is_block_device() || m.rdev() != rdev {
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
    parse_membership(&read_limit(
        File::open(format!("/proc/{pid}/cgroup"))?,
        4096,
    )?)
}

pub(super) fn parse_membership(bytes: &[u8]) -> io::Result<PathBuf> {
    let s = std::str::from_utf8(bytes).map_err(|_| invalid("non-UTF-8 cgroup membership"))?;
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

    /// A disposable inspector can join only the mount view to read kernel
    /// and file identities without taking custody or writing any cgroup state.
    pub(super) fn enter_mount_view(&self, attempt: &str) -> io::Result<()> {
        let ns = self.keeper_namespace(attempt)?;
        if mount_ns(Path::new("/proc/self/ns/mnt"))?.1 != self.mount_namespace {
            zero(unsafe { libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNS) })?;
        }
        Ok(())
    }

    /// A separately approved supervisor places only *itself*. The service,
    /// controller and every other process are untouched. The preparation
    /// keeper does not process launch requests and cannot spend an attempt.
    pub(super) fn join(&self, attempt: &str) -> io::Result<()> {
        use std::io::Write;
        self.enter_mount_view(attempt)?;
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
