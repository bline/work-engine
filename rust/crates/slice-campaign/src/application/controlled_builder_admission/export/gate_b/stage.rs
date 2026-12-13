//! A single-export, root-owned stage. Search-only access to the selected
//! execution group does not expose the settlement or Campaign object store.
use super::*;
use rustix::fs::{
    AtFlags, ResolveFlags, StatxFlags, chownat, fchmod, fgetxattr, mkdirat, openat2, statx,
};
use rustix::io::Errno;
use rustix::process::{Gid, Uid};
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::{ffi::OsStringExt, fs::PermissionsExt};

const CANDIDATE: &str = "candidate";
pub(super) const LINKED: &str = "cleared-executable";
const MAX_MEMBERS: usize = 65_536;

#[derive(Deserialize)]
struct ProtectedStage {
    schema: u32,
    execution_gid: u32,
    stage: RootPin,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RootPin {
    root: PathBuf,
    device: u64,
    inode: u64,
}

#[derive(Deserialize)]
struct GateBRoots {
    stage: RootPin,
    settlement: RootPin,
    integrity_handoff: RootPin,
    integrity_archive: ArchivePin,
}

#[derive(Deserialize)]
struct ArchivePin {
    root: PathBuf,
    device: u64,
    inode: u64,
}

pub(super) fn check_a11h_roots(document: &str) -> Result<()> {
    let roots: GateBRoots = serde_json::from_str(document).map_err(invalid)?;
    for (actual, leaf) in [
        (&roots.stage.root, "stage"),
        (&roots.settlement.root, "settlement"),
        (&roots.integrity_handoff.root, "integrity-handoff"),
        (&roots.integrity_archive.root, "integrity-archive"),
    ] {
        if actual.as_os_str() != Path::new("/var/lib/work-engine/a11h-gate-b").join(leaf).as_os_str() {
            return Err(invalid("Gate B custody root crosses A11h deployment scope"));
        }
    }
    Ok(())
}

pub(super) fn check_custody_roots(document: &str, protected: &[&Path]) -> Result<()> {
    const MAX_MOUNTINFO_BYTES: u64 = 4 * 1024 * 1024;
    let read_topology = || -> Result<Vec<u8>> {
        let mut raw = Vec::new();
        File::open("/proc/self/mountinfo")
            .map_err(invalid)?
            .take(MAX_MOUNTINFO_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(invalid)?;
        if raw.len() as u64 > MAX_MOUNTINFO_BYTES {
            return Err(invalid(
                "Gate B mount topology exceeds the observation bound",
            ));
        }
        Ok(raw)
    };
    let raw = read_topology()?;
    check_custody_topology(document, protected, &raw, mount_id)?;
    if raw != read_topology()? {
        return Err(invalid(
            "Gate B mount topology changed during custody readback",
        ));
    }
    Ok(())
}

fn check_custody_topology(
    document: &str,
    protected: &[&Path],
    mountinfo: &[u8],
    observe_mount: impl Fn(&Path) -> Result<u64>,
) -> Result<()> {
    let roots: GateBRoots = serde_json::from_str(document).map_err(invalid)?;
    let archive = RootPin {
        root: roots.integrity_archive.root,
        device: roots.integrity_archive.device,
        inode: roots.integrity_archive.inode,
    };
    let roots = [
        &roots.stage,
        &roots.settlement,
        &roots.integrity_handoff,
        &archive,
    ];
    let mut owned = Vec::new();
    for &path in protected {
        // The workspace may already have been retired. Its reserved name
        // still cannot contain a Gate B root.
        let mut existing = path;
        let mut suffix = Vec::new();
        let metadata = loop {
            match fs::symlink_metadata(existing) {
                Ok(found) if found.is_dir() => break found,
                Ok(_) => return Err(invalid("Gate B protected custody is not a directory")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    suffix.push(existing.file_name().ok_or_else(|| invalid(error))?);
                    existing = existing
                        .parent()
                        .ok_or_else(|| invalid("unrooted custody path"))?;
                }
                Err(error) => return Err(invalid(error)),
            }
        };
        let mut canonical = fs::canonicalize(existing).map_err(invalid)?;
        let mount = observe_mount(&canonical)?;
        for name in suffix.iter().rev() {
            canonical.push(name);
        }
        let identity = suffix
            .is_empty()
            .then_some((metadata.dev(), metadata.ino()));
        owned.push((path, canonical, identity, mount));
    }
    let common = observe_mount(&roots[0].root)?;
    for (index, root) in roots.iter().enumerate() {
        let selected = (root.device, root.inode);
        let canonical = fs::canonicalize(&root.root).map_err(invalid)?;
        let metadata = fs::symlink_metadata(&root.root).map_err(invalid)?;
        if !metadata.is_dir()
            || canonical.as_os_str() != root.root.as_os_str()
            || selected != (metadata.dev(), metadata.ino())
            || observe_mount(&canonical)? != common
            || owned.iter().any(|(path, canonical, identity, mount)| {
                *mount != common
                    || *identity == Some(selected)
                    || overlap(path, &root.root)
                    || overlap(canonical, &root.root)
            })
            || roots[index + 1..].iter().any(|other| {
                (other.device, other.inode) == selected || overlap(&other.root, &root.root)
            })
        {
            return Err(invalid(
                "Gate B roots are not separate from protected Campaign storage",
            ));
        }
    }
    // One ordinary filesystem mount, with no crossings inside a custody
    // tree (including on the protected side). Matching st_dev or two pinned
    // root inodes alone cannot distinguish bind aliases of descendants.
    let custody = roots
        .iter()
        .map(|r| r.root.as_path())
        .chain(owned.iter().map(|(_, canonical, _, _)| canonical.as_path()))
        .collect::<Vec<_>>();
    let mut anchor = None;
    for row in mountinfo.split(|&b| b == b'\n').filter(|r| !r.is_empty()) {
        let mut fields = row.split(|&b| b == b' ');
        let mut next = || {
            fields
                .next()
                .filter(|x| !x.is_empty())
                .ok_or_else(|| invalid("invalid Gate B mountinfo row"))
        };
        let id = std::str::from_utf8(next()?)
            .map_err(invalid)?
            .parse::<u64>()
            .map_err(invalid)?;
        next()?; // parent ID
        next()?; // major:minor
        let backing = next()?;
        let point = mount_path(next()?)?;
        if id == common {
            if backing != b"/"
                || !custody.iter().all(|path| path.starts_with(&point))
                || anchor.replace(point).is_some()
            {
                return Err(invalid("Gate B custody lacks one full-filesystem anchor"));
            }
        } else if custody.iter().any(|path| point.starts_with(path)) {
            return Err(invalid("unqualified mount crossing in Gate B custody"));
        }
    }
    if anchor.is_none() {
        return Err(invalid("Gate B custody mount is absent from topology"));
    }
    Ok(())
}

fn mount_path(mut bytes: &[u8]) -> Result<PathBuf> {
    let mut path = Vec::with_capacity(bytes.len());
    while let Some((&byte, rest)) = bytes.split_first() {
        if byte != b'\\' {
            path.push(byte);
            bytes = rest;
            continue;
        }
        let (decoded, tail) = match rest {
            [b'0', b'4', b'0', tail @ ..] => (b' ', tail),
            [b'0', b'1', b'1', tail @ ..] => (b'\t', tail),
            [b'0', b'1', b'2', tail @ ..] => (b'\n', tail),
            [b'1', b'3', b'4', tail @ ..] => (b'\\', tail),
            _ => return Err(invalid("invalid Gate B mountinfo path escape")),
        };
        path.push(decoded);
        bytes = tail;
    }
    let path = PathBuf::from(OsString::from_vec(path));
    if !path.is_absolute() {
        return Err(invalid("unrooted Gate B mountinfo path"));
    }
    Ok(path)
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

pub(super) struct Stage {
    pin: ProtectedStage,
    root: File,
    attempt: String,
}

impl Stage {
    pub(super) fn checked(
        document: &str,
        source: &Source,
        key: &ControlledAttemptKey,
    ) -> Result<Self> {
        key.validate()?;
        let pin: ProtectedStage = serde_json::from_str(document).map_err(invalid)?;
        let path = &pin.stage.root;
        if pin.schema != 2
            || [0, u32::MAX].contains(&pin.execution_gid)
            || source.uid != 0
            || path.starts_with(&source.selected.root)
            || source.selected.root.starts_with(path)
        {
            return Err(invalid("Gate B stage is not disjoint root custody"));
        }
        let root = super::super::open_protected_ancestry(path, 0)?;
        let m = root.metadata().map_err(invalid)?;
        if (m.uid(), m.gid(), m.mode() & 0o7777, m.dev(), m.ino())
            != (
                0,
                pin.execution_gid,
                0o710,
                pin.stage.device,
                pin.stage.inode,
            )
        {
            return Err(invalid("Gate B stage root differs from its selection"));
        }
        no_acl(&root)?;
        Ok(Self {
            pin,
            root,
            attempt: key.attempt_id.clone(),
        })
    }

    fn attempt_path(&self) -> PathBuf {
        self.pin.stage.root.join(&self.attempt)
    }

    fn only_attempt(&self) -> Result<()> {
        let mut items = fs::read_dir(&self.pin.stage.root).map_err(invalid)?;
        if items
            .next()
            .transpose()
            .map_err(invalid)?
            .is_none_or(|entry| entry.file_name() != self.attempt.as_str())
            || items.next().is_some()
        {
            return Err(invalid("Gate B stage is not dedicated to one attempt"));
        }
        Ok(())
    }

    pub(super) fn project(
        &self,
        repository: &Path,
        export: &CheckedControlledExport,
    ) -> Result<PathBuf> {
        if fs::read_dir(&self.pin.stage.root)
            .map_err(invalid)?
            .next()
            .is_some()
        {
            return Err(invalid("Gate B selected staging root is already occupied"));
        }
        // No-replace. Any partial materialization is left unusable.
        mkdirat(&self.root, self.attempt.as_str(), Mode::RWXU).map_err(invalid)?;
        self.only_attempt()?;
        let dir = child_dir(&self.root, &self.attempt)?;
        let path = self.attempt_path().join(CANDIDATE);
        stage_checked_export(repository, export, &path)?;
        self.walk_candidate(&path, true)?;
        let gid = Gid::from_raw(self.pin.execution_gid);
        chownat(
            &self.root,
            self.attempt.as_str(),
            Some(Uid::ROOT),
            Some(gid),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(invalid)?;
        fchmod(&dir, Mode::RWXU | Mode::XGRP).map_err(invalid)?;
        dir.sync_all().map_err(invalid)?;
        self.root.sync_all().map_err(invalid)?;
        self.identity()?;
        Ok(path)
    }

    pub(super) fn identity(&self) -> Result<StageIdentity> {
        self.only_attempt()?;
        let attempt = child_dir(&self.root, &self.attempt)?;
        let m = attempt.metadata().map_err(invalid)?;
        if (m.uid(), m.gid(), m.mode() & 0o7777) != (0, self.pin.execution_gid, 0o710) {
            return Err(invalid("Gate B attempt stage has unselected custody"));
        }
        no_acl(&attempt)?;
        let candidate = child_dir(&attempt, CANDIDATE)?;
        let m = candidate.metadata().map_err(invalid)?;
        let path = self.attempt_path().join(CANDIDATE);
        self.walk_candidate(&path, false)?;
        let visible = fs::symlink_metadata(&path).map_err(invalid)?;
        if (m.dev(), m.ino()) != (visible.dev(), visible.ino()) {
            return Err(invalid("Gate B stage inode changed"));
        }
        Ok(StageIdentity {
            path,
            device: m.dev(),
            inode: m.ino(),
        })
    }

    fn walk_candidate(&self, path: &Path, seal: bool) -> Result<()> {
        let mount = mount_id(&self.pin.stage.root)?;
        let mut pending = vec![path.to_path_buf()];
        let mut dirs = Vec::new();
        let mut checked = 0;
        while let Some(member) = pending.pop() {
            let m = fs::symlink_metadata(&member).map_err(invalid)?;
            checked += 1;
            if checked > MAX_MEMBERS || m.uid() != 0 || mount_id(&member)? != mount {
                return Err(invalid(
                    "Gate B candidate ownership or mount topology differs",
                ));
            }
            let mode = if m.is_dir() {
                for entry in fs::read_dir(&member).map_err(invalid)? {
                    pending.push(entry.map_err(invalid)?.path());
                    if pending.len() + checked > MAX_MEMBERS {
                        return Err(invalid("Gate B stage exceeds inventory bound"));
                    }
                }
                0o555
            } else if m.is_file() && m.nlink() == 1 {
                if m.mode() & 0o111 == 0 { 0o444 } else { 0o555 }
            } else {
                return Err(invalid("Gate B stage has an aliased or non-regular member"));
            };
            if seal {
                if m.is_dir() {
                    dirs.push(member);
                } else {
                    set_sealed_mode(&member, mode)?;
                }
            } else if m.mode() & 0o7777 != mode {
                return Err(invalid("Gate B candidate is not sealed"));
            }
        }
        for dir in dirs.into_iter().rev() {
            set_sealed_mode(&dir, 0o555)?;
        }
        Ok(())
    }

    // Reopen the fixed executable sibling (never an integrity-owned path).
    // The Host may only write this no-replace member after Run clearance.
    pub(super) fn check_linked(&self, sha256: &str) -> Result<()> {
        let attempt = child_dir(&self.root, &self.attempt)?;
        let file = File::from(
            openat2(
                &attempt,
                LINKED,
                READ,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
            )
            .map_err(invalid)?,
        );
        let m = file.metadata().map_err(invalid)?;
        no_acl(&file)?;
        const CAP: u64 = 64 * 1024 * 1024;
        if !m.is_file()
            || m.nlink() != 1
            || m.uid() != 0
            || m.mode() & 0o7777 != 0o555
            || !(4..=CAP).contains(&m.len())
        {
            return Err(invalid(
                "Gate B Run executable is not a sealed regular member",
            ));
        }
        let mut raw = Vec::new();
        file.take(CAP + 1).read_to_end(&mut raw).map_err(invalid)?;
        if raw.len() as u64 != m.len() || !raw.starts_with(b"\x7fELF") || raw_sha256(&raw) != sha256
        {
            return Err(invalid(
                "Gate B Run executable differs from the cleared Build",
            ));
        }
        Ok(())
    }
}

fn child_dir(parent: &File, name: &str) -> Result<File> {
    openat2(
        parent,
        name,
        DIR,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .map(File::from)
    .map_err(invalid)
}

fn no_acl(file: &File) -> Result<()> {
    for name in ["system.posix_acl_access", "system.posix_acl_default"] {
        let mut byte = [0u8; 1];
        match fgetxattr(file, name, &mut byte[..]) {
            Err(Errno::NODATA | Errno::NOTSUP) => {}
            _ => return Err(invalid("Gate B projection directory has an unselected ACL")),
        }
    }
    Ok(())
}

fn mount_id(path: &Path) -> Result<u64> {
    let m = statx(
        rustix::fs::CWD,
        path,
        AtFlags::SYMLINK_NOFOLLOW,
        StatxFlags::MNT_ID,
    )
    .map_err(invalid)?;
    if m.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(invalid("Gate B stage mount identity is unavailable"));
    }
    Ok(m.stx_mnt_id)
}

fn set_sealed_mode(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(invalid)?;
    let file = File::open(path).map_err(invalid)?;
    no_acl(&file)?;
    file.sync_all().map_err(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a11h_roots_refuse_each_legacy_alias_before_probing_it() {
        let fields = [("stage", "stage"), ("settlement", "settlement"),
            ("integrity_handoff", "integrity-handoff"), ("integrity_archive", "integrity-archive")];
        let good: serde_json::Value = serde_json::Value::Object(fields.iter().map(|(key, leaf)| {
            ((*key).into(), json!({"root": format!("/var/lib/work-engine/a11h-gate-b/{leaf}"), "device": 1, "inode": 2}))
        }).collect());
        check_a11h_roots(&good.to_string()).unwrap();
        for (key, leaf) in fields {
            let mut wrong = good.clone();
            wrong[key]["root"] = json!(format!("/var/lib/work-engine/direct-runc/{leaf}"));
            assert!(check_a11h_roots(&wrong.to_string()).is_err(), "{key}");
        }
    }

    #[test]
    fn custody_roots_require_exact_distinct_directories_outside_campaign() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(fixture.path()).unwrap();
        let pin = |name: &str| {
            let path = root.join(name);
            fs::create_dir(&path).unwrap();
            let metadata = fs::metadata(&path).unwrap();
            json!({"root": path, "device": metadata.dev(), "inode": metadata.ino()})
        };
        let baseline = json!({
            "settlement": pin("settlement"), "stage": pin("stage"),
            "integrity_handoff": pin("handoff"), "integrity_archive": pin("decisions"),
        });
        let owned = root.join("owned");
        fs::create_dir(&owned).unwrap();
        let check = |plan: &serde_json::Value| check_custody_roots(&plan.to_string(), &[&owned]);
        assert!(check(&baseline).is_ok());

        let mut bad = baseline.clone();
        bad["settlement"] = baseline["stage"].clone();
        assert!(check(&bad).is_err());
        bad["settlement"] = pin("owned/nested");
        assert!(check(&bad).is_err());

        let mut bad = baseline;
        let alias = root.join("alias");
        std::os::unix::fs::symlink(root.join("settlement"), &alias).unwrap();
        bad["settlement"]["root"] = json!(alias);
        assert!(check(&bad).is_err());
    }

    #[test]
    fn custody_refuses_bind_of_protected_child_at_distinct_stage_path() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(fixture.path()).unwrap();
        let owned = root.join("protected data");
        let backing = owned.join("child");
        fs::create_dir_all(&backing).unwrap();
        let pin = |name: &str| {
            let path = root.join(name);
            fs::create_dir(&path).unwrap();
            let metadata = fs::metadata(&path).unwrap();
            json!({"root": path, "device": metadata.dev(), "inode": metadata.ino()})
        };
        let document = json!({
            "settlement": pin("settlement"), "stage": pin("stage"),
            "integrity_handoff": pin("handoff"), "integrity_archive": pin("decisions"),
        })
        .to_string();
        let stage = root.join("stage");
        let encode = |path: &Path| path.to_str().unwrap().replace(' ', "\\040");
        let base = format!("10 1 0:20 / {} rw - tmpfs tmpfs rw\n", encode(&root));
        let check = |raw: &str, alias_at_stage| {
            check_custody_topology(&document, &[&owned], raw.as_bytes(), |path| {
                Ok(if alias_at_stage && path == stage {
                    11
                } else {
                    10
                })
            })
        };
        // Fixture keeps the stage's observed dev/inode pinned and all paths
        // lexically disjoint, as if it were selected after the bind. Mount ID
        // and mountinfo are measured separately from those pins in production.
        assert!(check(&base, false).is_ok());
        let crossed = format!(
            "{base}11 10 0:20 /protected\\040data/child {} rw - tmpfs tmpfs rw\n",
            encode(&stage)
        );
        assert!(check(&crossed, true).is_err());
        // Also deny the reverse direction: the protected subtree crosses a
        // mount of the selected stage's backing at a protected child.
        let reverse = format!(
            "{base}11 10 0:20 /stage {} rw - tmpfs tmpfs rw\n",
            encode(&backing)
        );
        assert!(check(&reverse, false).is_err());
    }
}
