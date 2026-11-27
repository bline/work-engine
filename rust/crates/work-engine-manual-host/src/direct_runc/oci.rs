//! Closed OCI projection for the existing provider-disabled Pi fixture; this
//! is not the historical image init recipe, an image provisioner, or an
//! installed OCI launcher. Applied state must still be observed independently.
use super::{
    AttemptWaitOwner, HandoffSchedule, InitGeneration, InputIdentity, InputPipe, SealedInput,
    invalid,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use slice_campaign_identity::ControlledAttemptKey;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// Numeric principal from a private, separately authorized Host reservation.
/// This is not a free-ID probe, a login account, or a user-namespace mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiverPrincipal {
    pub uid: u32,
    pub gid: u32,
}

impl ReceiverPrincipal {
    pub(super) fn valid(self) -> bool {
        // Exclude root, traditional nobody/overflow, and invalid IDs. The
        // Host also checks its actual overflow values and its reservation.
        [self.uid, self.gid]
            .into_iter()
            .all(|id| !matches!(id, 0 | 65_534 | u32::MAX))
    }
}
const STOCK_OCI: &[u8] = include_bytes!("stock-policy.json");
const STOCK_OCI_SHA256: &str = "af4a16a61736278b37e2ad1856b77de77545d47928faac368aabd4d5d2a363ef";
pub(super) const STOCK_CONVERTED_SHA256: &str =
    "411f91241dc1dcca61780e310b68887945b965cf0befd58ee6a0697a526cf323";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryIdentity {
    pub device: u64,
    pub inode: u64,
    pub mount_id: u64,
}

impl DirectoryIdentity {
    pub fn observe(dir: &File) -> io::Result<Self> {
        let file = dir.metadata()?;
        if !file.is_dir() {
            return Err(invalid("prepared resource is not a directory"));
        }
        let fdinfo = fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))?;
        let mount_id = fdinfo
            .lines()
            .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse::<u64>().ok())
            .filter(|id| *id > 0)
            .ok_or_else(|| invalid("prepared mount identity absent"))?;
        Ok(Self {
            device: file.dev(),
            inode: file.ino(),
            mount_id,
        })
    }
}

/// Selected by a separate image/resource owner. These fields bind that
/// evidence; shape checks and a read-only mount do not attest backing-store
/// immutability, root contents, or that the image has these fixture bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcePins {
    pub root: DirectoryIdentity,
    pub output: DirectoryIdentity,
    pub principal: ReceiverPrincipal,
    pub fixture_provenance_sha256: String,
    pub protected_root_receipt_sha256: String,
    pub startup_closure_sha256: String,
    pub runc_executable_sha256: String,
    pub loaded_apparmor_sha256: String,
}

/// Projection only. The attempt selects fixed descendants of a protected
/// experiment allocation; independent administration must bind and keep them
/// exclusive. No caller-supplied argv, env, mount list, hooks or OCI JSON.
pub struct OciPlan {
    attempt: ControlledAttemptKey,
    allocation: PathBuf,
    pins: ResourcePins,
    schedule: HandoffSchedule,
    config: Vec<u8>,
    config_sha256: String,
}

fn sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl OciPlan {
    pub fn project(
        attempt: ControlledAttemptKey,
        private_base: &Path,
        pins: ResourcePins,
        schedule: HandoffSchedule,
    ) -> io::Result<Self> {
        attempt
            .validate()
            .map_err(|_| invalid("invalid Campaign attempt"))?;
        schedule.validate()?;
        if !private_base.is_absolute()
            || private_base.components().collect::<PathBuf>().as_os_str()
                != private_base.as_os_str()
            || private_base
                .components()
                .any(|component| !matches!(component, Component::RootDir | Component::Normal(_)))
            || private_base == Path::new("/")
            || !private_base.to_str().is_some_and(|s| {
                s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/_.-".contains(&b))
            })
            || !pins.principal.valid()
            || (pins.root.device, pins.root.inode) == (pins.output.device, pins.output.inode)
            || [
                pins.root.mount_id,
                pins.root.inode,
                pins.output.mount_id,
                pins.output.inode,
            ]
            .contains(&0)
            || ![
                &pins.fixture_provenance_sha256,
                &pins.protected_root_receipt_sha256,
                &pins.startup_closure_sha256,
                &pins.runc_executable_sha256,
                &pins.loaded_apparmor_sha256,
            ]
            .iter()
            .all(|s| sha(s))
        {
            return Err(invalid("invalid direct OCI protected resource selection"));
        }
        let allocation = private_base.join(&attempt.attempt_id);
        // sockaddr_un on Linux reserves one byte for the terminating NUL.
        if allocation.join("p").as_os_str().len() > 107 {
            return Err(invalid("private pidfd socket path is too long"));
        }
        if crate::digest(STOCK_OCI) != STOCK_OCI_SHA256 {
            return Err(invalid("stock OCI policy projection changed"));
        }
        let policy: Value = serde_json::from_slice(STOCK_OCI)?;
        let config = serde_json::to_vec(&json!({
            "ociVersion": "1.3.0",
            "root": {"path": "rootfs", "readonly": true},
            "process": {
                "terminal": false,
                "args": ["/usr/bin/node", "/receiver/pi-coding.mjs", "--lifecycle-bridge", "--governed-synthetic"],
                "env": ["HOME=/tmp", "PATH=/usr/bin", "PI_OFFLINE=1", "WE_DIRECT_RUNC_STDIN=1"],
                "cwd": "/workspace",
                "user": {"uid": pins.principal.uid, "gid": pins.principal.gid, "additionalGids": [], "umask": 63},
                "noNewPrivileges": true,
                "capabilities": {"bounding":[], "effective":[], "inheritable":[], "permitted":[], "ambient":[]},
                "apparmorProfile": "docker-default",
                "rlimits": [{"type":"RLIMIT_CORE","hard":0,"soft":0},{"type":"RLIMIT_NOFILE","hard":256,"soft":256}]
            },
            "mounts": [
                {"destination":"/proc","type":"proc","source":"proc","options":["ro","nosuid","nodev","noexec"]},
                {"destination":"/dev","type":"tmpfs","source":"tmpfs","options":["nosuid","noexec","mode=0755","size=65536"]},
                {"destination":"/tmp","type":"tmpfs","source":"tmpfs","options":["nosuid","nodev","noexec","mode=1777","size=16777216"]},
                {"destination":"/export","type":"bind","source":allocation.join("out"),"options":["bind","rw","nosuid","nodev","noexec"]}
            ],
            "linux": {
                "namespaces": (["pid","mount","ipc","uts","network","cgroup"].map(|name| json!({"type":name}))),
                "cgroupsPath": format!("/system.slice/we-direct-{}.service/workload/{}", attempt.attempt_id, attempt.attempt_id),
                "rootfsPropagation": "private",
                "resources": {"pids":{"limit":48},"memory":{"limit":536870912},"devices":[{"allow":false,"access":"rwm"}]},
                // The pinned runc also appends stock device rules/nodes. The
                // request is not evidence that the applied device set is empty.
                "devices": [],
                "maskedPaths": ["/proc/acpi","/proc/asound","/proc/interrupts","/proc/kcore","/proc/keys","/proc/latency_stats","/proc/sched_debug","/proc/scsi","/proc/timer_list","/proc/timer_stats"],
                "readonlyPaths": ["/proc/bus","/proc/fs","/proc/irq","/proc/sys","/proc/sysrq-trigger"],
                "seccomp": policy["linux"]["seccomp"]
            }
        }))?;
        let config_sha256 = crate::digest(&config);
        Ok(Self {
            attempt,
            allocation,
            pins,
            schedule,
            config,
            config_sha256,
        })
    }

    pub(super) fn allocation(&self) -> &Path {
        &self.allocation
    }

    pub(super) fn principal(&self) -> ReceiverPrincipal {
        self.pins.principal
    }

    pub(super) fn attempt_id(&self) -> &str {
        &self.attempt.attempt_id
    }

    pub(super) fn command_arguments(&self, operation: &str) -> Vec<String> {
        vec![
            "--root".into(),
            self.allocation.join("r").to_string_lossy().into_owned(),
            "--log".into(),
            self.allocation
                .join("runc.log")
                .to_string_lossy()
                .into_owned(),
            "--log-format".into(),
            "json".into(),
            operation.into(),
            self.attempt.attempt_id.clone(),
        ]
    }

    pub fn config(&self) -> (&[u8], &str) {
        (&self.config, &self.config_sha256)
    }

    pub fn selected_conversion_sha256(&self) -> &'static str {
        STOCK_CONVERTED_SHA256
    }

    /// A readback check for already prepared resources; no unpack, mkdir,
    /// mount, network or runtime calls. Run only inside the protected owner.
    /// Dentry protection and immutable backing remain distinct on purpose.
    pub fn recheck_prepared(&self, root: &File, output: &File) -> io::Result<()> {
        self.recheck_dir(root, &self.allocation.join("b/rootfs"), &self.pins.root)?;
        self.recheck_dir(output, &self.allocation.join("out"), &self.pins.output)?;
        let output_meta = output.metadata()?;
        if (
            output_meta.uid(),
            output_meta.gid(),
            output_meta.mode() & 0o7777,
        ) != (self.pins.principal.uid, self.pins.principal.gid, 0o700)
        {
            return Err(invalid("prepared output does not belong to the receiver"));
        }
        let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: retained root fd and writable stat buffer.
        super::zero(unsafe { libc::fstatvfs(root.as_raw_fd(), info.as_mut_ptr()) })?;
        if unsafe { info.assume_init() }.f_flag & libc::ST_RDONLY == 0 {
            return Err(invalid("prepared backing root is not observed read-only"));
        }
        Ok(())
    }

    fn recheck_dir(
        &self,
        held: &File,
        path: &Path,
        expected: &DirectoryIdentity,
    ) -> io::Result<()> {
        if fs::canonicalize(path)? != path
            || &DirectoryIdentity::observe(held)? != expected
            || &DirectoryIdentity::observe(&File::open(path)?)? != expected
        {
            return Err(invalid("prepared resource identity, path or mount changed"));
        }
        // SAFETY: side-effect-free credential read. Dentry rename is
        // excluded only in the selected privileged custody envelope.
        let owner = unsafe { libc::geteuid() };
        for ancestor in path.ancestors().skip(1) {
            let m = fs::symlink_metadata(ancestor)?;
            if !m.is_dir() || ![0, owner].contains(&m.uid()) || m.mode() & 0o022 != 0 {
                return Err(invalid("prepared resource ancestry is mutable"));
            }
        }
        Ok(())
    }

    /// Inert argv projection. A future authorized consumer must pin the exact
    /// runc executable and libraries and clear the entire CLI environment,
    /// including all notify/socket-activation inputs. No fallback/systemd/TTY.
    pub fn create_arguments(&self, now_ms: u64) -> io::Result<Vec<String>> {
        let end = self.schedule.launch_deadline(now_ms)?;
        if end >= self.attempt.expires_at_unix_ms as u64 {
            return Err(invalid("direct OCI window exceeds selected attempt"));
        }
        Ok(vec![
            "--root".into(),
            self.allocation.join("r").to_string_lossy().into_owned(),
            "--log".into(),
            self.allocation
                .join("runc.log")
                .to_string_lossy()
                .into_owned(),
            "--log-format".into(),
            "json".into(),
            "create".into(),
            "--bundle".into(),
            self.allocation.join("b").to_string_lossy().into_owned(),
            "--pidfd-socket".into(),
            self.allocation.join("p").to_string_lossy().into_owned(),
            "--pid-file".into(),
            self.allocation
                .join("init.pid")
                .to_string_lossy()
                .into_owned(),
            self.attempt.attempt_id.clone(),
        ])
    }

    /// Join the actual adopted init and the externally observed FD0 inode to
    /// the retained pipe. The init must still be behind trusted Create's exec
    /// gate. Credentials, exact config/resource, and the Start/first-byte
    /// authorization remain independent prerequisites, not implied here.
    pub fn restrict_held_input(
        &self,
        waiter: &AttemptWaitOwner,
        independently_observed_init: &InitGeneration,
        observed_input: InputIdentity,
        pipe: InputPipe,
    ) -> io::Result<SealedInput> {
        if waiter.attempt() != &self.attempt
            || waiter.check_pre_start()? != independently_observed_init
        {
            return Err(invalid("direct OCI input crosses attempt or held init"));
        }
        pipe.seal_after_create(
            observed_input,
            self.pins.principal.uid,
            self.pins.principal.gid,
        )
    }
}
#[cfg(test)]
mod tests;
