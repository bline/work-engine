//! Attempt-owned volatile backing. The journal, receiver spool, and tool
//! workspace have distinct tmpfs instances and different writer frontiers.
use super::super::resources::{HOSTED_SPOOL_BYTES, fd_path, fs_type, hosted_spool, open, protected, read_limit};
use super::super::{DirectoryIdentity, OciPlan, invalid, zero};
use super::workspace::{self, VerifiedSeed};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::{ffi::OsStrExt, fs::DirBuilderExt};
use std::path::{Path, PathBuf};

const HOST_BYTES: u64 = 512 * 1024 * 1024;
const HOST_INODES: u64 = 32_768;
const SPOOL_INODES: u64 = 2_048;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::direct_runc) enum WorkspaceAccess {
    Writable,
    Sealed,
}

struct Volume {
    path: PathBuf,
    fd: File,
    identity: DirectoryIdentity,
}

impl Volume {
    // The caller holds the protected attempt allocation and the keeper's
    // non-shared mount namespace. Never adopt an existing directory or mount.
    fn create(path: &Path, uid: u32, gid: u32, bytes: u64, inodes: u64) -> io::Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| invalid("volume has no parent"))?;
        let parent = protected(parent, 0o700)?;
        let parent_mount = DirectoryIdentity::observe(&parent)?.mount_id;
        let mountinfo = mountinfo(Path::new("/proc/self/mountinfo"))?;
        let (fields, _) = unique_mount_row(&mountinfo, parent_mount)?;
        if fields
            .split_ascii_whitespace()
            .skip(6)
            .any(|tag| tag.starts_with("shared:"))
        {
            return Err(invalid("volatile mount would propagate outside keeper"));
        }
        fs::DirBuilder::new().mode(0o700).create(path)?;
        let target = cpath(path)?;
        let options = CString::new(format!(
            "mode=0700,uid={uid},gid={gid},size={bytes},nr_inodes={inodes},noswap"
        ))
        .map_err(invalid)?;
        if let Err(error) = zero(unsafe {
            libc::mount(
                c"tmpfs".as_ptr(),
                target.as_ptr(),
                c"tmpfs".as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                options.as_ptr().cast(),
            )
        }) {
            fs::remove_dir(path)?;
            return Err(error);
        }
        let fd = open(path, true)?;
        let identity = DirectoryIdentity::observe(&fd)?;
        if identity.mount_id == parent_mount {
            // No unmount authority if we cannot independently identify the new mount.
            return Err(invalid("volatile mount placement not established"));
        }
        let made = Self {
            path: path.into(),
            fd,
            identity,
        };
        if let Err(error) = made.check(uid, gid, bytes, inodes) {
            made.remove()?;
            return Err(error);
        }
        Ok(made)
    }

    fn check(&self, uid: u32, gid: u32, bytes: u64, inodes: u64) -> io::Result<()> {
        self.check_access(uid, gid, bytes, inodes, WorkspaceAccess::Writable, false)
    }

    fn check_access(&self, uid: u32, gid: u32, bytes: u64, inodes: u64,
        access: WorkspaceAccess, workspace: bool,
    ) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let stat = self.fd.metadata()?;
        let mut vfs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        zero(unsafe { libc::fstatvfs(self.fd.as_raw_fd(), vfs.as_mut_ptr()) })?;
        let vfs = unsafe { vfs.assume_init() };
        let baseline = libc::ST_NOSUID | libc::ST_NODEV | libc::ST_NOEXEC;
        let required = baseline | if access == WorkspaceAccess::Sealed { libc::ST_RDONLY } else { 0 };
        if fs_type(&self.fd)? != libc::TMPFS_MAGIC
            || DirectoryIdentity::observe(&open(&self.path, true)?)? != self.identity
            || (stat.uid(), stat.gid(), stat.mode() & 0o7777) != (uid, gid, 0o700)
            || vfs.f_flag & (baseline | libc::ST_RDONLY) != required
            || vfs.f_blocks.checked_mul(vfs.f_frsize) != Some(bytes)
            || vfs.f_files != inodes
        {
            return Err(invalid("volatile mount identity or exact capacity differs"));
        }
        let raw = mountinfo(Path::new("/proc/self/mountinfo"))?;
        if workspace {
            exact_workspace_mount(&raw, &self.identity, access)
        } else {
            private_nonswappable_root(&raw, self.identity.mount_id)
        }
    }

    fn remove(self) -> io::Result<()> {
        if DirectoryIdentity::observe(&open(&self.path, true)?)? != self.identity {
            return Err(invalid("will not unmount a crossed volatile volume"));
        }
        let target = cpath(&self.path)?;
        // Do not use MNT_DETACH: a busy mount is unknown, not settlement.
        drop(self.fd);
        zero(unsafe { libc::umount2(target.as_ptr(), 0) })?;
        fs::remove_dir(self.path)
    }
}

fn cpath(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(invalid)
}

fn mountinfo(path: &Path) -> io::Result<String> {
    String::from_utf8(read_limit(File::open(path)?, 1024 * 1024)?).map_err(invalid)
}

fn unique_mount_row(raw: &str, mount_id: u64) -> io::Result<(&str, &str)> {
    let mut matching = raw.lines().filter(|line| {
        line.split_ascii_whitespace()
            .next()
            .and_then(|n| n.parse().ok())
            == Some(mount_id)
    });
    let row = matching
        .next()
        .ok_or_else(|| invalid("volatile mount row absent"))?;
    if matching.next().is_some() {
        return Err(invalid("volatile mount row is ambiguous"));
    }
    row.split_once(" - ")
        .ok_or_else(|| invalid("invalid mount row"))
}

fn private_nonswappable_root(raw: &str, mount_id: u64) -> io::Result<()> {
    let (left, right) = unique_mount_row(raw, mount_id)?;
    // Six base fields with no propagation or unbindable tags. A subdirectory
    // bind does not prove ownership of the whole tmpfs and its capacity.
    let left = left.split_ascii_whitespace().collect::<Vec<_>>();
    let right = right.split_ascii_whitespace().collect::<Vec<_>>();
    if !matches!(left.as_slice(), [_, _, _, "/", _, _])
        || !matches!(right.as_slice(), ["tmpfs", "tmpfs", options]
            if options.split(',').any(|opt| opt == "noswap"))
    {
        return Err(invalid(
            "volatile mount is not a private nonswappable tmpfs root",
        ));
    }
    Ok(())
}

fn mount_lines(raw: &str) -> io::Result<impl Iterator<Item = io::Result<(u64, u64, (u32, u32))>> + '_> {
    if raw.is_empty() {
        return Err(invalid("empty mount inventory"));
    }
    Ok(raw.lines().map(|line| {
        let (left, _) = line.split_once(" - ").ok_or_else(|| invalid("invalid mount row"))?;
        let mut fields = left.split_ascii_whitespace();
        let mut number = || fields.next().ok_or_else(|| invalid("mount id absent"))?
            .parse::<u64>().map_err(invalid);
        let id = number()?;
        let parent = number()?;
        let (major, minor) = fields.next().and_then(|s| s.split_once(':'))
            .ok_or_else(|| invalid("mount device absent"))?;
        Ok((id, parent, (major.parse().map_err(invalid)?, minor.parse().map_err(invalid)?)))
    }))
}

fn device(id: &DirectoryIdentity) -> (u32, u32) {
    (libc::major(id.device), libc::minor(id.device))
}

fn exact_workspace_mount(raw: &str, id: &DirectoryIdentity, access: WorkspaceAccess) -> io::Result<()> {
    private_nonswappable_root(raw, id.mount_id)?;
    let (mount, superblock) = unique_mount_row(raw, id.mount_id)?;
    let mode = if access == WorkspaceAccess::Sealed { "ro" } else { "rw" };
    // mountinfo reports per-mount and superblock state separately. MS_BIND |
    // MS_REMOUNT can mark one mount ro while another mount can still write.
    if mount.split_ascii_whitespace().nth(5).and_then(|s| s.split(',').next()) != Some(mode)
        || superblock.split_ascii_whitespace().nth(2).and_then(|s| s.split(',').next()) != Some(mode)
    {
        return Err(invalid("workspace mount and superblock access do not match the cut"));
    }
    for row in mount_lines(raw)? {
        let (mount, parent, dev) = row?;
        if (mount == id.mount_id) != (dev == device(id)) || parent == id.mount_id {
            return Err(invalid("workspace keeper mount has an alias or a nested mount"));
        }
    }
    Ok(())
}

pub(in crate::direct_runc) fn workspace_absent_from_view(path: &Path, backing: &DirectoryIdentity) -> io::Result<()> {
    let raw = mountinfo(path)?;
    for row in mount_lines(&raw)? {
        let (mount, _, dev) = row?;
        if mount == backing.mount_id || dev == device(backing) {
            return Err(invalid("workspace backing visible outside its expected holder"));
        }
    }
    Ok(())
}

/// Independent keeper readback from the selected source path. No identity
/// supplied by a tool request is used to open the workspace.
pub(in crate::direct_runc) fn observe_workspace(plan: &OciPlan) -> io::Result<DirectoryIdentity> {
    Ok(open_workspace(plan, WorkspaceAccess::Writable)?.1)
}

pub(in crate::direct_runc) fn open_workspace(
    plan: &OciPlan,
    access: WorkspaceAccess,
) -> io::Result<(File, DirectoryIdentity)> {
    if !plan.is_hosted() {
        return Err(invalid("workspace outside hosted attempt"));
    }
    let allocation = protected(plan.allocation(), 0o700)?;
    let state = protected(&plan.allocation().join("pi-host"), 0o700)?;
    let spool = hosted_spool(plan)?;
    let path = plan.allocation().join("workspace");
    let fd = open(&path, true)?;
    let identity = DirectoryIdentity::observe(&fd)?;
    for other in [allocation, state, spool] {
        let other = DirectoryIdentity::observe(&other)?;
        if identity.device == other.device || identity.mount_id == other.mount_id {
            return Err(invalid("workspace crosses another keeper backing"));
        }
    }
    let principal = plan.principal();
    let volume = Volume { path, fd, identity };
    volume.check_access(principal.uid, principal.gid, workspace::BYTES, workspace::INODES, access, true)?;
    Ok((volume.fd, volume.identity))
}

/// One-way final writer barrier, under the existing trusted Host fence. No
/// bind-only remount, force flag or writable reopening. The kernel's ordinary
/// read-only superblock transition fails if VFS cannot quiesce writers; even
/// an unobserved alias of this *same superblock* cannot authorize mutation.
/// Independently verified keeper/OCI/descriptor custody is still required:
/// this syscall neither enumerates holders nor proves their unmount.
pub(super) fn seal_workspace(plan: &OciPlan) -> io::Result<DirectoryIdentity> {
    let (fd, before) = open_workspace(plan, WorkspaceAccess::Writable)?;
    let target = cpath(&fd_path(&fd))?;
    zero(unsafe {
        libc::mount(
            std::ptr::null(), target.as_ptr(), std::ptr::null(),
            libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            c"noswap".as_ptr().cast(),
        )
    })?;
    let (_, after) = open_workspace(plan, WorkspaceAccess::Sealed)?;
    if before != after || DirectoryIdentity::observe(&fd)? != after {
        return Err(invalid("workspace seal changed backing"));
    }
    Ok(after)
}

/// Same-namespace observation of the three distinct mounted write surfaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::direct_runc) struct Volumes {
    pub(in crate::direct_runc) workspace: DirectoryIdentity,
    state: DirectoryIdentity,
    pub(in crate::direct_runc) spool: DirectoryIdentity,
}

impl Volumes {
    pub(in crate::direct_runc) fn observe(plan: &OciPlan, access: WorkspaceAccess) -> io::Result<Self> {
        let (work_fd, workspace) = open_workspace(plan, access)?;
        let principal = plan.principal();
        let state_path = plan.allocation().join("pi-host");
        let spool_path = state_path.join("coding-spool");
        let state_fd = protected(&state_path, 0o700)?;
        let spool_fd = hosted_spool(plan)?;
        let state = DirectoryIdentity::observe(&state_fd)?;
        let spool = DirectoryIdentity::observe(&spool_fd)?;
        Volume {
            path: state_path,
            fd: state_fd,
            identity: state.clone(),
        }
        .check(0, 0, HOST_BYTES, HOST_INODES)?;
        Volume {
            path: spool_path,
            fd: spool_fd,
            identity: spool.clone(),
        }
        .check(
            principal.uid,
            principal.gid,
            HOSTED_SPOOL_BYTES,
            SPOOL_INODES,
        )?;
        drop(work_fd);
        let observed = Self {
            workspace,
            state,
            spool,
        };
        observed.check_distinct()?;
        Ok(observed)
    }

    fn check_distinct(&self) -> io::Result<()> {
        let ids = [&self.state, &self.spool, &self.workspace];
        if ids.iter().enumerate().any(|(i, a)| {
            ids[..i]
                .iter()
                .any(|b| a.device == b.device || a.mount_id == b.mount_id)
        }) {
            return Err(invalid("volatile mount identities overlap"));
        }
        Ok(())
    }

    pub(in crate::direct_runc) fn check_released(
        &self,
        plan: &OciPlan,
        allocation: &File,
    ) -> io::Result<()> {
        self.check_distinct()?;
        if !plan.is_hosted()
            || !super::super::archive::absent(allocation, "pi-host")?
            || !super::super::archive::absent(allocation, "workspace")?
        {
            return Err(invalid("volatile backing path remains after disposal"));
        }
        self.absent_in_mountinfo(&mountinfo(Path::new("/proc/self/mountinfo"))?)
    }

    fn absent_in_mountinfo(&self, raw: &str) -> io::Result<()> {
        for row in mount_lines(raw)? {
            let (mount, _, dev) = row?;
            if [&self.state, &self.spool, &self.workspace].into_iter()
                .any(|candidate| mount == candidate.mount_id || dev == device(candidate))
            {
                return Err(invalid("retired volatile mount or same-device alias is still present"));
            }
        }
        Ok(())
    }
}

pub(super) struct Staging {
    state: Option<Volume>,
    spool: Option<Volume>,
    workspace: Option<Volume>,
    // Pre-entry cleanup is allowed while no receiver/tool ever held the
    // mounts. After OCI might have entered, require explicit all-writer
    // reconciliation rather than treating Drop as evidence.
    pre_entry: bool,
}

impl Staging {
    pub(super) fn fresh(plan: &OciPlan) -> io::Result<Self> {
        if !plan.is_hosted() {
            return Err(invalid("volatile stage outside hosted attempt"));
        }
        let state = Volume::create(
            &plan.allocation().join("pi-host"),
            0,
            0,
            HOST_BYTES,
            HOST_INODES,
        )?;
        Ok(Self {
            state: Some(state),
            spool: None,
            workspace: None,
            pre_entry: true,
        })
    }

    pub(super) fn stage_workspace(
        &mut self,
        plan: &OciPlan,
        selected: &crate::pi_docker::Tree,
    ) -> io::Result<VerifiedSeed> {
        let allocation = plan.allocation();
        if !self.pre_entry
            || self.workspace.is_some()
            || allocation.starts_with(&selected.root)
            || selected.root.starts_with(allocation)
            || selected.manifest.path.starts_with(allocation)
        {
            return Err(invalid("workspace staging crosses selected allocation"));
        }
        let principal = plan.principal();
        self.workspace = Some(Volume::create(
            &allocation.join("workspace"),
            principal.uid,
            principal.gid,
            workspace::BYTES,
            workspace::INODES,
        )?);
        let volume = self.workspace.as_ref().unwrap();
        let seed = workspace::stage(selected, &volume.fd, principal)?;
        volume.check_access(principal.uid, principal.gid, workspace::BYTES, workspace::INODES,
            WorkspaceAccess::Writable, true)?;
        Ok(seed)
    }

    pub(super) fn mount_spool(&mut self, plan: &OciPlan) -> io::Result<()> {
        let state = self
            .state
            .as_ref()
            .ok_or_else(|| invalid("no staged journal"))?;
        state.check(0, 0, HOST_BYTES, HOST_INODES)?;
        if self.spool.is_some() || !self.pre_entry {
            return Err(invalid("spool is not in fresh staging"));
        }
        let principal = plan.principal();
        let spool = Volume::create(
            &state.path.join("coding-spool"),
            principal.uid,
            principal.gid,
            HOSTED_SPOOL_BYTES,
            SPOOL_INODES,
        )?;
        self.spool = Some(spool);
        self.recheck(plan)
    }

    pub(super) fn recheck(&self, plan: &OciPlan) -> io::Result<()> {
        self.recheck_access(plan, WorkspaceAccess::Writable)
    }

    fn recheck_access(&self, plan: &OciPlan, access: WorkspaceAccess) -> io::Result<()> {
        let state = self
            .state
            .as_ref()
            .ok_or_else(|| invalid("no staged journal"))?;
        let spool = self
            .spool
            .as_ref()
            .ok_or_else(|| invalid("no staged spool"))?;
        state.check(0, 0, HOST_BYTES, HOST_INODES)?;
        let principal = plan.principal();
        spool.check(
            principal.uid,
            principal.gid,
            HOSTED_SPOOL_BYTES,
            SPOOL_INODES,
        )?;
        let workspace = self
            .workspace
            .as_ref()
            .ok_or_else(|| invalid("no staged workspace"))?;
        workspace.check_access(principal.uid, principal.gid, workspace::BYTES, workspace::INODES, access, true)?;
        if state.identity.device == spool.identity.device
            || state.identity.device == workspace.identity.device
            || spool.identity.device == workspace.identity.device
            || DirectoryIdentity::observe(&hosted_spool(plan)?)? != spool.identity
        {
            return Err(invalid(
                "journal, receiver spool and workspace are not independent",
            ));
        }
        Ok(())
    }

    pub(super) fn before_entry(&mut self, plan: &OciPlan) -> io::Result<()> {
        if !self.pre_entry {
            return Err(invalid("volatile state was already exposed"));
        }
        self.recheck(plan)?;
        self.pre_entry = false;
        Ok(())
    }

    /// Caller holds the separate cleanup lease, has retired every writer,
    /// and no longer holds a Host or observer FD against the volatile state.
    pub(super) fn dispose_retired(
        mut self,
        plan: &OciPlan,
        allocation: &File,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<Volumes> {
        if self.pre_entry {
            return Err(invalid("entered volatile custody not established"));
        }
        check()?;
        self.recheck_access(plan, WorkspaceAccess::Sealed)?;
        let spool = self
            .spool
            .take()
            .ok_or_else(|| invalid("spool custody absent"))?;
        let state = self
            .state
            .take()
            .ok_or_else(|| invalid("state custody absent"))?;
        let workspace = self
            .workspace
            .take()
            .ok_or_else(|| invalid("workspace custody absent"))?;
        let volumes = Volumes {
            workspace: workspace.identity.clone(),
            state: state.identity.clone(),
            spool: spool.identity.clone(),
        };
        for volume in [spool, state, workspace] {
            check()?;
            volume.remove()?;
        }
        check()?;
        volumes.check_released(plan, allocation)?;
        allocation.sync_all()?;
        Ok(volumes)
    }

    fn dispose_pre_entry(&mut self) -> io::Result<()> {
        if let Some(spool) = self.spool.take() {
            spool.remove()?;
        }
        if let Some(state) = self.state.take() {
            state.remove()?;
        }
        if let Some(workspace) = self.workspace.take() {
            workspace.remove()?;
        }
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.pre_entry {
            // No protected data was admitted in this state. A cleanup failure
            // leaves the protected allocation unavailable to any fresh attempt.
            let _ = self.dispose_pre_entry();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DirectoryIdentity, Volumes, WorkspaceAccess::*, exact_workspace_mount, private_nonswappable_root};

    #[test]
    fn workspace_seal_requires_a_read_only_superblock_and_exact_keeper_mount() {
        let id = DirectoryIdentity { mount_id: 91, inode: 4, device: libc::makedev(0, 16) };
        let rw = "91 5 0:16 / /owner/workspace rw,nosuid,nodev,noexec - tmpfs tmpfs rw,noswap\n";
        let ro = rw.replace("rw,", "ro,");
        assert!(exact_workspace_mount(rw, &id, Writable).is_ok());
        assert!(exact_workspace_mount(&ro, &id, Sealed).is_ok());
        assert!(exact_workspace_mount(&ro, &id, Writable).is_err(), "sealed volume cannot reenter tools");
        for bad in [
            rw.to_owned(),
            rw.replacen("rw,", "ro,", 1), // A bind-only read-only remount is not a seal.
            ro.replace("0:16", "0:17"),
            ro.replace(" - ", " shared:4 - "),
            format!("{ro}92 3 0:16 /child /other rw - tmpfs tmpfs ro,noswap\n"),
            format!("{ro}92 91 0:17 / /owner/workspace/nested rw - tmpfs tmpfs rw\n"),
        ] {
            assert!(exact_workspace_mount(&bad, &id, Sealed).is_err(), "{bad}");
        }
    }

    #[test]
    fn retired_mount_readback_refuses_reused_id_or_live_alias() {
        let id = |id: u64, minor| DirectoryIdentity {
            mount_id: id,
            inode: 5,
            device: libc::makedev(0, minor),
        };
        let retired = Volumes {
            workspace: id(10, 15),
            state: id(11, 16),
            spool: id(12, 17),
        };
        let alone = "5 1 0:14 / /owner rw - tmpfs tmpfs rw\n";
        assert!(retired.check_distinct().is_ok());
        assert!(retired.absent_in_mountinfo(alone).is_ok());
        for joined in [
            "10 5 0:29 / /replacement rw - tmpfs tmpfs rw\n",
            "60 5 0:17 /alias /mnt rw - tmpfs tmpfs rw\n",
            "60 5 invalid / /mnt rw - tmpfs tmpfs rw\n",
        ] {
            assert!(
                retired
                    .absent_in_mountinfo(&format!("{alone}{joined}"))
                    .is_err()
            );
        }
        assert!(retired.absent_in_mountinfo("").is_err());
    }

    #[test]
    fn volatile_mount_requires_private_nonswappable_root_at_retained_identity() {
        const ROW: &str = "91 5 0:16 / /owner/state rw,nosuid,nodev,noexec - tmpfs tmpfs rw,size=524288k,noswap\n";
        assert!(private_nonswappable_root(ROW, 91).is_ok());
        assert!(private_nonswappable_root(ROW, 5).is_err());
        for altered in [
            ROW.replace(",noswap", ""),
            ROW.replace(" - ", " shared:4 - "),
            ROW.replace("/ /owner", "/sub /owner"),
            ROW.replace("tmpfs tmpfs", "ext4 tmpfs"),
            format!("{ROW}{ROW}"),
        ] {
            assert!(private_nonswappable_root(&altered, 91).is_err());
        }
    }
}
