//! Seed only the selected public workspace into a fresh keeper-owned backing.
//! The later tool and Gate A must verify the retained backing, not this seed's
//! source path. This module never opens a task file or a runtime socket.
use super::super::resources::{fd_path, is_sha};
use super::super::{ReceiverPrincipal, invalid};
use crate::pi_docker::{Entry, Tree};
use rustix::fs::{self as fsx, Dir, Gid, Mode, OFlags, ResolveFlags, Uid};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

pub(in crate::direct_runc) const BYTES: u64 = 1024 * 1024 * 1024;
pub(in crate::direct_runc) const INODES: u64 = 65_536;
const FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 30_000;
const SEED_SCHEMA: &str = "work-engine.direct-runc-workspace-seed.v1";
const DEPTH: usize = 32;
const OPEN: OFlags = OFlags::CLOEXEC.union(OFlags::NONBLOCK);
const PIN: OFlags = OFlags::CLOEXEC.union(OFlags::PATH);
const NO_LINKS: ResolveFlags = ResolveFlags::NO_SYMLINKS.union(ResolveFlags::NO_MAGICLINKS);
const BELOW: ResolveFlags = NO_LINKS
    .union(ResolveFlags::BENEATH)
    .union(ResolveFlags::NO_XDEV);

/// Binds the staged bytes to the exact Host selection, not a writer-retirement
/// receipt. Volume identity and namespace custody remain with `Staging`.
pub(crate) struct VerifiedSeed {
    root: PathBuf,
    manifest_path: PathBuf,
    manifest_sha256: String,
}

impl VerifiedSeed {
    pub(crate) fn matches(&self, tree: &Tree) -> bool {
        self.root == tree.root
            && self.manifest_path == tree.manifest.path
            && self.manifest_sha256 == tree.manifest.sha256
    }
}

fn valid_name(path: &str) -> bool {
    let mut count = 0;
    path.split('/').all(|part| {
        count += 1;
        count <= DEPTH
            && !part.is_empty()
            && part.len() <= 255
            && !part.contains('\0')
            && !matches!(part, "." | ".." | ".git")
    })
}

fn regular_at(pin: &File, max: u64) -> io::Result<(File, u64)> {
    let meta = pin.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > max {
        return Err(invalid("workspace input is not one bounded regular file"));
    }
    // Reopen this already classified inode via the keeper's own procfd,
    // not the source pathname. In particular, never open a device or FIFO.
    let src = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fd_path(pin))?;
    let observed = src.metadata()?;
    if (
        observed.dev(),
        observed.ino(),
        observed.nlink(),
        observed.len(),
    ) != (meta.dev(), meta.ino(), 1, meta.len())
    {
        return Err(invalid("workspace input changed after classification"));
    }
    Ok((src, observed.len()))
}

fn assign(file: &File, principal: ReceiverPrincipal, mode: Mode) -> io::Result<()> {
    // Only newly created inodes, never a source inode. The caller selects
    // exactly one private regular-file mode or the private directory mode.
    fsx::fchown(
        file,
        Some(Uid::from_raw(principal.uid)),
        Some(Gid::from_raw(principal.gid)),
    )?;
    fsx::fchmod(file, mode)?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
enum GitMode {
    #[serde(rename = "100644")]
    Plain,
    #[serde(rename = "100755")]
    Executable,
}

impl GitMode {
    // Git's regular-file mode records owner execute. Do not apply the
    // settlement scanner's existing any-execute projection to seed input.
    fn from_seed_file(file: &File) -> io::Result<Self> {
        Ok(if file.metadata()?.mode() & Mode::XUSR.bits() == 0 {
            Self::Plain
        } else {
            Self::Executable
        })
    }

    fn of(file: &File) -> io::Result<Self> {
        Ok(if file.metadata()?.mode() & 0o111 == 0 {
            Self::Plain
        } else {
            Self::Executable
        })
    }

    fn owner_executable(self) -> Mode {
        match self {
            Self::Plain => Mode::empty(),
            Self::Executable => Mode::XUSR,
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct SeedMember {
    path: String,
    mode: GitMode,
    sha256: String,
    size: u64,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct SeedManifest {
    schema: String,
    files: Vec<SeedMember>,
}

fn seed_inventory(raw: &[u8]) -> io::Result<BTreeMap<String, CandidateFile>> {
    let manifest: SeedManifest = serde_json::from_slice(raw)?;
    if manifest.schema != SEED_SCHEMA || manifest.files.len() > MAX_FILES {
        return Err(invalid("workspace seed schema or file count differs"));
    }
    let mut expected = BTreeMap::new();
    let mut bytes = 0;
    for SeedMember {
        path,
        mode,
        sha256,
        size,
    } in manifest.files
    {
        if !valid_name(&path) || !is_sha(&sha256) || size > FILE_BYTES || size > BYTES - bytes {
            return Err(invalid("workspace seed path, digest or size bound differs"));
        }
        bytes += size;
        if expected
            .insert(path, CandidateFile { mode, sha256, size })
            .is_some()
        {
            return Err(invalid("duplicate workspace seed path"));
        }
    }
    Ok(expected)
}

struct SeedCopy {
    expected: Projection,
    files: usize,
    entries: u64,
    bytes: u64,
    principal: ReceiverPrincipal,
}

impl SeedCopy {
    fn walk(&mut self, source: &File, destination: &File, prefix: &str) -> io::Result<()> {
        let dirs = Dir::read_from(source)?;
        for entry in dirs {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let utf8 = name.to_str().map_err(invalid)?;
            let relative = format!("{prefix}{utf8}");
            self.entries += 1;
            // One inode is reserved for the tmpfs root. Count directories too,
            // even if a malformed manifest requests no contained files.
            if self.entries >= INODES || !valid_name(&relative) {
                return Err(invalid("workspace path or inode bound exceeded"));
            }
            let leaf: File = fsx::openat2(source, name, PIN, Mode::empty(), BELOW)?.into();
            if leaf.metadata()?.is_dir() {
                let prefix = format!("{relative}/");
                if !self
                    .expected
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|(key, _)| key.starts_with(&prefix))
                {
                    return Err(invalid("workspace directory absent from selected seed"));
                }
                let dir_open = OPEN | OFlags::RDONLY | OFlags::DIRECTORY;
                let child_src = fsx::openat(&leaf, ".", dir_open, Mode::empty())?.into();
                fsx::mkdirat(destination, name, Mode::RWXU)?;
                let child_dst =
                    fsx::openat2(destination, name, dir_open, Mode::empty(), BELOW)?.into();
                self.walk(&child_src, &child_dst, &prefix)?;
                assign(&child_dst, self.principal, Mode::RWXU)?;
                continue;
            }
            let Some(selected) = self.expected.get(&relative) else {
                return Err(invalid("workspace file absent from selected seed"));
            };
            let (source, size) = regular_at(&leaf, (BYTES - self.bytes).min(FILE_BYTES))?;
            if size != selected.size || GitMode::from_seed_file(&source)? != selected.mode {
                return Err(invalid(
                    "workspace input size or Git mode differs from selected seed",
                ));
            }
            let mut destination: File = fsx::openat2(
                destination,
                name,
                OPEN | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
                Mode::RUSR | Mode::WUSR,
                BELOW,
            )?
            .into();
            let mut source = source.take(size + 1);
            let mut sha = Sha256::new();
            let mut buffer = [0; 16 * 1024];
            let mut count = 0;
            loop {
                let n = source.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                count += n as u64;
                if count > size {
                    return Err(invalid("workspace input grew while copying"));
                }
                sha.update(&buffer[..n]);
                destination.write_all(&buffer[..n])?;
            }
            if count != size
                || format!("{:x}", sha.finalize()) != selected.sha256
                || GitMode::from_seed_file(source.get_ref())? != selected.mode
            {
                return Err(invalid(
                    "workspace input bytes or Git mode differ from selected seed",
                ));
            }
            assign(
                &destination,
                self.principal,
                Mode::RUSR | Mode::WUSR | selected.mode.owner_executable(),
            )?;
            self.bytes += size;
            self.files += 1;
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq, serde::Serialize)]
struct CandidateFile {
    // Same normalized Git mode and JSON projection as Cargo Gate A.
    mode: GitMode,
    sha256: String,
    size: u64,
}

type Projection = BTreeMap<String, CandidateFile>;
const DIR_OPEN: OFlags = OPEN.union(OFlags::RDONLY).union(OFlags::DIRECTORY);
pub(in crate::direct_runc) const FROZEN_SOURCE: &str = "workspace-frozen-source";
pub(in crate::direct_runc) const PENDING_SOURCE: &str = ".workspace-source.pending";

struct Scan<'a> {
    entries: u64,
    bytes: u64,
    files: Projection,
    check: &'a dyn Fn() -> io::Result<()>,
    for_git: bool,
}

impl Scan<'_> {
    fn walk(&mut self, dir: &File, copy: Option<&File>, prefix: &str) -> io::Result<()> {
        let count_before = self.files.len();
        for entry in Dir::read_from(dir)? {
            (self.check)()?;
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let path = format!("{prefix}{}", name.to_str().map_err(invalid)?);
            self.entries += 1;
            if self.entries >= INODES || !valid_name(&path) {
                return Err(invalid("settled workspace path or inode bound exceeded"));
            }
            let pin: File = fsx::openat2(dir, name, PIN, Mode::empty(), BELOW)?.into();
            if pin.metadata()?.is_dir() {
                let src = fsx::openat(&pin, ".", DIR_OPEN, Mode::empty())?.into();
                let dst = if let Some(copy) = copy {
                    fsx::mkdirat(copy, name, Mode::RWXU)?;
                    Some(fsx::openat2(copy, name, DIR_OPEN, Mode::empty(), BELOW)?.into())
                } else {
                    None
                };
                self.walk(&src, dst.as_ref(), &format!("{path}/"))?;
                continue;
            }
            if self.files.len() >= MAX_FILES {
                return Err(invalid("settled workspace file count exceeded"));
            }
            let (src, size) = regular_at(&pin, (BYTES - self.bytes).min(FILE_BYTES))?;
            let mode = GitMode::of(&src)?;
            let mut dst: Option<File> = copy
                .map(|dir| {
                    fsx::openat2(
                        dir,
                        name,
                        OPEN | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
                        Mode::RUSR | Mode::WUSR,
                        BELOW,
                    )
                    .map(File::from)
                })
                .transpose()?;
            let mut bytes = 0;
            let mut sha = Sha256::new();
            let mut src = src.take(size + 1);
            let mut buf = [0; 64 * 1024];
            loop {
                (self.check)()?;
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                bytes += n as u64;
                if bytes > size {
                    return Err(invalid("settled workspace file size grew"));
                }
                sha.update(&buf[..n]);
                if let Some(dst) = &mut dst {
                    dst.write_all(&buf[..n])?;
                }
            }
            if bytes != size || GitMode::of(src.get_ref())? != mode {
                return Err(invalid("settled workspace file size or mode changed"));
            }
            if let Some(dst) = dst {
                fsx::fchmod(&dst, Mode::RUSR | mode.owner_executable())?;
                dst.sync_all()?;
            }
            self.bytes += size;
            self.files.insert(
                path,
                CandidateFile {
                    mode,
                    sha256: format!("{:x}", sha.finalize()),
                    size,
                },
            );
        }
        if self.for_git && !prefix.is_empty() && self.files.len() == count_before {
            return Err(invalid(
                "settled candidate has a directory not represented in Git",
            ));
        }
        if let Some(copy) = copy {
            copy.sync_all()?;
        }
        Ok(())
    }
}

fn scan(
    root: &File,
    copy: Option<&File>,
    for_git: bool,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<Projection> {
    check()?;
    let mut scan = Scan {
        entries: 0,
        bytes: 0,
        files: BTreeMap::new(),
        check,
        for_git,
    };
    scan.walk(root, copy, "")?;
    check()?;
    Ok(scan.files)
}

fn byte_inventory(projection: Projection) -> BTreeMap<String, Entry> {
    projection
        .into_iter()
        .map(|(path, file)| {
            (
                path,
                Entry::File {
                    sha256: file.sha256,
                },
            )
        })
        .collect()
}

/// Byte-only Host projection. The caller must own the writer frontier; this
/// retained-FD scan is not an isolation primitive.
pub(in crate::direct_runc) fn settled_inventory(
    root: &File,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<BTreeMap<String, Entry>> {
    Ok(byte_inventory(scan(root, None, false, check)?))
}

#[derive(PartialEq, Eq, Debug)]
pub(in crate::direct_runc) struct CandidateDigests {
    pub(in crate::direct_runc) manifest_sha256: String,
    pub(in crate::direct_runc) projection_sha256: String,
}

fn candidate_digests(projection: Projection) -> io::Result<CandidateDigests> {
    let projection_sha256 = crate::digest(&serde_json::to_vec(&projection)?);
    let manifest_sha256 = workspace_manifest_digest(&byte_inventory(projection))?;
    Ok(CandidateDigests {
        manifest_sha256,
        projection_sha256,
    })
}

pub(in crate::direct_runc) fn inspect_candidate(
    root: &File,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<CandidateDigests> {
    candidate_digests(scan(root, None, true, check)?)
}

/// Preserve only the workspace candidate, not task, Pi state or stream
/// archives. The caller establishes the writer frontier before invoking this
/// and checks it again at the publication cut. An interrupted copy cannot be
/// adopted as a frozen candidate.
pub(in crate::direct_runc) fn retain_candidate(
    root: &File,
    allocation: &File,
    expected: &CandidateDigests,
    check: &dyn Fn() -> io::Result<()>,
    before_publish: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    fsx::mkdirat(allocation, PENDING_SOURCE, Mode::RWXU)?;
    let publish = (|| {
        let copy = fsx::openat2(allocation, PENDING_SOURCE, DIR_OPEN, Mode::empty(), BELOW)?.into();
        let original = scan(root, Some(&copy), true, check)?;
        let checked = scan(&copy, None, true, check)?;
        if original != checked || &candidate_digests(checked)? != expected {
            return Err(invalid("frozen source differs from the settled workspace"));
        }
        before_publish()?;
        check()?;
        fsx::renameat_with(
            allocation,
            PENDING_SOURCE,
            allocation,
            FROZEN_SOURCE,
            fsx::RenameFlags::NOREPLACE,
        )?;
        Ok(())
    })();
    if let Err(error) = publish {
        // This allocation and the just-created candidate member are private;
        // neither the receiver nor any tool holds a path here. Never adopt
        // a pending directory left across an interruption.
        std::fs::remove_dir_all(fd_path(allocation).join(PENDING_SOURCE))?;
        allocation.sync_all()?;
        return Err(error);
    }
    allocation.sync_all()
}

/// Materialize the observer's retained descriptor in the separate, freshly
/// reserved Gate A custody. The checked projection, not either path, is
/// the input identity. A failed copy is never reusable.
pub(crate) fn copy_frozen_for_gate_a(
    root: &File,
    projection: &str,
    attempt_dir: &std::path::Path,
) -> io::Result<()> {
    let owner: File =
        fsx::openat2(fsx::CWD, attempt_dir, DIR_OPEN, Mode::empty(), NO_LINKS)?.into();
    fsx::mkdirat(&owner, "source", Mode::RWXU)?;
    let source: File = fsx::openat2(&owner, "source", DIR_OPEN, Mode::empty(), BELOW)?.into();
    let original = scan(root, Some(&source), true, &|| Ok(()))?;
    let copied = scan(&source, None, true, &|| Ok(()))?;
    if original != copied || candidate_digests(copied)?.projection_sha256 != projection {
        return Err(invalid(
            "Gate A source differs from the observer's retained candidate",
        ));
    }
    owner.sync_all()
}

/// Exact encoding of the Host's durable regular-file projection.
pub(in crate::direct_runc) fn workspace_manifest_digest(
    inventory: &BTreeMap<String, Entry>,
) -> io::Result<String> {
    let mut bytes = serde_json::to_vec_pretty(inventory)?;
    bytes.push(b'\n');
    Ok(crate::digest(&bytes))
}

pub(super) fn stage(
    tree: &Tree,
    destination: &File,
    principal: ReceiverPrincipal,
) -> io::Result<VerifiedSeed> {
    if !tree.root.is_absolute() || !tree.manifest.path.is_absolute() {
        return Err(invalid("workspace uses a relative input"));
    }
    let manifest: File =
        fsx::openat2(fsx::CWD, &tree.manifest.path, PIN, Mode::empty(), NO_LINKS)?.into();
    let (manifest, size) = regular_at(&manifest, crate::MAX_BYTES)?;
    let mut bytes = Vec::new();
    manifest.take(size + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size || crate::digest(&bytes) != tree.manifest.sha256 {
        return Err(invalid("workspace manifest differs from selected seed"));
    }
    // This private one-init input is intentionally incompatible with the
    // legacy byte-only Tree manifest and the settled Host manifest. A Job
    // pins these exact bytes, including both the positive and negative mode.
    let expected = seed_inventory(&bytes)?;
    let source = fsx::openat2(
        fsx::CWD,
        &tree.root,
        OPEN | OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
        NO_LINKS,
    )?
    .into();
    for row in Dir::read_from(destination)? {
        if !matches!(row?.file_name().to_bytes(), b"." | b"..") {
            return Err(invalid("workspace backing not fresh"));
        }
    }
    let mut copy = SeedCopy {
        expected,
        files: 0,
        entries: 0,
        bytes: 0,
        principal,
    };
    copy.walk(&source, destination, "")?;
    if copy.files != copy.expected.len() {
        return Err(invalid("workspace seed is incomplete"));
    }
    Ok(VerifiedSeed {
        root: tree.root.clone(),
        manifest_path: tree.manifest.path.clone(),
        manifest_sha256: tree.manifest.sha256.clone(),
    })
}

#[cfg(test)]
pub(crate) fn write_seed_fixture(root: PathBuf, path: PathBuf) -> Tree {
    let files = scan(&File::open(&root).unwrap(), None, false, &|| Ok(()))
        .unwrap()
        .into_iter()
        .map(|(path, f)| SeedMember {
            path,
            mode: f.mode,
            sha256: f.sha256,
            size: f.size,
        })
        .collect();
    let raw = serde_json::to_vec(&SeedManifest {
        schema: SEED_SCHEMA.into(),
        files,
    })
    .unwrap();
    std::fs::write(&path, &raw).unwrap();
    Tree {
        root,
        manifest: crate::Artifact {
            path,
            sha256: crate::digest(&raw),
        },
    }
}

#[cfg(test)]
pub(crate) fn stage_fixture(
    tree: &Tree,
    destination: &std::path::Path,
) -> io::Result<VerifiedSeed> {
    let e = rustix::process::geteuid();
    let g = rustix::process::getegid();
    stage(
        tree,
        &File::open(destination)?,
        ReceiverPrincipal {
            uid: e.as_raw(),
            gid: g.as_raw(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn fixture() -> (tempfile::TempDir, Tree, PathBuf) {
        let owner = tempfile::tempdir().unwrap();
        let root = owner.path().join("seed");
        let dest = owner.path().join("backing");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), b"selected bytes").unwrap();
        fs::write(root.join("run.sh"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o4755)).unwrap();
        let seed = write_seed_fixture(root, owner.path().join("manifest.json"));
        (owner, seed, dest)
    }

    #[test]
    fn private_workspace_seed_copies_only_bound_bytes_and_git_modes_to_fresh_inodes() {
        let (_owner, seed, dest) = fixture();
        assert!(stage_fixture(&seed, &dest).unwrap().matches(&seed));
        let leaf = dest.join("src/lib.rs");
        assert_eq!(fs::read(&leaf).unwrap(), b"selected bytes");
        assert_ne!(
            fs::metadata(&leaf).unwrap().ino(),
            fs::metadata(seed.root.join("src/lib.rs")).unwrap().ino()
        );
        assert_eq!(fs::metadata(&leaf).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(
            fs::metadata(dest.join("run.sh")).unwrap().mode() & 0o7777,
            0o700
        );
        assert!(stage_fixture(&seed, &dest).is_err());
    }

    #[test]
    fn settled_workspace_projection_matches_host_encoding_and_refuses_live_links() {
        let (_owner, seed, dest) = fixture();
        stage_fixture(&seed, &dest).unwrap();
        let root = File::open(&dest).unwrap();
        let manifest = settled_inventory(&root, &|| Ok(())).unwrap();
        assert_eq!(crate::pi_docker::inventory(&seed.root).unwrap(), manifest);
        let persisted = dest.parent().unwrap().join("host-manifest.json");
        crate::atomic(&persisted, &manifest).unwrap();
        assert_eq!(
            workspace_manifest_digest(&manifest).unwrap(),
            crate::digest(&fs::read(persisted).unwrap())
        );
        assert!(settled_inventory(&root, &|| Err(invalid("deadline"))).is_err());
        fs::hard_link(dest.join("src/lib.rs"), dest.join("alias")).unwrap();
        assert!(settled_inventory(&root, &|| Ok(())).is_err());
        fs::remove_file(dest.join("alias")).unwrap();
        symlink("src/lib.rs", dest.join("alias")).unwrap();
        assert!(settled_inventory(&root, &|| Ok(())).is_err());
    }

    #[test]
    fn frozen_candidate_survives_source_disposal_and_matches_gate_a_projection() {
        use crate::pi_docker::coding::validation::cargo_gate_a::{
            GitObjectStore, inventory_digest,
        };
        let (owner, seed, dest) = fixture();
        stage_fixture(&seed, &dest).unwrap();
        let backing = File::open(&dest).unwrap();
        let allocation = File::open(owner.path()).unwrap();
        let check = || Ok(());
        let sealed = inspect_candidate(&backing, &check).unwrap();
        retain_candidate(&backing, &allocation, &sealed, &check, || Ok(())).unwrap();
        drop(backing);
        fs::remove_dir_all(&dest).unwrap();
        let frozen = owner.path().join(FROZEN_SOURCE);
        let objects = GitObjectStore::create(&owner.path().join("objects.git")).unwrap();
        let git = objects.seal(&frozen).unwrap();
        assert_eq!(git.files["run.sh"].mode, "100755");
        assert_eq!(git.files["src/lib.rs"].mode, "100644");
        assert_eq!(
            inventory_digest(&git.files).unwrap(),
            sealed.projection_sha256
        );
        assert_eq!(
            inspect_candidate(&File::open(&frozen).unwrap(), &check).unwrap(),
            sealed
        );
        assert!(
            retain_candidate(
                &File::open(&frozen).unwrap(),
                &allocation,
                &sealed,
                &check,
                || Ok(())
            )
            .is_err()
        );
        assert!(!owner.path().join(PENDING_SOURCE).exists());
    }

    /// An opt-in test on the exact public seed, not a tmpfs/mount/retirement
    /// qualification. Its work directory must be private and disk-backed.
    #[test]
    #[ignore = "requires the attributed exact A11 public seed and disk scratch"]
    fn exact_a11_public_seed_reaches_gate_a_with_unchanged_tree() {
        use crate::pi_docker::coding::validation::cargo_gate_a::{
            GitObjectStore, inventory_digest,
        };
        let input = PathBuf::from(std::env::var_os("WE_A11_PUBLIC_SEED_DIR").unwrap());
        let owner = tempfile::tempdir_in(&input).unwrap();
        let manifest = input.join("public-seed.json");
        let raw = fs::read(&manifest).unwrap();
        let expected_sha256 = std::env::var("WE_A11_PUBLIC_SEED_SHA256").unwrap();
        assert_eq!(crate::digest(&raw), expected_sha256);
        let seed = Tree {
            root: input.join("public-seed"),
            manifest: crate::Artifact {
                path: manifest,
                sha256: expected_sha256,
            },
        };
        let dest = owner.path().join("backing");
        fs::create_dir(&dest).unwrap();
        assert!(stage_fixture(&seed, &dest).unwrap().matches(&seed));
        let root = File::open(&dest).unwrap();
        let check = || Ok(());
        let settled = inspect_candidate(&root, &check).unwrap();
        retain_candidate(
            &root,
            &File::open(owner.path()).unwrap(),
            &settled,
            &check,
            || Ok(()),
        )
        .unwrap();
        let gate_a = owner.path().join("gate-a");
        fs::create_dir(&gate_a).unwrap();
        let frozen = File::open(owner.path().join(FROZEN_SOURCE)).unwrap();
        copy_frozen_for_gate_a(&frozen, &settled.projection_sha256, &gate_a).unwrap();
        let objects = GitObjectStore::create(&gate_a.join("objects.git")).unwrap();
        let source = objects.seal(&gate_a.join("source")).unwrap();
        assert_eq!(source.tree, "265559b812969313b7bc84211da6192ea9ea22ab");
        assert_eq!(source.files.len(), 27_149);
        assert_eq!(
            source
                .files
                .values()
                .filter(|file| file.mode == "100755")
                .count(),
            41
        );
        let bytes: u64 = source.files.values().map(|file| file.size).sum();
        assert_eq!(bytes, 408_434_425);
        assert_eq!(
            inventory_digest(&source.files).unwrap(),
            settled.projection_sha256
        );
        let host_manifest =
            serde_json::to_vec_pretty(&byte_inventory(scan(&root, None, true, &check).unwrap()))
                .unwrap();
        assert!(host_manifest.len() as u64 + 1 <= crate::MAX_BYTES);
        eprintln!(
            "sealed tree {}, {bytes} logical bytes; exact projection {}; byte-only settlement manifest {} bytes with newline",
            source.tree,
            settled.projection_sha256,
            host_manifest.len() + 1
        );
    }

    #[test]
    fn mode_only_change_or_failed_terminal_cut_never_publishes_candidate() {
        let (owner, seed, dest) = fixture();
        stage_fixture(&seed, &dest).unwrap();
        let backing = File::open(&dest).unwrap();
        let allocation = File::open(owner.path()).unwrap();
        let check = || Ok(());
        let sealed = inspect_candidate(&backing, &check).unwrap();
        fs::set_permissions(dest.join("src/lib.rs"), fs::Permissions::from_mode(0o700)).unwrap();
        let changed = inspect_candidate(&backing, &check).unwrap();
        assert_eq!(changed.manifest_sha256, sealed.manifest_sha256);
        assert_ne!(changed.projection_sha256, sealed.projection_sha256);
        assert!(
            retain_candidate(&backing, &allocation, &sealed, &check, || panic!(
                "crossed seal reached publication"
            ))
            .is_err()
        );
        assert!(
            retain_candidate(&backing, &allocation, &changed, &check, || Err(invalid(
                "writer returned"
            )))
            .is_err()
        );
        assert!(!owner.path().join(FROZEN_SOURCE).exists());
        assert!(!owner.path().join(PENDING_SOURCE).exists());
        fs::create_dir(dest.join("unrepresented")).unwrap();
        assert!(inspect_candidate(&backing, &check).is_err());
    }

    #[test]
    fn private_workspace_seed_git_mode_uses_only_owner_execute() {
        for source_mode in [0o410, 0o401] {
            let (_owner, seed, dest) = fixture();
            fs::set_permissions(seed.root.join("run.sh"), fs::Permissions::from_mode(source_mode))
                .unwrap();
            assert!(stage_fixture(&seed, &dest).is_err());
            assert!(!dest.join("run.sh").exists());

            let (_owner, seed, dest) = fixture();
            fs::set_permissions(
                seed.root.join("src/lib.rs"),
                fs::Permissions::from_mode(source_mode),
            )
            .unwrap();
            stage_fixture(&seed, &dest).unwrap();
            assert_eq!(
                fs::metadata(dest.join("src/lib.rs")).unwrap().mode() & 0o7777,
                0o600
            );
        }
    }

    #[test]
    fn private_workspace_seed_refuses_crossed_missing_and_unlisted_entries() {
        for change in [
            "bytes",
            "missing",
            "extra",
            "special",
            "link",
            "parent-link",
            "hardlink",
            "manifest",
            "byte-only-manifest",
            "duplicate-path",
            "crossed-size",
            "crossed-seed-exec",
            "crossed-seed-plain",
        ] {
            let (owner, mut seed, dest) = fixture();
            let source = seed.root.join("src/lib.rs");
            match change {
                "bytes" => fs::write(source, b"crossed bytes").unwrap(),
                "missing" => fs::remove_file(source).unwrap(),
                "extra" => fs::write(seed.root.join("unlisted"), b"unselected").unwrap(),
                "special" => {
                    fs::remove_file(&source).unwrap();
                    fsx::mknodat(fsx::CWD, source, fsx::FileType::Fifo, Mode::RUSR, 0).unwrap();
                }
                "link" => {
                    fs::remove_file(&source).unwrap();
                    fs::write(owner.path().join("other"), b"selected bytes").unwrap();
                    symlink(owner.path().join("other"), source).unwrap();
                }
                "parent-link" => {
                    fs::rename(seed.root.join("src"), owner.path().join("other")).unwrap();
                    symlink(owner.path().join("other"), seed.root.join("src")).unwrap();
                }
                "hardlink" => fs::hard_link(source, owner.path().join("other")).unwrap(),
                "manifest" => seed.manifest.sha256 = "a".repeat(64),
                "crossed-seed-exec" => {
                    fs::set_permissions(seed.root.join("run.sh"), fs::Permissions::from_mode(0o644))
                        .unwrap()
                }
                "crossed-seed-plain" => {
                    fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap()
                }
                "byte-only-manifest" | "duplicate-path" | "crossed-size" => {
                    let raw = if change == "byte-only-manifest" {
                        serde_json::to_vec(&crate::pi_docker::inventory(&seed.root).unwrap())
                            .unwrap()
                    } else {
                        let mut doc: serde_json::Value =
                            serde_json::from_slice(&fs::read(&seed.manifest.path).unwrap())
                                .unwrap();
                        if change == "duplicate-path" {
                            let entry = doc["files"][0].clone();
                            doc["files"].as_array_mut().unwrap().push(entry);
                        } else {
                            doc["files"][0]["size"] = 1.into();
                        }
                        serde_json::to_vec(&doc).unwrap()
                    };
                    fs::write(&seed.manifest.path, &raw).unwrap();
                    seed.manifest.sha256 = crate::digest(&raw);
                }
                _ => unreachable!(),
            }
            assert!(stage_fixture(&seed, &dest).is_err(), "{change}");
        }
    }
}
