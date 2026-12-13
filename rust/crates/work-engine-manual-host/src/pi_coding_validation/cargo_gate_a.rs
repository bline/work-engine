//! Controlled Cargo Gate A: one owner-pinned, locked/offline Cargo execution on a sealed,
//! read-only source tree with separate build output. The result is checked here, by the Host,
//! from the pinned runner's own terminal observation; a builder-authored report or workspace
//! file is never an input. Sealing is tree-first: the Git tree and exact path/mode/byte
//! inventory are fixed before execution and must be unchanged after it.
//!
//! The Linux runner is not selected by default. The legacy `rustc --test` validator
//! in the parent module is a different gate and is not relabelled by this one.
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Error, Result, digest, refuse};

pub const SCHEMA: &str = "work-engine.controlled-cargo-gate-a.v2";
const MAX_FILES: usize = 65_536;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
const GIT: &str = "/usr/bin/git";

pub use slice_campaign_identity::ControlledAttemptKey as AttemptPins;

#[cfg(target_os = "linux")]
#[path = "cargo_gate_a/linux.rs"]
mod linux;
#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub use linux::{hosted_gate_b_effect_entry, run_hosted_and_archive};
#[cfg(target_os = "linux")]
pub use linux::{LinuxCargoRunner, run_linux_and_archive};

/// Owner-pinned Cargo execution policy, selected independently of the builder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CargoPolicy {
    /// Exact argv; no shell. Must be `cargo` with `--locked` and `--offline`.
    pub argv: Vec<String>,
    /// Complete environment; nothing is inherited. `CARGO_TARGET_DIR` is plan-owned.
    pub env: BTreeMap<String, String>,
    pub toolchain_sha256: String,
    /// Identity of the independent Host runner (image/executable); the observation must match.
    pub runner_sha256: String,
    pub lockfile_path: String,
    pub lockfile_sha256: String,
    pub timeout_seconds: u64,
}

impl CargoPolicy {
    pub fn validate(&self) -> Result<()> {
        let flag = |name: &str| self.argv.iter().any(|a| a == name);
        if self.argv.first().map(String::as_str) != Some("cargo")
            || !flag("--locked")
            || !flag("--offline")
            || self.argv.iter().any(|a| {
                a.starts_with('+') || a.starts_with("--target-dir") || a.starts_with("--config")
            })
        {
            return refuse("Cargo policy is not an exact locked/offline cargo command");
        }
        if self.env.contains_key("CARGO_TARGET_DIR")
            || self.env.keys().any(|k| k.is_empty() || k.contains('='))
        {
            return refuse("Cargo policy environment is invalid or claims the build output");
        }
        for value in [
            &self.toolchain_sha256,
            &self.runner_sha256,
            &self.lockfile_sha256,
        ] {
            sha256_hex(value)?;
        }
        relative_path(&self.lockfile_path)?;
        if self.timeout_seconds == 0 {
            return refuse("Cargo policy timeout absent");
        }
        Ok(())
    }
    pub fn digest(&self) -> Result<String> {
        Ok(digest(&serde_json::to_vec(&serde_json::to_value(self)?)?))
    }
}

/// One sealed regular file. `mode` is the Git file mode, `blob` its Git object id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedFile {
    pub mode: String,
    pub blob: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedSource {
    pub tree: String,
    pub files: BTreeMap<String, SealedFile>,
}

/// Digest of the path/mode/byte projection, comparable before and after execution without Git.
pub fn inventory_digest(files: &BTreeMap<String, SealedFile>) -> Result<String> {
    let projection: BTreeMap<_, _> = files
        .iter()
        .map(|(path, f)| {
            (
                path.clone(),
                json!({"mode": f.mode, "sha256": f.sha256, "size": f.size}),
            )
        })
        .collect();
    Ok(digest(&serde_json::to_vec(&projection)?))
}

fn sha256_hex(value: &str) -> Result<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return refuse("expected lowercase SHA-256");
    }
    Ok(())
}
fn full_oid(value: &str) -> Result<()> {
    if ![40, 64].contains(&value.len())
        || !value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return refuse("expected full lowercase Git object id");
    }
    Ok(())
}
fn relative_path(path: &str) -> Result<()> {
    let p = Path::new(path);
    if path.is_empty()
        || path.contains('\0')
        || !p.components().all(|c| matches!(c, Component::Normal(_)))
        || path.split('/').any(|c| c.is_empty() || c == ".git")
    {
        return refuse("sealed path is not a normal relative path");
    }
    Ok(())
}

/// Path → (Git mode, sha256, size, bytes) of one sealed source read.
type Inventory = BTreeMap<String, (String, String, u64, Vec<u8>)>;

/// Reads every regular file under `root`. Links, special files, empty directories
/// and Git administrative paths are not representable in the sealed tree and are refused.
fn read_inventory(root: &Path) -> Result<Inventory> {
    let mut out = BTreeMap::new();
    let mut total = 0_u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut empty = true;
        for item in fs::read_dir(&dir)? {
            empty = false;
            let path = item?.path();
            let name = path
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(|| Error::Refused("sealed path is not UTF-8 under root".into()))?
                .to_owned();
            relative_path(&name)?;
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
                if meta.len() > MAX_FILE_BYTES || total > MAX_TOTAL_BYTES || out.len() >= MAX_FILES
                {
                    return refuse("sealed source exceeds bound");
                }
                let bytes = fs::read(&path)?;
                if bytes.len() as u64 != meta.len() {
                    return refuse("sealed file changed while reading");
                }
                let mode = if meta.permissions().mode() & 0o111 != 0 {
                    "100755"
                } else {
                    "100644"
                };
                out.insert(name, (mode.into(), digest(&bytes), meta.len(), bytes));
            } else {
                return refuse("sealed source has a link or special file");
            }
        }
        if empty && dir != root {
            return refuse("sealed source has an empty directory");
        }
    }
    Ok(out)
}

/// A Host-private bare object store for the sealed tree and its accepted baseline.
#[derive(Clone, Debug)]
pub struct GitObjectStore {
    git_dir: PathBuf,
}

impl GitObjectStore {
    /// Creates a new store at an absent path; an existing directory is not adopted.
    pub fn create(git_dir: &Path) -> Result<Self> {
        Self::create_with_format(git_dir, "sha1")
    }

    fn create_with_format(git_dir: &Path, format: &str) -> Result<Self> {
        // Reserve the directory atomically. Never adopt a replacement or any
        // Git configuration/objects supplied by the Builder.
        fs::DirBuilder::new().mode(0o700).create(git_dir)?;
        let store = Self {
            git_dir: git_dir.to_path_buf(),
        };
        let status = git_command()
            .args([
                "init",
                "--bare",
                "-q",
                "--template=",
                "--object-format",
                format,
            ])
            .arg(git_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            return refuse("Gate A object store creation failed");
        }
        Ok(store)
    }
    /// Initialize the per-attempt store from the accepted-baseline keeper's
    /// retained bundle. Import the exact measured bytes, not a mutable worktree,
    /// local config, ref or alternate. An incomplete store is not adopted.
    pub fn create_from_baseline_bundle(
        git_dir: &Path,
        attempt: &AttemptPins,
        bundle: &fs::File,
        bundle_sha256: &str,
    ) -> Result<Self> {
        attempt
            .validate()
            .map_err(|e| Error::Refused(e.to_string()))?;
        let bytes = Self::bundle_bytes(bundle, bundle_sha256)?;
        let format = if attempt.baseline.accepted_commit.len() == 40 {
            "sha1"
        } else {
            "sha256"
        };
        let store = Self::create_with_format(git_dir, format)?;
        store.run(&["bundle", "unbundle", "-"], None, &bytes)?;
        let commit = &attempt.baseline.accepted_commit;
        if store.run(&["cat-file", "-t", commit], None, b"")? != b"commit\n"
            || store.oid(
                &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
                None,
                b"",
            )? != attempt.baseline.accepted_tree
        {
            return refuse("imported baseline commit/tree differs from the admitted pair");
        }
        Ok(store)
    }

    fn bundle_bytes(bundle: &fs::File, expected_sha256: &str) -> Result<Vec<u8>> {
        use std::os::unix::fs::FileExt;

        const MAX_BUNDLE: u64 = 64 * 1024 * 1024;
        sha256_hex(expected_sha256)?;
        let meta = bundle.metadata()?;
        if !meta.is_file() || !(1..=MAX_BUNDLE).contains(&meta.len()) {
            return refuse("Gate A bundle is not a bounded retained regular file");
        }
        let mut bytes = vec![0; meta.len() as usize];
        bundle.read_exact_at(&mut bytes, 0)?;
        if bundle.metadata()?.len() != meta.len() || digest(&bytes) != expected_sha256 {
            return refuse("Gate A bundle does not match its protected pin");
        }
        Ok(bytes)
    }

    /// Import objects from the independently frozen source, not files or refs
    /// from the Builder's mutable checkout. This commit/bundle is a transport
    /// for the pinned tree, not the later canonical export.
    #[cfg(target_os = "linux")]
    fn materialize_frozen_tree(
        &self,
        bundle: &fs::File,
        bundle_sha256: &str,
        tree: &str,
        destination: &Path,
    ) -> Result<()> {
        full_oid(tree)?;
        self.run(
            &["bundle", "unbundle", "-"],
            None,
            &Self::bundle_bytes(bundle, bundle_sha256)?,
        )?;
        if self.run(&["cat-file", "-t", tree], None, b"")? != b"tree\n" {
            return refuse("Gate A frozen source pin is not a tree");
        }
        let entries = self.run_bounded(
            &["ls-tree", "-rz", "--full-tree", tree],
            None,
            b"",
            16 * 1024 * 1024,
        )?;
        fs::DirBuilder::new().mode(0o700).create(destination)?;
        let mut total = 0;
        let mut last_paths = BTreeMap::new();
        for entry in entries
            .strip_suffix(b"\0")
            .unwrap_or(&entries)
            .split(|b| *b == 0)
        {
            let entry = std::str::from_utf8(entry)
                .map_err(|_| Error::Refused("non-UTF-8 frozen tree entry".into()))?;
            let (header, path) = entry
                .split_once('\t')
                .ok_or_else(|| Error::Refused("malformed frozen tree entry".into()))?;
            relative_path(path)?;
            let mut fields = header.split(' ');
            let (mode, blob) = match (fields.next(), fields.next(), fields.next(), fields.next()) {
                (Some("100644"), Some("blob"), Some(blob), None) => (0o600, blob),
                (Some("100755"), Some("blob"), Some(blob), None) => (0o700, blob),
                _ => return refuse("Gate A frozen tree contains an unsupported object"),
            };
            full_oid(blob)?;
            if last_paths.len() >= MAX_FILES || last_paths.insert(path, ()).is_some() {
                return refuse("duplicate or unbounded Gate A frozen path inventory");
            }
            let bytes = self.run_bounded(&["cat-file", "blob", blob], None, b"", MAX_FILE_BYTES)?;
            total += bytes.len() as u64;
            if total > MAX_TOTAL_BYTES {
                return refuse("Gate A frozen source exceeds byte bound");
            }
            let file = destination.join(path);
            use std::os::unix::fs::OpenOptionsExt;
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(file.parent().unwrap())?;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(file)?
                .write_all(&bytes)?;
        }
        Ok(())
    }

    fn run(&self, args: &[&str], index: Option<&Path>, input: &[u8]) -> Result<Vec<u8>> {
        self.run_bounded(args, index, input, 4096)
    }

    fn run_bounded(
        &self,
        args: &[&str],
        index: Option<&Path>,
        input: &[u8],
        cap: u64,
    ) -> Result<Vec<u8>> {
        let mut command = git_command();
        command.arg("--git-dir").arg(&self.git_dir).args(args);
        if let Some(index) = index {
            command.env("GIT_INDEX_FILE", index);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or_else(|| Error::Refused("git stdin unavailable".into()))?
            .write_all(input)?;
        let mut bytes = Vec::new();
        let read = child
            .stdout
            .take()
            .ok_or_else(|| Error::Refused("git stdout unavailable".into()))?
            .take(cap + 1)
            .read_to_end(&mut bytes);
        let status = child.wait()?;
        read?;
        if !status.success() || bytes.len() as u64 > cap {
            return refuse(format!("bounded Gate A git {args:?} failed"));
        }
        Ok(bytes)
    }
    fn oid(&self, args: &[&str], index: Option<&Path>, input: &[u8]) -> Result<String> {
        let out = String::from_utf8(self.run(args, index, input)?)
            .map_err(|_| Error::Refused("git object id is not UTF-8".into()))?;
        let oid = out.strip_suffix('\n').unwrap_or(&out).to_owned();
        full_oid(&oid)?;
        Ok(oid)
    }
    #[cfg(not(target_os = "linux"))]
    fn blobs_for_index(&self, inventory: Inventory) -> Result<(BTreeMap<String, SealedFile>, Vec<u8>)> {
        let mut files = BTreeMap::new();
        let mut index_info = Vec::new();
        let mut written = std::collections::HashMap::<Vec<u8>, String>::new();
        for (path, (mode, sha256, size, bytes)) in inventory {
            let blob = match written.entry(bytes) {
                std::collections::hash_map::Entry::Occupied(slot) => {
                    slot.get().clone()
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    let oid = self.oid(
                        &["hash-object", "-w", "--no-filters", "--stdin"],
                        None,
                        slot.key(),
                    )?;
                    slot.insert(oid.clone());
                    oid
                }
            };
            index_info.extend(format!("{mode} {blob}\t{path}\0").as_bytes());
            files.insert(
                path,
                SealedFile {
                    mode,
                    blob,
                    sha256,
                    size,
                },
            );
        }
        drop(written);
        Ok((files, index_info))
    }

    /// Seals `root`: exact inventory plus the Git tree that represents it.
    pub fn seal(&self, root: &Path) -> Result<SealedSource> {
        let inventory = read_inventory(root)?;
        let (files, index_info) = self.blobs_for_index(inventory)?;
        let index = self.git_dir.join("gate-a-seal.index");
        let _ = fs::remove_file(&index);
        self.run(
            &["update-index", "-z", "--index-info"],
            Some(&index),
            &index_info,
        )?;
        let tree = self.oid(&["write-tree"], Some(&index), b"")?;
        fs::remove_file(&index)?;
        Ok(SealedSource { tree, files })
    }
}

#[cfg(target_os = "linux")]
impl GitObjectStore {
    const GROUP_FILES: usize = 32;
    const GROUP_BYTES: usize = 8 * 1024 * 1024;

    /// A data-only snapshot. Never pass an FD for an original source file to Git.
    fn captured_fd(data: &[u8]) -> Result<fs::File> {
        use std::io::{Seek, SeekFrom};
        use std::os::fd::FromRawFd;

        let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING | libc::MFD_NOEXEC_SEAL;
        // SAFETY: the name is a static NUL-terminated string.
        let fd = unsafe { libc::memfd_create(c"a11h-public-blob".as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: memfd_create returned a new owned descriptor.
        let mut file = unsafe { fs::File::from_raw_fd(fd) };
        if fd < 3 {
            return refuse("expected open standard streams");
        }
        file.set_permissions(fs::Permissions::from_mode(0o400))?;
        file.write_all(data)?;
        file.seek(SeekFrom::Start(0))?;
        let seals =
            libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
        // SAFETY: fd stays owned by file; F_ADD_SEALS takes an integer mask.
        if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: F_GET_SEALS needs only the still-live descriptor and command.
        let actual = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
        if actual < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let required = seals | libc::F_SEAL_EXEC;
        let meta = file.metadata()?;
        if actual & required != required
            || meta.permissions().mode() & 0o7777 != 0o400
            || !meta.is_file()
            || meta.len() != data.len() as u64
        {
            return refuse("captured blob is not sealed data");
        }
        Ok(file)
    }

    fn group_reply(raw: &[u8], n: usize) -> Result<Vec<String>> {
        if !(1..=Self::GROUP_FILES).contains(&n) || raw.len() > n * 65 {
            return refuse("bad blob reply bound");
        }
        let text = std::str::from_utf8(raw)
            .map_err(|_| Error::Refused("bad blob reply encoding".into()))?;
        let body = text
            .strip_suffix('\n')
            .ok_or_else(|| Error::Refused("unterminated blob reply".into()))?;
        let ids: Vec<_> = body.split('\n').map(str::to_owned).collect();
        if ids.len() != n {
            return refuse("wrong blob reply count");
        }
        for oid in &ids {
            full_oid(oid)?;
            if oid.len() != ids[0].len() {
                return refuse("mixed Git object formats");
            }
        }
        Ok(ids)
    }

    fn write_group(&self, group: &[&[u8]]) -> Result<Vec<String>> {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;

        if !(1..=Self::GROUP_FILES).contains(&group.len())
            || group
                .iter()
                .try_fold(0usize, |n, b| n.checked_add(b.len()))
                .is_none_or(|n| n > Self::GROUP_BYTES)
        {
            return refuse("blob group outside bounds");
        }
        let files: Vec<_> = group
            .iter()
            .map(|b| Self::captured_fd(b))
            .collect::<Result<_>>()?;
        let fds: Vec<_> = files.iter().map(AsRawFd::as_raw_fd).collect();
        let mut cmd = git_command();
        cmd.arg("--git-dir")
            .arg(&self.git_dir)
            .args(["hash-object", "-w", "--no-filters", "--"]);
        for fd in &fds {
            cmd.arg(format!("/proc/self/fd/{fd}"));
        }
        // SAFETY: no allocation or parent flag changes after fork. Use only fcntl
        // on inherited copies held live through spawn. Timeout and Git need them.
        unsafe {
            cmd.pre_exec(move || {
                for &fd in &fds {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        drop(files);
        let mut bytes = Vec::new();
        let cap = (65 * group.len()) as u64;
        // Close stdout even on a short/error/oversize read, then reap before returning.
        let read = match child.stdout.take() {
            Some(out) => out.take(cap + 1).read_to_end(&mut bytes),
            None => Err(std::io::Error::other("Git stdout unavailable")),
        };
        let status = child.wait()?;
        read?;
        if !status.success() {
            return refuse("batched durable Git write failed");
        }
        Self::group_reply(&bytes, group.len())
    }

    fn blobs_for_index(
        &self,
        inventory: Inventory,
    ) -> Result<(BTreeMap<String, SealedFile>, Vec<u8>)> {
        let mut slots = std::collections::HashMap::<Vec<u8>, usize>::new();
        let mut rows = Vec::with_capacity(inventory.len());
        // Ownership of each distinct captured Vec moves into the exact-byte map.
        for (path, (mode, sha256, size, bytes)) in inventory {
            let next = slots.len();
            let slot = *slots.entry(bytes).or_insert(next);
            rows.push((path, mode, sha256, size, slot));
        }
        let mut unique = vec![&[][..]; slots.len()];
        for (bytes, &slot) in &slots {
            unique[slot] = bytes.as_slice();
        }
        let mut ids = Vec::with_capacity(unique.len());
        let mut i = 0;
        while i < unique.len() {
            if unique[i].len() > Self::GROUP_BYTES {
                ids.push(self.oid(
                    &["hash-object", "-w", "--no-filters", "--stdin"],
                    None,
                    unique[i],
                )?);
                i += 1;
            } else {
                let start = i;
                let mut bytes = 0;
                while i < unique.len()
                    && i - start < Self::GROUP_FILES
                    && unique[i].len() <= Self::GROUP_BYTES - bytes
                {
                    bytes += unique[i].len();
                    i += 1;
                }
                ids.extend(self.write_group(&unique[start..i])?);
            }
        }
        drop(unique);
        if ids.len() != slots.len() {
            return refuse("incomplete set of successful blob writes");
        }
        drop(slots);
        let mut files = BTreeMap::new();
        let mut index_info = Vec::new();
        for (path, mode, sha256, size, slot) in rows {
            let blob = ids[slot].clone();
            index_info.extend(format!("{mode} {blob}\t{path}\0").as_bytes());
            files.insert(
                path,
                SealedFile {
                    mode,
                    blob,
                    sha256,
                    size,
                },
            );
        }
        Ok((files, index_info))
    }
}

fn git_command() -> Command {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new("/usr/bin/timeout");
    // SAFETY: only the async-signal-safe process umask call runs after fork.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o077);
            Ok(())
        });
    }
    command
        .args(["--kill-after=1s", "30s", GIT])
        .args(["-c", "core.fsync=committed", "-c", "core.fsyncMethod=fsync"])
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0");
    command
}

/// Deterministic plan: attempt and policy pins, the sealed tree, and the exact mounts.
#[derive(Debug)]
pub struct CargoGateAPlan {
    attempt: AttemptPins,
    policy: CargoPolicy,
    policy_sha256: String,
    sealed: SealedSource,
    source_root: PathBuf,
    build_output: PathBuf,
}

impl CargoGateAPlan {
    /// `source_root` is the frozen source after every model writer is excluded; `build_output`
    /// is a separate, empty directory outside it.
    pub fn new(
        attempt: AttemptPins,
        policy: CargoPolicy,
        source_root: &Path,
        build_output: &Path,
        store: &GitObjectStore,
    ) -> Result<Self> {
        policy.validate()?;
        attempt
            .validate()
            .map_err(|e| Error::Refused(e.to_string()))?;
        let source_root = fs::canonicalize(source_root)?;
        let build_output = fs::canonicalize(build_output)?;
        if source_root.starts_with(&build_output) || build_output.starts_with(&source_root) {
            return refuse("build output is not separate from the sealed source");
        }
        if fs::read_dir(&build_output)?.next().is_some() {
            return refuse("build output is not empty");
        }
        let sealed = store.seal(&source_root)?;
        if sealed
            .files
            .get(&policy.lockfile_path)
            .is_none_or(|f| f.sha256 != policy.lockfile_sha256)
        {
            return refuse("sealed Cargo.lock differs from the pinned policy");
        }
        let policy_sha256 = policy.digest()?;
        Ok(Self {
            attempt,
            policy,
            policy_sha256,
            sealed,
            source_root,
            build_output,
        })
    }
    pub fn attempt(&self) -> &AttemptPins {
        &self.attempt
    }
    pub fn policy(&self) -> &CargoPolicy {
        &self.policy
    }
    pub fn sealed(&self) -> &SealedSource {
        &self.sealed
    }
    pub fn source_root(&self) -> &Path {
        &self.source_root
    }
    pub fn build_output(&self) -> &Path {
        &self.build_output
    }
    /// The complete environment the runner must use.
    pub fn env(&self) -> BTreeMap<String, String> {
        let mut env = self.policy.env.clone();
        env.insert(
            "CARGO_TARGET_DIR".into(),
            self.build_output.to_string_lossy().into_owned(),
        );
        env
    }
}

/// The runner's own terminal observation. Anything but `Exited { code: 0 }` is not success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Terminal {
    Exited { code: i32 },
    Signaled { signal: i32 },
    TimedOut,
    Unknown { reason: String },
}

/// What the independent runner itself observed for its single execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunObservation {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub source_root: PathBuf,
    pub source_read_only: bool,
    pub build_output: PathBuf,
    pub terminal: Terminal,
    pub stdout_sha256: String,
    pub stderr_sha256: String,
}

/// Executable seam for the Host-owned runner (no model credentials or write access, no network,
/// read-only source mount). The selected runtime must enforce those restrictions.
pub trait CargoGateRunner {
    /// Identity of the runner; must equal the policy's `runner_sha256`.
    fn identity(&self) -> String;
    /// Executes the plan's exact command once. Never retried by the caller.
    fn run_once(&mut self, plan: &CargoGateAPlan) -> RunObservation;
}

/// Checked Gate A evidence: the exact record bytes the Host keeps in its own custody and their
/// digest, which is the Gate A identity a later export may embed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedGateA {
    record: Vec<u8>,
    digest: String,
    tree: String,
}

impl CheckedGateA {
    pub fn record(&self) -> &[u8] {
        &self.record
    }
    pub fn digest(&self) -> &str {
        &self.digest
    }
    pub fn tree(&self) -> &str {
        &self.tree
    }
}

fn projection(inventory: &Inventory) -> BTreeMap<String, (String, String, u64)> {
    inventory
        .iter()
        .map(|(p, (m, s, n, _))| (p.clone(), (m.clone(), s.clone(), *n)))
        .collect()
}
fn sealed_projection(sealed: &SealedSource) -> BTreeMap<String, (String, String, u64)> {
    sealed
        .files
        .iter()
        .map(|(p, f)| (p.clone(), (f.mode.clone(), f.sha256.clone(), f.size)))
        .collect()
}

/// Runs the plan once through the pinned runner and checks the result. The plan is consumed:
/// failure or uncertainty leaves no retry and no checked evidence.
pub fn run_and_check(
    plan: CargoGateAPlan,
    runner: &mut dyn CargoGateRunner,
) -> Result<CheckedGateA> {
    if runner.identity() != plan.policy.runner_sha256 {
        return refuse("runner is not the independently pinned Gate A runner");
    }
    let sealed = sealed_projection(&plan.sealed);
    if projection(&read_inventory(&plan.source_root)?) != sealed {
        return refuse("source differs from the sealed tree before execution");
    }
    if fs::read_dir(&plan.build_output)?.next().is_some() {
        return refuse("build output is not empty before execution");
    }
    let observed = runner.run_once(&plan);
    let after = read_inventory(&plan.source_root)
        .map(|inventory| projection(&inventory))
        .map_err(|e| Error::Refused(format!("source after execution unreadable: {e}")))?;
    if after != sealed {
        return refuse("source changed during execution");
    }
    if observed.argv != plan.policy.argv
        || observed.env != plan.env()
        || observed.source_root != plan.source_root
        || !observed.source_read_only
        || observed.build_output != plan.build_output
        || sha256_hex(&observed.stdout_sha256).is_err()
        || sha256_hex(&observed.stderr_sha256).is_err()
    {
        return refuse("runner observation differs from the sealed plan");
    }
    match &observed.terminal {
        Terminal::Exited { code: 0 } => {}
        Terminal::Exited { .. } | Terminal::Signaled { .. } => {
            return refuse("Cargo Gate A failed");
        }
        Terminal::TimedOut | Terminal::Unknown { .. } => {
            return refuse("Cargo Gate A outcome unknown; no retry");
        }
    }
    let inventory_sha256 = inventory_digest(&plan.sealed.files)?;
    let record = json!({
        "schema": SCHEMA,
        "attempt": plan.attempt,
        "policy": plan.policy,
        "policy_sha256": plan.policy_sha256,
        "sealed": {"tree": plan.sealed.tree, "files": plan.sealed.files},
        "source_before_after": {"before_sha256": inventory_sha256, "after_sha256": inventory_sha256},
        "execution": {
            "runner_sha256": runner.identity(),
            "argv": observed.argv,
            "env": observed.env,
            "source_root": plan.source_root.to_string_lossy(),
            "source_read_only": true,
            "build_output": plan.build_output.to_string_lossy(),
            "terminal": {"kind": "exited", "code": 0},
            "stdout_sha256": observed.stdout_sha256,
            "stderr_sha256": observed.stderr_sha256,
        },
        "outcome": "passed",
    });
    let record: Vec<u8> = serde_json::to_vec(&record)?;
    Ok(CheckedGateA {
        digest: digest(&record),
        record,
        tree: plan.sealed.tree.clone(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::Value;

    pub(crate) const RUNNER: &str =
        "1111111111111111111111111111111111111111111111111111111111111111";

    pub(crate) fn attempt(baseline_commit: &str, baseline_tree: &str) -> AttemptPins {
        AttemptPins {
            root_id: "controlled-root".into(),
            identity: slice_campaign_identity::CampaignIdentity {
                run_id: "controlled-run".into(),
                slice_number: 1,
                attempt_id: "campaign-attempt".into(),
                plan_version: "controlled-plan".into(),
            },
            revision: slice_campaign_identity::CampaignRevision::new("b".repeat(64)).unwrap(),
            objective_sha256: "c".repeat(64),
            baseline: slice_campaign_identity::Baseline {
                accepted_commit: baseline_commit.into(),
                accepted_tree: baseline_tree.into(),
                inter_slice_commit: baseline_commit.into(),
            },
            approval_id: "controlled-approval".into(),
            approval_sha256: "1".repeat(64),
            attempt_id: "2".repeat(64),
            operation_id: "3".repeat(64),
            server_job_sha256: "d".repeat(64),
            host_selection_sha256: "e".repeat(64),
            task_sha256: "f".repeat(64),
            task_byte_bound: 4096,
            expires_at_unix_ms: 2_000_000_000_000,
        }
    }
    pub(crate) fn policy(lock: &[u8]) -> CargoPolicy {
        CargoPolicy {
            argv: ["cargo", "test", "--locked", "--offline", "--workspace"]
                .map(String::from)
                .to_vec(),
            env: BTreeMap::from([("PATH".into(), "/usr/local/cargo/bin:/usr/bin".into())]),
            toolchain_sha256: "2".repeat(64),
            runner_sha256: RUNNER.into(),
            lockfile_path: "Cargo.lock".into(),
            lockfile_sha256: digest(lock),
            timeout_seconds: 600,
        }
    }

    pub(crate) type During = Box<dyn Fn(&Path)>;
    pub(crate) type Mutation = Box<dyn Fn(&mut RunObservation)>;

    /// Inert runner: records calls and returns a scripted observation; it executes nothing.
    pub(crate) struct InertRunner {
        pub identity: String,
        pub terminal: Terminal,
        pub calls: usize,
        pub during: Option<During>,
        pub mutate: Option<Mutation>,
    }
    impl InertRunner {
        pub(crate) fn passing() -> Self {
            Self {
                identity: RUNNER.into(),
                terminal: Terminal::Exited { code: 0 },
                calls: 0,
                during: None,
                mutate: None,
            }
        }
    }
    impl CargoGateRunner for InertRunner {
        fn identity(&self) -> String {
            self.identity.clone()
        }
        fn run_once(&mut self, plan: &CargoGateAPlan) -> RunObservation {
            self.calls += 1;
            if let Some(during) = &self.during {
                during(plan.source_root());
            }
            let mut observed = RunObservation {
                argv: plan.policy().argv.clone(),
                env: plan.env(),
                source_root: plan.source_root().into(),
                source_read_only: true,
                build_output: plan.build_output().into(),
                terminal: self.terminal.clone(),
                stdout_sha256: digest(b"inert stdout"),
                stderr_sha256: digest(b""),
            };
            if let Some(mutate) = &self.mutate {
                mutate(&mut observed);
            }
            observed
        }
    }

    pub(crate) struct Fixture {
        pub dir: tempfile::TempDir,
        pub store: GitObjectStore,
        pub source: PathBuf,
        pub build: PathBuf,
    }
    pub(crate) const LOCK: &[u8] = b"# locked\nversion = 4\n";
    pub(crate) fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let build = dir.path().join("build");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::create_dir(&build).unwrap();
        fs::write(source.join("Cargo.lock"), LOCK).unwrap();
        fs::write(source.join("Cargo.toml"), b"[package]\nname = \"x\"\n").unwrap();
        fs::write(source.join("src/lib.rs"), b"pub fn task() {}\n").unwrap();
        fs::write(source.join("run.sh"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(source.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        let store = GitObjectStore::create(&dir.path().join("objects.git")).unwrap();
        Fixture {
            dir,
            store,
            source,
            build,
        }
    }
    pub(crate) fn plan(f: &Fixture) -> Result<CargoGateAPlan> {
        CargoGateAPlan::new(
            attempt(&"3".repeat(40), &"4".repeat(40)),
            policy(LOCK),
            &f.source,
            &f.build,
            &f.store,
        )
    }

    #[test]
    fn known_success_on_unchanged_sealed_tree_yields_one_checked_record() {
        let f = fixture();
        let plan = plan(&f).unwrap();
        let tree = plan.sealed().tree.clone();
        assert_eq!(plan.sealed().files["run.sh"].mode, "100755");
        assert_eq!(plan.sealed().files["src/lib.rs"].mode, "100644");
        let mut runner = InertRunner::passing();
        let checked = run_and_check(plan, &mut runner).unwrap();
        assert_eq!(runner.calls, 1);
        assert_eq!(checked.tree(), tree);
        assert_eq!(checked.digest(), digest(checked.record()));
        let record: Value = serde_json::from_slice(checked.record()).unwrap();
        assert_eq!(record["schema"], SCHEMA);
        assert_eq!(record["outcome"], "passed");
        assert_eq!(record["sealed"]["tree"], tree);
        assert_eq!(
            record["execution"]["terminal"],
            json!({"kind":"exited","code":0})
        );
        assert_eq!(
            record["execution"]["env"]["CARGO_TARGET_DIR"],
            f.build.canonicalize().unwrap().to_string_lossy().as_ref()
        );
        // Sealing is deterministic: the same bytes and modes give the same tree.
        let again = GitObjectStore::create(&f.dir.path().join("again.git")).unwrap();
        assert_eq!(again.seal(&f.source).unwrap().tree, tree);
    }

    #[test]
    fn failed_signaled_timed_out_and_unknown_execution_never_check() {
        for terminal in [
            Terminal::Exited { code: 101 },
            Terminal::Signaled { signal: 9 },
            Terminal::TimedOut,
            Terminal::Unknown {
                reason: "runner lost".into(),
            },
        ] {
            let f = fixture();
            let mut runner = InertRunner::passing();
            runner.terminal = terminal.clone();
            assert!(
                run_and_check(plan(&f).unwrap(), &mut runner).is_err(),
                "{terminal:?}"
            );
            assert_eq!(runner.calls, 1, "single attempt, no retry");
        }
    }

    #[test]
    fn builder_or_foreign_runner_and_mismatched_observation_refuse() {
        // A builder-authored report placed in the source is only a sealed file, never a result,
        // and a runner that is not the pinned one is refused before anything runs.
        let f = fixture();
        fs::write(
            f.source.join("gate-a-receipt.json"),
            br#"{"outcome":"passed"}"#,
        )
        .unwrap();
        let mut builder = InertRunner::passing();
        builder.identity = "9".repeat(64);
        assert!(run_and_check(plan(&f).unwrap(), &mut builder).is_err());
        assert_eq!(builder.calls, 0);
        let mutations: Vec<(&str, Mutation)> = vec![
            ("argv", Box::new(|o| o.argv.push("--no-fail-fast".into()))),
            (
                "env",
                Box::new(|o| {
                    o.env.insert("RUSTC_WRAPPER".into(), "/x".into());
                }),
            ),
            ("writable source", Box::new(|o| o.source_read_only = false)),
            (
                "build output",
                Box::new(|o| o.build_output = "/elsewhere".into()),
            ),
            ("source", Box::new(|o| o.source_root = "/elsewhere".into())),
            ("stdout", Box::new(|o| o.stdout_sha256 = "absent".into())),
        ];
        for (name, mutate) in mutations {
            let f = fixture();
            let mut runner = InertRunner::passing();
            runner.mutate = Some(mutate);
            assert!(
                run_and_check(plan(&f).unwrap(), &mut runner).is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn altered_source_before_or_during_execution_refuses() {
        type Change = fn(&Path);
        let changes: [(&str, Change); 4] = [
            ("bytes", |s| {
                fs::write(s.join("src/lib.rs"), b"pub fn other() {}\n").unwrap()
            }),
            ("mode", |s| {
                fs::set_permissions(s.join("src/lib.rs"), fs::Permissions::from_mode(0o755))
                    .unwrap()
            }),
            ("added", |s| fs::write(s.join("src/extra.rs"), b"").unwrap()),
            ("removed", |s| fs::remove_file(s.join("run.sh")).unwrap()),
        ];
        for (name, change) in changes {
            let f = fixture();
            let plan = plan(&f).unwrap();
            change(&f.source);
            let mut runner = InertRunner::passing();
            assert!(run_and_check(plan, &mut runner).is_err(), "before: {name}");
            assert_eq!(
                runner.calls, 0,
                "stale tree is refused before execution: {name}"
            );
            let f = fixture();
            let mut runner = InertRunner::passing();
            runner.during = Some(Box::new(change));
            assert!(
                run_and_check(super::tests::plan(&f).unwrap(), &mut runner).is_err(),
                "during: {name}"
            );
        }
    }

    #[test]
    fn plan_refuses_unpinned_policy_shared_output_and_unrepresentable_source() {
        let f = fixture();
        let mut bad = policy(LOCK);
        bad.argv.retain(|a| a != "--offline");
        let a = attempt(&"3".repeat(40), &"4".repeat(40));
        assert!(CargoGateAPlan::new(a.clone(), bad, &f.source, &f.build, &f.store).is_err());
        let mut bad = policy(LOCK);
        bad.env
            .insert("CARGO_TARGET_DIR".into(), "/src/target".into());
        assert!(CargoGateAPlan::new(a.clone(), bad, &f.source, &f.build, &f.store).is_err());
        let mut bad = policy(LOCK);
        bad.argv.push("--config=source.x".into());
        assert!(CargoGateAPlan::new(a.clone(), bad, &f.source, &f.build, &f.store).is_err());
        assert!(
            CargoGateAPlan::new(a.clone(), policy(b"other"), &f.source, &f.build, &f.store)
                .is_err(),
            "lockfile differs from pin"
        );
        let inside = f.source.join("target");
        fs::create_dir(&inside).unwrap();
        assert!(
            CargoGateAPlan::new(a.clone(), policy(LOCK), &f.source, &inside, &f.store).is_err()
        );
        fs::remove_dir_all(&inside).unwrap();
        fs::write(f.build.join("stale"), b"").unwrap();
        assert!(
            CargoGateAPlan::new(a.clone(), policy(LOCK), &f.source, &f.build, &f.store).is_err()
        );
        fs::remove_file(f.build.join("stale")).unwrap();
        std::os::unix::fs::symlink("src/lib.rs", f.source.join("link")).unwrap();
        assert!(
            CargoGateAPlan::new(a.clone(), policy(LOCK), &f.source, &f.build, &f.store).is_err()
        );
        fs::remove_file(f.source.join("link")).unwrap();
        fs::create_dir(f.source.join("empty")).unwrap();
        assert!(
            CargoGateAPlan::new(a.clone(), policy(LOCK), &f.source, &f.build, &f.store).is_err()
        );
        fs::remove_dir(f.source.join("empty")).unwrap();
        fs::create_dir(f.source.join(".git")).unwrap();
        fs::write(f.source.join(".git/config"), b"").unwrap();
        assert!(CargoGateAPlan::new(a, policy(LOCK), &f.source, &f.build, &f.store).is_err());
        assert!(GitObjectStore::create(&f.dir.path().join("objects.git")).is_err());
    }
}

/// The Host's checked record is accepted by the Campaign Gate A checker, and the export built
/// from the same sealed tree verifies. Both sides bind the same complete Campaign key.
#[cfg(all(test, feature = "offline-qualification-fixture"))]
mod campaign_join_tests {
    use super::tests::{InertRunner, LOCK, attempt, policy};
    use super::*;
    use slice_campaign::subject_binding::{
        ControlledAttempt, ControlledExportPins, GateACustody, GateACustodyRead, check_gate_a,
        materialize_controlled_export, verify_controlled_export,
    };

    struct HostCustody(Vec<u8>);
    impl GateACustody for HostCustody {
        fn read_gate_a(&self, _: &ControlledAttempt) -> slice_campaign::Result<GateACustodyRead> {
            Ok(GateACustodyRead {
                record: self.0.clone(),
            })
        }
    }
    fn git(root: &Path, args: &[&str], input: &[u8]) -> String {
        let mut child = Command::new(GIT)
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=Exporter",
                "-c",
                "user.email=e@example.invalid",
            ])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
    }

    #[test]
    fn host_checked_gate_a_record_joins_the_campaign_exact_export() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let (repo, source, build) = (root.join("repo"), root.join("source"), root.join("build"));
        for d in [&repo, &source, &build] {
            fs::create_dir_all(d.join("src")).unwrap();
        }
        fs::remove_dir(build.join("src")).unwrap();
        git(&repo, &["init", "-q"], b"");
        for base in [&repo, &source] {
            fs::write(base.join("Cargo.lock"), LOCK).unwrap();
            fs::write(base.join("src/lib.rs"), b"pub fn base() {}\n").unwrap();
        }
        git(&repo, &["add", "-A"], b"");
        git(&repo, &["commit", "-qm", "baseline"], b"");
        let baseline = git(&repo, &["rev-parse", "HEAD"], b"");
        let baseline_tree = git(&repo, &["rev-parse", "HEAD^{tree}"], b"");
        fs::write(source.join("src/lib.rs"), b"pub fn task() {}\n").unwrap();
        let store_path = root.join("objects.git");
        let store = GitObjectStore::create(&store_path).unwrap();
        // Fixture only: provide the known baseline to the same bare store that
        // the Host seals into. Production transfer/custody is not selected.
        git(
            &store_path,
            &[
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                repo.to_str().unwrap(),
                &baseline,
            ],
            b"",
        );
        let pins = attempt(&baseline, &baseline_tree);
        let plan = CargoGateAPlan::new(pins.clone(), policy(LOCK), &source, &build, &store);
        let checked = run_and_check(plan.unwrap(), &mut InertRunner::passing()).unwrap();

        let campaign = ControlledExportPins {
            repository: store_path.clone(),
            attempt: pins,
            cargo_policy_sha256: policy(LOCK).digest().unwrap(),
        };
        let custody = HostCustody(checked.record().to_vec());
        let gate = check_gate_a(&campaign, &custody).unwrap();
        assert_eq!(
            (gate.digest(), gate.tree()),
            (checked.digest(), checked.tree())
        );
        // The materializer reads those exact objects, not the fixture worktree.
        fs::write(repo.join("src/lib.rs"), b"untrusted worktree drift\n").unwrap();
        let tree = checked.tree();
        let patch = git(
            &store_path,
            &[
                "diff-tree",
                "--binary",
                "--no-renames",
                "--no-ext-diff",
                &baseline_tree,
                tree,
            ],
            b"",
        );
        let patch = digest(format!("{patch}\n").as_bytes());
        let export = materialize_controlled_export(&campaign, gate).unwrap();
        assert!(git(&store_path, &["for-each-ref"], b"").is_empty());
        assert!(!store_path.join("index").exists());
        let verified = verify_controlled_export(
            &campaign,
            check_gate_a(&campaign, &custody).unwrap(),
            export.commit(),
        )
        .unwrap();
        assert_eq!(export.commit(), verified.commit());
        assert_eq!(export.parent(), baseline);
        assert_eq!(export.tree(), checked.tree());
        assert_eq!(export.gate_a_digest(), checked.digest());
        assert_eq!(export.task_patch_digest(), patch);
        // A different Cargo policy pin on the Campaign side refuses the same Host record.
        let mut foreign = campaign.clone();
        foreign.cargo_policy_sha256 = "0".repeat(64);
        assert!(check_gate_a(&foreign, &custody).is_err());
    }
}
