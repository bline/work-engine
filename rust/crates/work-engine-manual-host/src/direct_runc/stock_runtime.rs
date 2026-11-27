//! Narrow dependency closure of the already selected Ubuntu stock runtime.
//! Pins refer to a single package build, not a generic dynamic ELF admission.
//! The trusted Host administrator owns package/loader updates; unprivileged
//! callers and the workload cannot write any searched installation path.
use super::resources::{fd_path, hash, open, protected};
use super::{invalid, zero};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) const RUNC_LIMIT: u64 = 64 * 1024 * 1024;
const RUNC: &str = "/usr/bin/runc";
pub(super) const RUNC_SHA256: &str =
    "96553ef9a475e9f50caceea99b18ec32c242cf77bc33e63fa2db669cdec44a52";
const INTERP: &str = "/lib64/ld-linux-x86-64.so.2";
const DSO_DIR: &str = "/usr/lib/x86_64-linux-gnu";
const DEPENDENCIES: [(&str, &str, &str); 3] = [
    (
        INTERP,
        "ld-linux-x86-64.so.2",
        "c0b20d6e1ced12abfe0b1ef2b5b68017950beaaea3df69eb6949d73e0ecf7b40",
    ),
    (
        "libseccomp.so.2",
        "libseccomp.so.2.6.0",
        "df995d80c824876afc38528b5e71d258e1844eb524cd9d34f9a7898562fd99e7",
    ),
    (
        "libc.so.6",
        "libc.so.6",
        "9941dc28e68bc5fd788d9cd024c69e68c791d63799e7538a97b6040dd9f50fb6",
    ),
];
const SEALS: libc::c_int =
    libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;

pub(super) fn installed(path: &Path) -> io::Result<File> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("no installed file parent"))?;
    let mode = fs::symlink_metadata(parent)?.mode() & 0o7777;
    protected(parent, mode)?;
    let f = open(path, false)?;
    let m = f.metadata()?;
    if !m.is_file() || m.uid() != 0 || m.mode() & 0o7022 != 0 {
        return Err(invalid("runtime closure file outside trusted Host custody"));
    }
    Ok(f)
}

pub(super) struct Closure {
    binary: File,
    deps: Vec<File>,
}

impl Closure {
    pub(super) fn open(expected: &str) -> io::Result<Self> {
        let binary = installed(Path::new(RUNC))?;
        if expected != RUNC_SHA256 || hash(&binary, RUNC_LIMIT)? != RUNC_SHA256 {
            return Err(invalid("not the selected installed stock runc"));
        }
        let mut deps = Vec::new();
        for (_, basename, digest) in DEPENDENCIES {
            let f = installed(&Path::new(DSO_DIR).join(basename))?;
            if hash(&f, RUNC_LIMIT)? != digest {
                return Err(invalid("installed stock runtime dependency bytes differ"));
            }
            deps.push(f);
        }
        let s = Self { binary, deps };
        s.recheck()?;
        Ok(s)
    }

    pub(super) fn recheck(&self) -> io::Result<()> {
        match fs::symlink_metadata("/etc/ld.so.preload") {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
            Ok(_) => return Err(invalid("ambient loader preload configuration is present")),
        }
        installed(Path::new("/etc/ld.so.cache"))?;
        let identity = |a: &File, b: &File| -> io::Result<bool> {
            let (a, b) = (a.metadata()?, b.metadata()?);
            Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
        };
        if !identity(&self.binary, &installed(Path::new(RUNC))?)? {
            return Err(invalid("stock runtime package was replaced"));
        }
        for ((_, base, _), file) in DEPENDENCIES.iter().zip(&self.deps) {
            if !identity(file, &installed(&Path::new(DSO_DIR).join(base))?)? {
                return Err(invalid("stock shared object or loader was replaced"));
            }
        }
        if Path::new(INTERP).canonicalize()? != Path::new(DSO_DIR).join(DEPENDENCIES[0].1) {
            return Err(invalid("stock PT_INTERP alias crossed"));
        }
        // --list resolves the exact native kernel-interpreter closure, without
        // running runc or its constructors. Clean env matches the effect port.
        // Both argv paths are root-owned Host package inputs checked above.
        let output = Command::new(INTERP)
            .args(["--list", RUNC])
            .env_clear()
            .current_dir("/")
            .output()?;
        if !output.status.success() || !output.stderr.is_empty() || output.stdout.len() > 4096 {
            return Err(invalid("stock loader closure did not resolve cleanly"));
        }
        let raw = std::str::from_utf8(&output.stdout).map_err(invalid)?;
        let mut seen = [false; 3];
        let mut vdso = false;
        for row in raw.lines() {
            let cells = row.split_ascii_whitespace().collect::<Vec<_>>();
            let (name, path) = match cells.as_slice() {
                ["linux-vdso.so.1", _] if !vdso => {
                    vdso = true;
                    continue;
                }
                [INTERP, _] => (INTERP, PathBuf::from(INTERP)),
                [name, "=>", path, _] => (*name, PathBuf::from(path)),
                _ => return Err(invalid("unexpected loader closure row")),
            };
            let i = DEPENDENCIES
                .iter()
                .position(|d| d.0 == name)
                .ok_or_else(|| invalid("extra object in stock loader closure"))?;
            if seen[i] || path.canonicalize()? != Path::new(DSO_DIR).join(DEPENDENCIES[i].1) {
                return Err(invalid("loader did not resolve selected shared object"));
            }
            seen[i] = true;
        }
        if !vdso || !seen.into_iter().all(|v| v) {
            return Err(invalid("incomplete stock loader closure"));
        }
        Ok(())
    }

    /// Match runc's own exeseal check before it creates its init, so the known
    /// immutable executable (not an unobservable fallback clone) is reused.
    pub(super) fn sealed_executable(&self) -> io::Result<File> {
        let fd = unsafe {
            libc::memfd_create(
                c"we-stock-runc".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING | 0x0010, /* MFD_EXEC */
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        let mut source = File::open(fd_path(&self.binary))?;
        io::copy(&mut source, &mut file)?;
        zero(unsafe { libc::fchmod(fd, 0o500) })?;
        zero(unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, SEALS) })?;
        Self::check_held(&file)?;
        Ok(file)
    }

    pub(super) fn check_held(exe: &File) -> io::Result<()> {
        let seals = unsafe { libc::fcntl(exe.as_raw_fd(), libc::F_GET_SEALS) };
        let meta = exe.metadata()?;
        if seals < 0
            || seals & SEALS != SEALS
            || meta.uid() != 0
            || meta.nlink() != 0
            || hash(exe, RUNC_LIMIT)? != RUNC_SHA256
        {
            return Err(invalid("held init is not the sealed exact executable"));
        }
        Ok(())
    }

    /// Independent maps readback while init is still behind stock Create's
    /// exec gate. Require the verified dependencies and no extra file-backed
    /// executable mappings; anonymous vDSO/vsyscall are not DSOs.
    pub(super) fn check_held_maps(&self, proc: &Path, exe: &File) -> io::Result<()> {
        let mut binaries = vec![exe.metadata()?];
        for dep in &self.deps {
            binaries.push(dep.metadata()?);
        }
        let mut seen = vec![false; binaries.len()];
        let bytes = super::resources::read_limit(File::open(proc.join("maps"))?, 256 * 1024)?;
        for row in std::str::from_utf8(&bytes).map_err(invalid)?.lines() {
            let mut fields = row.split_ascii_whitespace();
            let (_, perms, _, dev, ino) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            );
            let (Some(perms), Some(dev), Some(ino)) = (perms, dev, ino) else {
                return Err(invalid("bad held init map"));
            };
            if perms.as_bytes().get(2) != Some(&b'x') {
                continue;
            }
            let ino: u64 = ino.parse().map_err(invalid)?;
            if ino == 0 && matches!(fields.next(), Some("[vdso]" | "[vsyscall]")) {
                continue;
            }
            let (ma, mi) = dev
                .split_once(':')
                .ok_or_else(|| invalid("bad map device"))?;
            let dev = libc::makedev(
                u32::from_str_radix(ma, 16).map_err(invalid)?,
                u32::from_str_radix(mi, 16).map_err(invalid)?,
            );
            let i = binaries
                .iter()
                .position(|m| (m.dev(), m.ino()) == (dev, ino))
                .ok_or_else(|| invalid("unselected executable map in held init"))?;
            seen[i] = true;
        }
        if !seen.into_iter().all(|v| v) {
            return Err(invalid("incomplete held loader maps"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn foreign_stock_digest_refused_without_running_runtime() {
        assert!(super::Closure::open(&"0".repeat(64)).is_err());
    }
}
