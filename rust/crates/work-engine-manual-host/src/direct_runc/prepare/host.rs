use super::super::resources::{group_file, mount_ns, protected, read_limit, service_cgroup};
use super::super::stock_runtime::installed;
use super::super::{ReceiverPrincipal, invalid};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub(super) fn subdir(path: &Path, mode: u32) -> io::Result<File> {
    fs::DirBuilder::new().mode(mode).create(path)?;
    let fd = protected(path, mode)?;
    File::open(
        path.parent()
            .ok_or_else(|| invalid("no directory parent"))?,
    )?
    .sync_all()?;
    Ok(fd)
}

pub(super) fn private_existing_or_new(path: &Path, mode: u32) -> io::Result<File> {
    match fs::symlink_metadata(path) {
        Ok(_) => protected(path, mode),
        Err(e) if e.kind() == io::ErrorKind::NotFound => subdir(path, mode),
        Err(e) => Err(e),
    }
}

pub(super) fn require_absent(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err(invalid(format!(
            "already present; no replacement: {}",
            path.display()
        ))),
    }
}

fn same_ns(name: &str) -> io::Result<bool> {
    let id = |pid| -> io::Result<_> {
        let m = fs::metadata(format!("/proc/{pid}/ns/{name}"))?;
        Ok((m.dev(), m.ino()))
    };
    Ok(id(1)? == id(std::process::id())?)
}

pub(in super::super) fn host_context(initial_mount: bool) -> io::Result<()> {
    let scope = fs::read_to_string("/proc/self/status")?;
    let cap = scope
        .lines()
        .find_map(|s| s.strip_prefix("CapEff:\t"))
        .and_then(|s| u64::from_str_radix(s, 16).ok())
        .unwrap_or(0);
    // These capabilities are for the actual root, ptrace, mount and numeric
    // credential boundaries. The consuming kernel operations still verify
    // them independently; this check makes obvious mismatch pre-effect.
    const REQUIRED: u64 =
        (1 << 0) | (1 << 1) | (1 << 6) | (1 << 7) | (1 << 9) | (1 << 18) | (1 << 19) | (1 << 21);
    if !cfg!(target_arch = "x86_64")
        || unsafe { libc::getuid() } != 0
        || unsafe { libc::geteuid() } != 0
        || unsafe { libc::getgid() } != 0
        || unsafe { libc::getegid() } != 0
        || !same_ns("pid")?
        || !same_ns("user")?
        || !same_ns("cgroup")?
        || same_ns("mnt")? != initial_mount
        || fs::read_to_string("/proc/self/uid_map")?
            .split_ascii_whitespace()
            .collect::<Vec<_>>()
            != ["0", "0", "4294967295"]
        || fs::read_to_string("/proc/self/gid_map")?
            .split_ascii_whitespace()
            .collect::<Vec<_>>()
            != ["0", "0", "4294967295"]
        || !scope.lines().any(|s| s == "Seccomp:\t0")
        || !scope.lines().any(|s| s == "NoNewPrivs:\t0")
        || cap & REQUIRED != REQUIRED
    {
        return Err(invalid(
            "required privileged Host namespace/trace boundary unavailable",
        ));
    }
    Ok(())
}

fn system_command(executable: &str) -> io::Result<Command> {
    installed(Path::new(executable))?;
    let mut command = Command::new(executable);
    command
        .env_clear()
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::null());
    Ok(command)
}

/// A bounded readback to corroborate the administrator's actual reservation.
/// No free-ID election; absence here alone does not prove a reservation.
pub(in super::super) fn principal_readback(p: ReceiverPrincipal) -> io::Result<()> {
    for (db, id) in [("passwd", p.uid), ("group", p.gid)] {
        let status = system_command("/usr/bin/getent")?
            .args([db, &id.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.code() != Some(2) {
            return Err(invalid(
                "selected numeric receiver credential occupied or NSS inquiry failed",
            ));
        }
    }
    for (path, id) in [("/etc/subuid", p.uid), ("/etc/subgid", p.gid)] {
        let raw = match File::open(path) {
            Ok(f) => String::from_utf8(read_limit(f, 1024 * 1024)?).map_err(invalid)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for row in raw
            .lines()
            .filter(|r| !r.trim().is_empty() && !r.starts_with('#'))
        {
            let fields = row.split(':').collect::<Vec<_>>();
            let [_, start, len] = fields.as_slice() else {
                return Err(invalid(
                    "cannot interpret local subordinate identity allocations",
                ));
            };
            let start: u64 = start.parse().map_err(invalid)?;
            let len: u64 = len.parse().map_err(invalid)?;
            if start
                .checked_add(len)
                .is_none_or(|end| (start..end).contains(&u64::from(id)))
            {
                return Err(invalid(
                    "receiver number overlaps a subordinate identity allocation",
                ));
            }
        }
    }
    for (n, item) in fs::read_dir("/proc")?.enumerate() {
        if n >= 32768 {
            return Err(invalid(
                "Host principal snapshot exceeded its observation bound",
            ));
        }
        let item = item?;
        if !item.file_name().as_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let f = match File::open(item.path().join("status")) {
            Ok(fd) => fd,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => continue,
            Err(e) => return Err(e),
        };
        match read_limit(f, 32768) {
            Ok(raw) => check_credentials(&String::from_utf8(raw).map_err(invalid)?, p)?,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn check_credentials(raw: &str, p: ReceiverPrincipal) -> io::Result<()> {
    for (field, len, expected) in [
        ("Uid:", Some(4), p.uid),
        ("Gid:", Some(4), p.gid),
        ("Groups:", None, p.gid),
    ] {
        let values = raw
            .lines()
            .find_map(|l| l.strip_prefix(field))
            .ok_or_else(|| invalid("Host credential snapshot is incomplete"))?
            .split_ascii_whitespace()
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(invalid)?;
        if len.is_some_and(|n| values.len() != n) || values.contains(&expected) {
            return Err(invalid(
                "Host task already uses the reserved receiver UID/GID",
            ));
        }
    }
    Ok(())
}

/// Exact Host package closure of this build, separate from the stock OCI
/// runtime and from the Node/Pi fixture. Check what the process mapped, not
/// just ELF names. Package replacement is a pin mismatch, not a fallback.
pub(in super::super) fn launcher(
    expected: &str,
) -> io::Result<(PathBuf, BTreeMap<String, String>)> {
    use super::super::resources::hash;
    const DSOS: [(&str, &str); 4] = [
        (
            "ld-linux-x86-64.so.2",
            "c0b20d6e1ced12abfe0b1ef2b5b68017950beaaea3df69eb6949d73e0ecf7b40",
        ),
        (
            "libc.so.6",
            "9941dc28e68bc5fd788d9cd024c69e68c791d63799e7538a97b6040dd9f50fb6",
        ),
        (
            "libm.so.6",
            "37b9e6c977b2a0b02a110d93eb8f01b643c9848653f18bd51682c5279ac88f54",
        ),
        (
            "libgcc_s.so.1",
            "9d339ecb409578d6a5d587e6c537a8f9589b8a13fefba30d167433a4b5758bee",
        ),
    ];
    let path = fs::read_link("/proc/self/exe")?;
    if !safe_path(&path) || path.canonicalize()? != path {
        return Err(invalid("launcher is not a canonical protected executable"));
    }
    let current = File::open("/proc/self/exe")?;
    let visible = installed(&path)?;
    let ident = |f: &File| f.metadata().map(|m| (m.dev(), m.ino()));
    if ident(&current)? != ident(&visible)? || hash(&current, 256 * 1024 * 1024)? != expected {
        return Err(invalid(
            "exact launcher bytes/custody differ from independent selection",
        ));
    }
    let dir = Path::new("/usr/lib/x86_64-linux-gnu");
    let mut deps = BTreeMap::new();
    for (basename, expected) in DSOS {
        let p = dir.join(basename);
        let f = installed(&p)?;
        if hash(&f, 16 * 1024 * 1024)? != expected {
            return Err(invalid("launcher Host shared object bytes changed"));
        }
        deps.insert(p, (expected, f.metadata()?));
    }
    let raw = String::from_utf8(read_limit(File::open("/proc/self/maps")?, 1024 * 1024)?)
        .map_err(invalid)?;
    let mut seen = BTreeMap::new();
    for row in raw.lines() {
        let f: Vec<_> = row.split_ascii_whitespace().collect();
        if f.len() < 5 || !f[1].contains('x') {
            continue;
        }
        match &f[5..] {
            ["[vdso]" | "[vsyscall]"] => continue,
            [a] if Path::new(a) == path => check_mapped(&f, &visible.metadata()?)?,
            [a] => {
                let (digest, meta) = deps
                    .get(Path::new(a))
                    .ok_or_else(|| invalid("launcher has an unexpected executable mapping"))?;
                check_mapped(&f, meta)?;
                seen.insert(a.to_string(), digest.to_string());
            }
            _ => return Err(invalid("launcher has an unknown executable mapping")),
        }
    }
    if seen.len() != deps.len() {
        return Err(invalid(
            "launcher did not map the complete observed package closure",
        ));
    }
    Ok((path, seen))
}

fn check_mapped(f: &[&str], meta: &fs::Metadata) -> io::Result<()> {
    let (a, b) = f[3]
        .split_once(':')
        .ok_or_else(|| invalid("missing maps device"))?;
    if u32::from_str_radix(a, 16).ok() != Some(libc::major(meta.dev()))
        || u32::from_str_radix(b, 16).ok() != Some(libc::minor(meta.dev()))
        || f[4].parse::<u64>().ok() != Some(meta.ino())
    {
        return Err(invalid("mapped object is not the protected package inode"));
    }
    Ok(())
}

pub(super) fn safe_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .as_os_str()
            .as_bytes()
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(b))
}

pub(super) fn boot_id() -> io::Result<String> {
    let text = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let id = text.strip_suffix('\n').unwrap_or(&text);
    if id.len() != 36 || !id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') {
        return Err(invalid("not a recognized Host boot identity"));
    }
    Ok(id.into())
}

pub(super) fn service(attempt: &str) -> io::Result<String> {
    service_cgroup(attempt)?
        .file_name()
        .and_then(|p| p.to_str())
        .map(str::to_owned)
        .ok_or_else(|| invalid("invalid selected systemd unit"))
}

#[derive(serde::Serialize)]
pub(super) struct Unit {
    pub name: String,
    pub invocation_id: String,
    pub main_pid: u32,
}

pub(super) fn start_keeper(attempt: &str, intent_sha: &str, launcher: &Path) -> io::Result<()> {
    let name = service(attempt)?;
    let output = system_command("/usr/bin/systemd-run")?
        .args(["--system", "--quiet", "--service-type=notify", "--slice=system.slice", "--unit", &name])
        .args([
            "--property=NotifyAccess=main", "--property=PrivateMounts=yes", "--property=Delegate=memory pids",
            "--property=DelegateSubgroup=supervisor", "--property=Restart=no", "--property=TimeoutStartSec=90s",
            "--property=UMask=0077", "--property=StandardInput=null", "--property=StandardOutput=journal",
            "--property=StandardError=journal", "--property=WorkingDirectory=/",
            "--property=UnsetEnvironment=LD_PRELOAD LD_AUDIT LD_LIBRARY_PATH GLIBC_TUNABLES LD_DEBUG LD_DEBUG_OUTPUT",
            "--", 
        ])
        .arg(launcher).args(["__prepare-custody", attempt, intent_sha]).output()?;
    if !output.status.success() {
        return Err(invalid(format!(
            "transient preparation unit did not acknowledge custody: {name}; {}; {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(512)
                .collect::<String>()
        )));
    }
    Ok(())
}

pub(super) fn unit(attempt: &str) -> io::Result<Unit> {
    let name = service(attempt)?;
    let output = system_command("/usr/bin/systemctl")?
        .args(["--system", "show", "--property=Id,MainPID,InvocationID,ActiveState,ControlGroup,Type,PrivateMounts,Delegate,DelegateSubgroup,Restart", "--", &name])
        .output()?;
    if !output.status.success() || !output.stderr.is_empty() || output.stdout.len() > 4096 {
        return Err(invalid("exact transient service readback failed"));
    }
    let raw = std::str::from_utf8(&output.stdout).map_err(invalid)?;
    let fields = raw
        .lines()
        .map(|s| {
            s.split_once('=')
                .ok_or_else(|| invalid("malformed systemd readback"))
        })
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    let rel = format!("/system.slice/{name}");
    let expected = [
        ("Id", name.as_str()),
        ("ActiveState", "active"),
        ("ControlGroup", rel.as_str()),
        ("Type", "notify"),
        ("PrivateMounts", "yes"),
        ("Delegate", "yes"),
        ("DelegateSubgroup", "supervisor"),
        ("Restart", "no"),
    ];
    if raw.lines().count() != 10
        || fields.len() != 10
        || expected.iter().any(|(k, v)| fields.get(k) != Some(v))
    {
        return Err(invalid(
            "transient service properties crossed the preparation request",
        ));
    }
    let main_pid = fields
        .get("MainPID")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|p| *p > 1 && *p <= i32::MAX as u32)
        .ok_or_else(|| invalid("bad preparation MainPID"))?;
    let invocation = fields
        .get("InvocationID")
        .filter(|s| is_invocation(s))
        .ok_or_else(|| invalid("invalid unit invocation"))?;
    Ok(Unit {
        name,
        invocation_id: invocation.to_string(),
        main_pid,
    })
}

pub(super) fn is_invocation(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b != b'0')
}

pub(super) fn notify_ready() -> io::Result<()> {
    let s = std::env::var_os("NOTIFY_SOCKET")
        .ok_or_else(|| invalid("no private systemd readiness channel"))?;
    let raw = s.as_os_str().as_bytes();
    let addr = if let Some(abstract_name) = raw.strip_prefix(b"@") {
        SocketAddr::from_abstract_name(abstract_name)?
    } else if raw.starts_with(b"/") {
        SocketAddr::from_pathname(PathBuf::from(s))?
    } else {
        return Err(invalid("invalid systemd readiness socket"));
    };
    let ready = b"READY=1\nSTATUS=Prepared mount custody only; no execution port";
    if UnixDatagram::unbound()?.send_to_addr(ready, &addr)? != ready.len() {
        return Err(invalid("systemd readiness message incomplete"));
    }
    Ok(())
}

pub(super) fn delegation_root(attempt: &str) -> io::Result<File> {
    group_file(&service_cgroup(attempt)?)
}

pub(super) fn verify_parent_mount_not_shared(mount_id: u64) -> io::Result<()> {
    let raw = String::from_utf8(read_limit(
        File::open("/proc/self/mountinfo")?,
        1024 * 1024,
    )?)
    .map_err(invalid)?;
    let needle = mount_id.to_string();
    let mut selected = None;
    for row in raw.lines() {
        let (left, right) = row
            .split_once(" - ")
            .ok_or_else(|| invalid("invalid mountinfo"))?;
        let mut f = left.split_ascii_whitespace();
        if f.next() == Some(&needle) {
            if selected.is_some() || f.skip(5).any(|s| s.starts_with("shared:")) {
                return Err(invalid("keeper mount parent is shared or ambiguous"));
            }
            selected = right.split_ascii_whitespace().next();
        }
    }
    if selected != Some("ext4") {
        return Err(invalid(
            "keeper mount parent is not the selected ext4 mount",
        ));
    }
    Ok(())
}

pub(super) fn keeper_namespace() -> io::Result<super::super::InputIdentity> {
    Ok(mount_ns(Path::new("/proc/self/ns/mnt"))?.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn principal_snapshot_is_corroboration_and_checks_supplementary_groups() {
        let p = ReceiverPrincipal {
            uid: 47600,
            gid: 47601,
        };
        let empty_match = "Name:\tx\nUid:\t2\t2\t2\t2\nGid:\t5\t5\t5\t5\nGroups:\t1 12\n";
        assert!(check_credentials(empty_match, p).is_ok());
        assert!(check_credentials(&empty_match.replace("1 12", "1 47601"), p).is_err());
        assert!(check_credentials(&empty_match.replace("2\t2\t2", "2\t47600\t2"), p).is_err());
        assert!(check_credentials("Uid:\t2\t2\t2\t2\n", p).is_err());
    }
}
