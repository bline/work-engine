//! Fixed diagnostic selection and separate scoped-disposal grant. Nothing
//! here allocates a namespace, cgroup, loop, principal, or writable export.
use super::super::{
    DirectoryIdentity, HandoffSchedule, InitGeneration, InputIdentity, OciPlan, ResourcePins,
    archive, invalid, oci, resources, selection, within,
};
use serde::Deserialize;
use std::{
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    time::Instant,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    schema: String,
    id: String,
    boot_id: String,
    kernel_version_sha256: String,
    keeper: InitGeneration,
    mount_namespace: InputIdentity,
    allocation: DirectoryIdentity,
    archive: DirectoryIdentity,
    supervisor_group: DirectoryIdentity,
    cli_group: DirectoryIdentity,
    workload_parent: DirectoryIdentity,
    unmounted_root: DirectoryIdentity,
    cleanup_sha256: String,
    device_reference_sha256: String,
    activation_executable_sha256: String,
    resources: ResourcePins,
    start_at_ms: u64,
    launch_until_ms: u64,
    max_run_ms: u64,
    cleanup_until_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cleanup {
    schema: String,
    id: String,
    boot_id: String,
    mount_namespace: InputIdentity,
    allocation: DirectoryIdentity,
    root: DirectoryIdentity,
    output: DirectoryIdentity,
    cli_group: DirectoryIdentity,
    workload_parent: DirectoryIdentity,
    unmounted_root: DirectoryIdentity,
    start_ms: u64,
    end_ms: u64,
}

pub(in crate::direct_runc) struct Custody {
    selection: Selection,
    selection_sha256: String,
    pub plan: OciPlan,
    pub schedule: HandoffSchedule,
}

const CGROUP: &str = "/sys/fs/cgroup";

pub(in crate::direct_runc) fn cgroup_base(id: &str) -> PathBuf {
    PathBuf::from(format!("{CGROUP}{}/{id}", oci::DIAGNOSTIC_CGROUP_BASE))
}

fn allocation(id: &str) -> PathBuf {
    PathBuf::from(oci::DIAGNOSTIC_ALLOCATION_BASE).join(id)
}

pub(in crate::direct_runc) fn open_allocation(id: &str) -> io::Result<File> {
    if !resources::is_sha(id) {
        return Err(invalid("not a diagnostic id"));
    }
    resources::protected(&PathBuf::from(oci::DIAGNOSTIC_ALLOCATION_BASE), 0o700)?;
    let path = allocation(id);
    let dir = resources::protected(&path, 0o700)?;
    let identity = DirectoryIdentity::observe(&dir)?;
    let mountinfo = resources::read_limit(File::open("/proc/self/mountinfo")?, 1024 * 1024)?;
    require_private_ext4(
        std::str::from_utf8(&mountinfo).map_err(invalid)?,
        path.to_str()
            .ok_or_else(|| invalid("not a diagnostic allocation path"))?,
        identity.mount_id,
    )?;
    Ok(dir)
}

fn require_private_ext4(raw: &str, path: &str, mount_id: u64) -> io::Result<()> {
    let mut found = false;
    for row in raw.lines() {
        let (left, right) = row
            .split_once(" - ")
            .ok_or_else(|| invalid("invalid mountinfo"))?;
        let fields = left.split_ascii_whitespace().collect::<Vec<_>>();
        let [id, _, _, _, mount, _, optional @ ..] = fields.as_slice() else {
            return Err(invalid("invalid mountinfo"));
        };
        if *mount == path {
            if found
                || !optional.is_empty()
                || id.parse::<u64>().ok() != Some(mount_id)
                || right.split_ascii_whitespace().next() != Some("ext4")
            {
                return Err(invalid(
                    "diagnostic allocation is not the unique private ext4 mount",
                ));
            }
            found = true;
        }
    }
    if !found {
        return Err(invalid("private ext4 diagnostic allocation mount absent"));
    }
    Ok(())
}

pub(super) fn check_selector(id: &str, digest: &str) -> io::Result<()> {
    if !resources::is_sha(id) || !resources::is_sha(digest) {
        return Err(invalid("expected exact diagnostic id and approval digest"));
    }
    Ok(())
}

pub(super) fn protected_executable(pid: u32) -> io::Result<File> {
    let fd = File::open(format!("/proc/{pid}/exe"))?;
    let m = fd.metadata()?;
    if !m.is_file() || m.uid() != 0 || m.gid() != 0 || m.nlink() != 1 || m.mode() & 0o7777 != 0o500
    {
        return Err(invalid(
            "diagnostic activation executable is not a protected root inode",
        ));
    }
    Ok(fd)
}

pub(in crate::direct_runc) fn require_same_executable(parent: u32) -> io::Result<()> {
    let a = protected_executable(parent)?.metadata()?;
    let b = protected_executable(std::process::id())?.metadata()?;
    if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
        return Err(invalid(
            "diagnostic observer was not execed from its exact supervisor image",
        ));
    }
    Ok(())
}

fn selection_bytes(dir: &File) -> io::Result<Vec<u8>> {
    resources::read_private(
        &resources::fd_path(dir).join("diagnostic-selection.json"),
        16 * 1024,
    )
}

impl Custody {
    pub(in crate::direct_runc) fn open(id: &str, pin: &str) -> io::Result<Self> {
        check_selector(id, pin)?;
        // The caller's digest only selects bytes from this root-controlled
        // namespace. It is not authority to supply paths, bytes or approvals.
        let dir = open_allocation(id)?;
        let selection = Self::parse(&selection_bytes(&dir)?, id, pin)?;
        if DirectoryIdentity::observe(&dir)? != selection.allocation
            || resources::hash(
                &protected_executable(std::process::id())?,
                128 * 1024 * 1024,
            )? != selection.activation_executable_sha256
        {
            return Err(invalid(
                "commissioning crosses diagnostic allocation or activation executable",
            ));
        }
        let schedule = HandoffSchedule {
            start_at_ms: selection.start_at_ms,
            launch_until_ms: selection.launch_until_ms,
            max_run_ms: selection.max_run_ms,
            cleanup_until_ms: selection.cleanup_until_ms,
        };
        schedule.validate()?;
        if selection.max_run_ms > selection::MAX_RUN_MS
            || selection.cleanup_until_ms - selection.launch_until_ms > selection::MAX_RUN_MS
            || selection.cleanup_until_ms - selection.start_at_ms > 4 * selection::MAX_RUN_MS
        {
            return Err(invalid("diagnostic lease exceeds its single-run bound"));
        }
        let plan = OciPlan::diagnostic(id.to_owned(), selection.resources.clone(), schedule)?;
        let custody = Self {
            selection,
            selection_sha256: pin.to_owned(),
            plan,
            schedule,
        };
        custody.allocation()?;
        Ok(custody)
    }

    fn parse(raw: &[u8], id: &str, digest: &str) -> io::Result<Selection> {
        if crate::digest(raw) != digest {
            return Err(invalid("diagnostic approval digest differs"));
        }
        let s: Selection = serde_json::from_slice(raw)?;
        if s.schema != "work-engine.root-diagnostic.selection.v1"
            || s.id != id
            || !resources::is_sha(&s.cleanup_sha256)
            || !resources::is_sha(&s.device_reference_sha256)
            || !resources::is_sha(&s.activation_executable_sha256)
            || !resources::is_sha(&s.kernel_version_sha256)
            || s.keeper.runtime_id != id
            || s.keeper.boot_id != s.boot_id
        {
            return Err(invalid("diagnostic selection crosses exact scratch"));
        }
        Ok(s)
    }

    fn bind_policy(&self, dir: &File) -> io::Result<super::super::observe::PolicyPin> {
        let raw = resources::read_private(
            &resources::fd_path(dir).join("diagnostic-device-reference.json"),
            8192,
        )?;
        super::reference::bind(
            &raw,
            &self.selection.device_reference_sha256,
            &self.selection.boot_id,
            &self.selection.kernel_version_sha256,
            &self.selection.activation_executable_sha256,
        )
    }

    pub(in crate::direct_runc) fn resources(&self) -> &ResourcePins {
        &self.selection.resources
    }

    pub(in crate::direct_runc) fn unmounted_root(&self) -> &DirectoryIdentity {
        &self.selection.unmounted_root
    }

    pub(in crate::direct_runc) fn workload_parent(&self) -> &DirectoryIdentity {
        &self.selection.workload_parent
    }

    pub(in crate::direct_runc) fn cli_path(&self) -> PathBuf {
        cgroup_base(self.plan.attempt_id()).join("cli")
    }

    pub(in crate::direct_runc) fn cli(&self) -> io::Result<File> {
        resources::checked_group(&self.cli_path(), &self.selection.cli_group)
    }

    fn allocation(&self) -> io::Result<File> {
        let dir = resources::protected(self.plan.allocation(), 0o700)?;
        if DirectoryIdentity::observe(&dir)? != self.selection.allocation {
            return Err(invalid("visible diagnostic scratch allocation changed"));
        }
        Ok(dir)
    }

    pub(in crate::direct_runc) fn archive(&self) -> io::Result<File> {
        let dir = resources::protected(&self.plan.allocation().join("evidence"), 0o700)?;
        if DirectoryIdentity::observe(&dir)? != self.selection.archive {
            return Err(invalid("protected diagnostic archive changed"));
        }
        Ok(dir)
    }

    fn generation_present(&self, generation: &InitGeneration) -> io::Result<()> {
        if generation.runtime_id != self.plan.attempt_id()
            || generation.boot_id != self.selection.boot_id
            || InitGeneration::observe(&generation.runtime_id, generation.pid)? != *generation
        {
            return Err(invalid("diagnostic crossed boot or task generation"));
        }
        Ok(())
    }

    pub(in crate::direct_runc) fn survivor(&self, supervisor: &InitGeneration) -> io::Result<()> {
        let s = &self.selection;
        let base = cgroup_base(self.plan.attempt_id());
        let group = base.join("supervisor");
        let private = |pid| -> io::Result<InputIdentity> {
            let (file, id) = resources::mount_ns(&PathBuf::from(format!("/proc/{pid}/ns/mnt")))?;
            if resources::fs_type(&file)? != libc::NSFS_MAGIC {
                return Err(invalid("diagnostic mount namespace fd not nsfs"));
            }
            Ok(id)
        };
        self.generation_present(supervisor)?;
        self.generation_present(&s.keeper)?;
        if s.keeper.pid == supervisor.pid
            || resources::membership(supervisor.pid)? != group
            || resources::membership(std::process::id())? != group
            || resources::membership(s.keeper.pid)? != group
            || private(supervisor.pid)? != s.mount_namespace
            || private(std::process::id())? != s.mount_namespace
            || private(s.keeper.pid)? != s.mount_namespace
            || private(1)? == s.mount_namespace
            || super::reference::kernel_digest()? != s.kernel_version_sha256
        {
            return Err(invalid("diagnostic placement/mount keeper/kernel crossed"));
        }
        resources::checked_group(&group, &s.supervisor_group)?;
        resources::checked_group(&base.join("workload"), &s.workload_parent)?;
        self.allocation()?;
        self.archive()?;
        self.generation_present(&s.keeper)?;
        self.generation_present(supervisor)
    }

    pub(in crate::direct_runc) fn gate(
        &self,
        supervisor: &InitGeneration,
    ) -> io::Result<super::super::observe::PolicyPin> {
        self.survivor(supervisor)?;
        let dir = self.allocation()?;
        let raw = selection_bytes(&dir)?;
        Self::parse(&raw, self.plan.attempt_id(), &self.selection_sha256)?;
        self.cli()?;
        self.bind_policy(&dir)
    }

    pub(in crate::direct_runc) fn cleanup_clock(&self, deadline: Instant) -> io::Result<()> {
        cleanup_clock(self.schedule, || within(deadline), selection::wall)
    }

    pub(in crate::direct_runc) fn cleanup(
        &self,
        supervisor: &InitGeneration,
        dir: &File,
        deadline: Instant,
    ) -> io::Result<()> {
        checked_cleanup(
            || self.cleanup_clock(deadline),
            &self.selection.cleanup_sha256,
            || {
                self.survivor(supervisor)?;
                resources::read_private(
                    &resources::fd_path(dir).join("diagnostic-cleanup.json"),
                    8192,
                )
            },
            |raw| self.cleanup_scope(dir, raw),
        )
    }

    fn cleanup_scope(&self, dir: &File, raw: &[u8]) -> io::Result<()> {
        let g: Cleanup = serde_json::from_slice(raw)?;
        let s = &self.selection;
        if g.schema != "work-engine.root-diagnostic.cleanup.v1"
            || g.id != s.id
            || g.boot_id != s.boot_id
            || g.mount_namespace != s.mount_namespace
            || g.allocation != s.allocation
            || DirectoryIdentity::observe(dir)? != s.allocation
            || g.root != s.resources.root
            || g.output != s.resources.output
            || g.cli_group != s.cli_group
            || g.workload_parent != s.workload_parent
            || g.unmounted_root != s.unmounted_root
            || (g.start_ms, g.end_ms) != (s.start_at_ms, s.cleanup_until_ms)
        {
            return Err(invalid(
                "no exact separate cleanup grant for diagnostic scope",
            ));
        }
        Ok(())
    }

    pub(super) fn fresh(&self, prep: &resources::Prepared, sink: &File) -> io::Result<()> {
        if DirectoryIdentity::observe(sink)? != self.selection.archive
            || DirectoryIdentity::observe(&prep.dir)? != self.selection.allocation
            || fs::read_dir(resources::fd_path(sink))?
                .next()
                .transpose()?
                .is_some()
            || !archive::absent(&prep.bundle, "config.json")?
        {
            return Err(invalid("diagnostic scratch or evidence archive not fresh"));
        }
        for name in ["r", "p", "runc.log", "init.pid"] {
            if !archive::absent(&prep.dir, name)? {
                return Err(invalid("diagnostic runtime coordinates already spent"));
            }
        }
        if !selection::group_empty(&self.cli()?)? {
            return Err(invalid("diagnostic CLI group not fresh"));
        }
        Ok(())
    }
}

pub(super) fn cleanup_clock(
    schedule: HandoffSchedule,
    mut monotonic: impl FnMut() -> io::Result<()>,
    wall: impl FnOnce() -> io::Result<u64>,
) -> io::Result<()> {
    monotonic()?;
    schedule.check_reconcile_time(wall()?)?;
    monotonic()
}

pub(super) fn checked_cleanup(
    mut clock: impl FnMut() -> io::Result<()>,
    digest: &str,
    read: impl FnOnce() -> io::Result<Vec<u8>>,
    scope: impl FnOnce(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    clock()?;
    let raw = read()?;
    if crate::digest(&raw) != digest {
        return Err(invalid(
            "no exact separate cleanup grant for diagnostic scope",
        ));
    }
    scope(&raw)?;
    clock()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_requires_a_single_non_propagating_ext4_mount() {
        let at = "/run/we-root-probe/fresh";
        let good = format!("22 3 8:1 /fresh {at} rw - ext4 /dev/example rw\n");
        assert!(require_private_ext4(&good, at, 22).is_ok());
        for bad in [
            good.replace("rw -", "rw shared:3 -"),
            good.replace("rw -", "rw master:3 -"),
            good.replace("ext4", "tmpfs"),
            format!("{good}{good}"),
            good.replace("22 ", "23 "),
        ] {
            assert!(require_private_ext4(&bad, at, 22).is_err());
        }
    }

    #[test]
    fn default_and_unbound_argv_do_not_reach_host_operations() {
        let dispatch = |args: &[&str]| {
            super::super::super::launch::entry(
                args.iter().map(|arg| std::ffi::OsString::from(*arg)),
            )
            .unwrap_err()
            .to_string()
        };
        assert!(dispatch(&[]).contains("disabled by default"));
        assert!(dispatch(&["run-root-diagnostic"]).contains("disabled by default"));
        assert!(
            dispatch(&["run-root-diagnostic", "/tmp/selection", &"a".repeat(64)])
                .contains("expected exact diagnostic id")
        );
        assert!(
            dispatch(&["run-root-diagnostic", "a", "b", "extra"]).contains("disabled by default")
        );
    }

    #[test]
    fn selector_never_accepts_paths_or_missing_digest() {
        let id = "a".repeat(64);
        let sha = "b".repeat(64);
        for (id, digest) in [
            ("../scratch", sha.as_str()),
            (&id, ""),
            (&id, "../authority"),
        ] {
            assert!(check_selector(id, digest).is_err());
        }
        assert!(check_selector(&id, &sha).is_ok());
    }
}
