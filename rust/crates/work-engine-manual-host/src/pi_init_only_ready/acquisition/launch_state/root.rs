//! Descriptor-relative reads on the stock rootful runtime tree.

use super::{RUNC_ROOT, RUNC_ROOT_ALIAS, Result, refuse};
use rustix::fs::{
    AtFlags, Mode, OFlags, ResolveFlags, StatxFlags, openat, openat2, readlinkat, statx,
};
use serde::Serialize;
use std::{fs::File, io, os::unix::fs::MetadataExt};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(in super::super) struct Node {
    pub(super) device: u64,
    pub(super) inode: u64,
    pub(super) mount_id: u64,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) mode: u32,
}

pub(in super::super) fn node(file: &File) -> Result<Node> {
    let m = file.metadata()?;
    let fields = StatxFlags::INO | StatxFlags::MNT_ID;
    let x = statx(file, "", AtFlags::EMPTY_PATH, fields).map_err(io::Error::from)?;
    if x.stx_mask & fields.bits() != fields.bits() || x.stx_mnt_id == 0 || x.stx_ino != m.ino() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no stable mount identity for selected launch input",
        )
        .into());
    }
    Ok(Node {
        device: m.dev(),
        inode: m.ino(),
        mount_id: x.stx_mnt_id,
        uid: m.uid(),
        gid: m.gid(),
        mode: m.mode(),
    })
}

pub(super) fn at(parent: &File, name: &str, flags: OFlags) -> Result<File> {
    openat(
        parent,
        name,
        flags | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|e| io::Error::from(e).into())
}

fn protected(dir: &File, owner: u32) -> Result<()> {
    let m = dir.metadata()?;
    if !m.is_dir() || m.uid() != owner || m.mode() & 0o022 != 0 {
        return refuse("selected launch record has unprotected ancestry");
    }
    Ok(())
}

fn child(parent: &File, name: &str, owner: u32) -> Result<File> {
    let dir = at(parent, name, OFlags::PATH | OFlags::DIRECTORY)?;
    protected(&dir, owner)?;
    Ok(dir)
}

#[derive(Default, Serialize)]
pub(super) struct Lookup {
    alias_link: Option<Node>,
    alias_target_hex: Option<String>,
    pub(super) directory: Option<Node>,
    pub(super) error: Option<String>,
}

fn runtime_root(view: &File, spelling: &str, owner: u32, lookup: &mut Lookup) -> Result<File> {
    protected(view, owner)?;
    let run = match spelling {
        RUNC_ROOT => child(view, "run", owner)?,
        RUNC_ROOT_ALIAS => {
            let var = child(view, "var", owner)?;
            // The stock /var/run symlink is the sole allowed symbolic hop.
            // Pin and read the link itself before resolving; no ambient
            // absolute path or procfs magic link can redirect the lookup.
            let link = at(&var, "run", OFlags::PATH)?;
            let before = node(&link)?;
            lookup.alias_link = Some(before);
            let m = link.metadata()?;
            if !m.file_type().is_symlink() || m.uid() != owner {
                return refuse("non-stock /var/run alias");
            }
            let target = readlinkat(&link, "", Vec::new()).map_err(io::Error::from)?;
            lookup.alias_target_hex = Some(super::hex_bytes(target.as_bytes()));
            if !matches!(target.as_bytes(), b"/run" | b"../run") {
                return refuse("non-stock /var/run target");
            }
            let run = File::from(
                openat2(
                    view,
                    "var/run",
                    OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
                )
                .map_err(io::Error::from)?,
            );
            if node(&child(view, "var", owner)?)? != node(&var)?
                || node(&at(&var, "run", OFlags::PATH)?)? != before
                || node(&child(view, "run", owner)?)? != node(&run)?
            {
                return refuse("stock /var/run alias changed during resolution");
            }
            run
        }
        _ => return refuse("non-stock runtime-root spelling"),
    };
    let docker = child(&run, "docker", owner)?;
    let root = at(&docker, "runtime-runc", OFlags::PATH | OFlags::DIRECTORY)?;
    let observed = node(&root)?;
    lookup.directory = Some(observed);
    if observed.uid != owner || observed.gid != owner || observed.mode & 0o7777 != 0o700 {
        return refuse("stock runtime-root directory is not private to root");
    }
    Ok(root)
}

pub(super) fn stock(view: &File, spelling: &str, lookup: &mut Lookup) -> Result<File> {
    let result = runtime_root(view, spelling, 0, lookup);
    if let Err(error) = &result {
        lookup.error = Some(error.to_string());
    }
    result
}

pub(super) fn state_parent(root: &File, id: &str) -> Result<File> {
    child(&child(root, "moby", 0)?, id, 0)
}

pub(super) fn same_directory(anchor: Node, canonical: Node, observed: Node) -> Result<()> {
    if anchor != canonical || anchor != observed {
        return refuse("stock runtime-root lookup did not join the anchored protected directory");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn stock_spellings_resolve_independently_and_cannot_cross_the_anchor() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path();
        let protect = |p: &std::path::Path| {
            fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
        };
        let make_root = || {
            fs::create_dir_all(p.join("run/docker/runtime-runc")).unwrap();
            for name in ["run", "run/docker", "run/docker/runtime-runc"] {
                protect(&p.join(name));
            }
        };
        protect(p);
        make_root();
        fs::create_dir(p.join("var")).unwrap();
        protect(&p.join("var"));
        symlink("/run", p.join("var/run")).unwrap();
        let view = File::open(p).unwrap();
        let owner = view.metadata().unwrap().uid();
        let lookup = |spelling| runtime_root(&view, spelling, owner, &mut Lookup::default());
        let anchor = lookup(RUNC_ROOT).unwrap();
        let old = node(&anchor).unwrap();
        same_directory(
            old,
            node(&lookup(RUNC_ROOT).unwrap()).unwrap(),
            node(&lookup(RUNC_ROOT_ALIAS).unwrap()).unwrap(),
        )
        .unwrap();
        fs::rename(p.join("run/docker/runtime-runc"), p.join("run/docker/old")).unwrap();
        make_root();
        let current = node(&lookup(RUNC_ROOT_ALIAS).unwrap()).unwrap();
        assert_ne!(current.inode, old.inode);
        assert!(same_directory(old, old, current).is_err());
        assert!(same_directory(old, current, current).is_err());
        assert!(
            same_directory(
                old,
                old,
                Node {
                    mount_id: old.mount_id + 1,
                    ..old
                }
            )
            .is_err()
        );
        fs::set_permissions(
            p.join("run/docker/runtime-runc"),
            fs::Permissions::from_mode(0o770),
        )
        .unwrap();
        assert!(lookup(RUNC_ROOT).is_err());
        assert!(lookup(RUNC_ROOT_ALIAS).is_err());
        fs::remove_file(p.join("var/run")).unwrap();
        symlink("/not-run", p.join("var/run")).unwrap();
        assert!(lookup(RUNC_ROOT_ALIAS).is_err());
        assert!(lookup("/var/run/docker/../docker/runtime-runc").is_err());
    }
}
