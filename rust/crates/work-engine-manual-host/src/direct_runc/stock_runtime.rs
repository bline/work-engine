//! Narrow dependency closures of the already selected stock runtimes.
//! The legacy Ubuntu package retains its exact dynamic pins. A11h and the
//! disposable diagnostic bind the same official static release independently.
pub(super) mod v153;
use slice_campaign::controlled_builder_admission::direct_runc::DeploymentScope;
use super::resources::{fd_path, hash, open, protected};
use super::{invalid, zero};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub(super) const RUNC_LIMIT: u64 = 64 * 1024 * 1024;
const RUNC: &str = "/usr/bin/runc";
pub(super) const RUNC_SHA256: &str =
    "96553ef9a475e9f50caceea99b18ec32c242cf77bc33e63fa2db669cdec44a52";
pub(super) const V153_RUNC_SHA256: &str =
    "50dcc0b257d724fe07f3852c2dda52340223f038227c7572644eec870741223e";
pub(super) const DIAGNOSTIC_RUNC_SHA256: &str = V153_RUNC_SHA256;
const A11H_RUNC: &str = "/usr/local/libexec/work-engine-a11h/runc-v1.5.3";

pub(super) const fn governed_sha256(scope: DeploymentScope) -> &'static str {
    match scope {
        DeploymentScope::Legacy => RUNC_SHA256,
        DeploymentScope::A11h => V153_RUNC_SHA256,
    }
}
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

fn installed_a11h() -> io::Result<File> {
    let file = installed(Path::new(A11H_RUNC))?;
    let m = file.metadata()?;
    if m.gid() != 0 || m.nlink() != 1 || m.mode() & 0o7777 != 0o500 {
        return Err(invalid("A11h runtime installation is not the exact private regular file"));
    }
    Ok(file)
}

enum Linkage {
    Governed(Vec<File>),
    StaticDiagnostic(PathBuf),
    StaticA11h,
}

pub(super) struct Closure {
    binary: File,
    linkage: Linkage,
}

fn file_identity(file: &File) -> io::Result<(u64, u64)> {
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()))
}

fn same_startup_identity(seen: (u64, u64), startup: (u64, u64)) -> io::Result<()> {
    if startup.1 == 0 || seen != startup {
        return Err(invalid(
            "static Held init did not reuse the selected startup inode",
        ));
    }
    Ok(())
}

impl Closure {
    pub(super) fn open_governed(scope: DeploymentScope, expected: &str) -> io::Result<Self> {
        if scope == DeploymentScope::Legacy {
            return Self::open(expected);
        }
        if expected != V153_RUNC_SHA256 {
            return Err(invalid("A11h runtime pin crossed"));
        }
        let binary = installed_a11h()?;
        if hash(&binary, RUNC_LIMIT)? != V153_RUNC_SHA256 {
            return Err(invalid("not the exact A11h stock v1.5.3 artifact"));
        }
        let result = Self { binary, linkage: Linkage::StaticA11h };
        result.recheck()?;
        Ok(result)
    }

    pub(super) fn open(expected: &str) -> io::Result<Self> {
        use super::preflight_trace::step;
        let binary = installed(Path::new(RUNC))?;
        if expected != RUNC_SHA256
            || step("resources.stock-runc-sha256", || hash(&binary, RUNC_LIMIT))? != RUNC_SHA256
        {
            return Err(invalid("not the selected installed stock runc"));
        }
        let deps = step("resources.stock-runtime-dso-digests", || {
            let mut deps = Vec::new();
            for (_, basename, digest) in DEPENDENCIES {
                let f = installed(&Path::new(DSO_DIR).join(basename))?;
                if hash(&f, RUNC_LIMIT)? != digest {
                    return Err(invalid("installed stock runtime dependency bytes differ"));
                }
                deps.push(f);
            }
            Ok(deps)
        })?;
        let s = Self {
            binary,
            linkage: Linkage::Governed(deps),
        };
        s.recheck()?;
        Ok(s)
    }

    /// The exact artifact digest selects the pre-inspected static PIE with
    /// neither PT_INTERP nor DT_NEEDED. Do not run a loader to check it.
    pub(super) fn open_diagnostic(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(invalid("static diagnostic artifact path is not absolute"));
        }
        let binary = installed(path)?;
        if hash(&binary, RUNC_LIMIT)? != DIAGNOSTIC_RUNC_SHA256 {
            return Err(invalid("not the selected static diagnostic runtime"));
        }
        Ok(Self {
            binary,
            linkage: Linkage::StaticDiagnostic(path.to_owned()),
        })
    }

    pub(super) fn require_diagnostic(&self, startup: &File) -> io::Result<()> {
        if !matches!(&self.linkage, Linkage::StaticDiagnostic(_)) {
            return Err(invalid(
                "diagnostic cannot use the governed dynamic closure",
            ));
        }
        self.check_held_captured(startup, startup, |_, _| {})
    }

    fn sha256(&self) -> &'static str {
        match &self.linkage {
            Linkage::Governed(_) => RUNC_SHA256,
            Linkage::StaticDiagnostic(_) | Linkage::StaticA11h => V153_RUNC_SHA256,
        }
    }

    pub(super) fn recheck(&self) -> io::Result<()> {
        self.recheck_until(Instant::now() + Duration::from_secs(2))
    }

    pub(super) fn recheck_until(&self, deadline: Instant) -> io::Result<()> {
        let deps = match &self.linkage {
            Linkage::Governed(deps) => deps,
            Linkage::StaticA11h => {
                super::within(deadline)?;
                if file_identity(&self.binary)? != file_identity(&installed_a11h()?)? {
                    return Err(invalid("selected static A11h artifact was replaced"));
                }
                return super::within(deadline);
            }
            Linkage::StaticDiagnostic(path) => {
                super::within(deadline)?;
                if file_identity(&self.binary)? != file_identity(&installed(path)?)? {
                    return Err(invalid("selected static diagnostic artifact was replaced"));
                }
                return super::within(deadline);
            }
        };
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
        for ((_, base, _), file) in DEPENDENCIES.iter().zip(deps) {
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
        let output = super::preflight_trace::step("resources.stock-loader-list", || {
            let mut command = Command::new(INTERP);
            command.args(["--list", RUNC]).env_clear().current_dir("/");
            super::helper::output(
                command,
                deadline.min(Instant::now() + Duration::from_secs(2)),
            )
        })?;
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
        io::copy(&mut io::Read::take(&mut source, RUNC_LIMIT + 1), &mut file)?;
        zero(unsafe { libc::fchmod(fd, 0o500) })?;
        zero(unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, SEALS) })?;
        self.check_held_captured(&file, &file, |_, _| {})?;
        Ok(file)
    }

    pub(super) fn check_held_captured(
        &self,
        exe: &File,
        startup: &File,
        mut record: impl FnMut(&str, serde_json::Value),
    ) -> io::Result<()> {
        let seals = unsafe { libc::fcntl(exe.as_raw_fd(), libc::F_GET_SEALS) };
        record(
            "seals",
            if seals < 0 {
                serde_json::json!({"errno":io::Error::last_os_error().raw_os_error()})
            } else {
                serde_json::json!(seals)
            },
        );
        let meta = exe.metadata()?;
        record(
            "metadata",
            serde_json::json!({"device":meta.dev(),"inode":meta.ino(),"uid":meta.uid(),"links":meta.nlink()}),
        );
        if seals < 0 || seals & SEALS != SEALS || meta.uid() != 0 || meta.nlink() != 0 || {
            let digest = hash(exe, RUNC_LIMIT)?;
            record("sha256", serde_json::json!(digest));
            digest != self.sha256()
        } {
            return Err(invalid("held init is not the sealed exact executable"));
        }
        if matches!(&self.linkage, Linkage::StaticDiagnostic(_) | Linkage::StaticA11h) {
            let expected = file_identity(startup)?;
            record("startupIdentity", serde_json::json!(expected));
            same_startup_identity((meta.dev(), meta.ino()), expected)?;
        }
        Ok(())
    }

    /// Independent maps readback while init is still behind stock Create's
    /// exec gate. Require the verified dependencies and no extra file-backed
    /// executable mappings; anonymous vDSO/vsyscall are not DSOs.
    pub(super) fn check_held_maps(&self, bytes: &[u8], exe: &File) -> io::Result<()> {
        let exe = file_identity(exe)?;
        match &self.linkage {
            Linkage::Governed(deps) => {
                let mut binaries = vec![exe];
                for f in deps {
                    binaries.push(file_identity(f)?);
                }
                check_maps(bytes, &binaries, false)
            }
            Linkage::StaticDiagnostic(_) | Linkage::StaticA11h => check_maps(bytes, &[exe], true),
        }
    }
}

pub(super) fn check_diagnostic_payload_maps(bytes: &[u8], exe: &File) -> io::Result<()> {
    check_maps(bytes, &[file_identity(exe)?], true)
}

// The static diagnostic additionally rejects every extra file-backed map,
// while retaining the same executable identity and vdso/vsyscall rules.
fn check_maps(bytes: &[u8], binaries: &[(u64, u64)], static_diagnostic: bool) -> io::Result<()> {
    if static_diagnostic && !matches!(binaries, [(_, inode)] if *inode != 0) {
        return Err(invalid(
            "static map verifier requires one selected executable identity",
        ));
    }
    let mut seen = vec![false; binaries.len()];
    for row in std::str::from_utf8(bytes).map_err(invalid)?.lines() {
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
        let exec = perms.as_bytes().get(2) == Some(&b'x');
        if !static_diagnostic && !exec {
            continue;
        }
        let ino: u64 = ino.parse().map_err(invalid)?;
        if static_diagnostic && exec && perms.as_bytes().get(1) == Some(&b'w') {
            return Err(invalid("writable executable map in static init"));
        }
        if ino == 0 && (!exec || matches!(fields.next(), Some("[vdso]" | "[vsyscall]"))) {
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
            .position(|m| *m == (dev, ino))
            .ok_or_else(|| invalid("unselected mapped object in held init"))?;
        seen[i] |= exec;
    }
    if !seen.into_iter().all(|v| v) {
        return Err(invalid("incomplete held loader maps"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_static_maps_refuse_dsos_anonymous_exec_and_writable_exec() {
        let expected = [(libc::makedev(0, 1), 777)];
        let valid = "00400000-00401000 r-xp 00000000 00:01 777 /memfd:we-stock-runc (deleted)\n7ffd0000-7fff0000 rw-p 00000000 00:00 0 [stack]\n7fff0000-7fff1000 r-xp 00000000 00:00 0 [vdso]\n";
        check_maps(valid.as_bytes(), &expected, true).unwrap();
        assert!(check_maps(valid.as_bytes(), &[], true).is_err());
        assert!(check_maps(valid.as_bytes(), &[(1, 0)], true).is_err());
        assert!(check_maps(valid.as_bytes(), &[expected[0], (1, 23)], true).is_err());
        assert!(check_maps(valid.as_bytes(), &[(expected[0].0, 23)], true).is_err());
        for row in [
            "80000000-80001000 r--p 00000000 08:01 10 /lib64/ld-linux.so\n",
            "80000000-80001000 r-xp 00000000 00:00 0 [heap]\n",
            "80000000-80001000 rwxp 00000000 00:01 777 /memfd:we-stock-runc (deleted)\n",
        ] {
            assert!(check_maps(format!("{valid}{row}").as_bytes(), &expected, true).is_err());
        }
        assert!(
            check_maps(
                valid
                    .replace("r-xp 00000000 00:01", "r--p 00000000 00:01")
                    .as_bytes(),
                &expected,
                true
            )
            .is_err()
        );
    }
    #[test]
    fn static_held_refuses_even_a_same_device_different_clone_inode() {
        assert!(same_startup_identity((10, 20), (10, 20)).is_ok());
        assert!(same_startup_identity((10, 21), (10, 20)).is_err());
        assert!(same_startup_identity((11, 20), (10, 20)).is_err());
        assert!(same_startup_identity((10, 0), (10, 0)).is_err());
    }

    #[test]
    fn static_diagnostic_does_not_accept_a_relative_or_missing_artifact() {
        assert!(Closure::open_diagnostic(Path::new("runc.amd64")).is_err());
        assert!(Closure::open_diagnostic(Path::new("/dev/null")).is_err());
    }

    #[test]
    fn foreign_stock_digest_refused_without_running_runtime() {
        assert!(super::Closure::open(&"0".repeat(64)).is_err());
    }
}
