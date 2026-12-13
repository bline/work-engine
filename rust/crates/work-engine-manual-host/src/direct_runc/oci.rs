//! Closed OCI projection for the direct Pi receiver and retained diagnostic.
//! An OCI request is not evidence of applied state; the independent observer
//! checks the realized process, grants, mounts and containment.
pub(super) mod workspace_tool;

use super::{
    AttemptWaitOwner, HandoffSchedule, InitGeneration, InputIdentity, InputPipe, SealedInput,
    invalid,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use slice_campaign::controlled_builder_admission::direct_runc::DeploymentScope;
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

pub(super) fn governed_conversion_sha256(scope: DeploymentScope) -> &'static str {
    match scope {
        DeploymentScope::Legacy => STOCK_CONVERTED_SHA256,
        DeploymentScope::A11h => super::stock_runtime::v153::CONVERSION_SHA256,
    }
}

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
    subject: PlanSubject,
    allocation: PathBuf,
    pins: ResourcePins,
    schedule: HandoffSchedule,
    config: Vec<u8>,
    config_sha256: String,
}

enum PlanSubject {
    Attempt(ControlledAttemptKey, Payload, DeploymentScope),
    Diagnostic(String),
}

pub(super) const DIAGNOSTIC_ALLOCATION_BASE: &str = "/run/we-root-probe";
pub(super) const DIAGNOSTIC_CGROUP_BASE: &str = "/we-root-probe";

fn sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// Shared, pure projection. Only the payload and closed scratch effect targets
// differ in the diagnostic. The real launcher does not select that payload.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Payload {
    Receiver,
    HostedOneInit,
    WorkspaceTool,
    RootDiagnostic,
}

impl Payload {
    pub(super) const fn args(self) -> &'static [&'static str] {
        match self {
            Self::Receiver => &[
                "/usr/bin/node",
                "/receiver/pi-coding.mjs",
                "--lifecycle-bridge",
                "--governed-synthetic",
            ],
            Self::HostedOneInit => &["/usr/bin/node", "/receiver/pi-one-init-core.mjs"],
            Self::WorkspaceTool => workspace_tool::ENTRY,
            Self::RootDiagnostic => &["/usr/bin/we-root-canary"],
        }
    }

    pub(super) fn proc_argv(self) -> Vec<u8> {
        self.args()
            .iter()
            .flat_map(|value| value.bytes().chain(std::iter::once(0)))
            .collect()
    }
}

fn project_config(
    payload: Payload,
    principal: ReceiverPrincipal,
    output: &Path,
    cgroup: String,
) -> io::Result<Vec<u8>> {
    if crate::digest(STOCK_OCI) != STOCK_OCI_SHA256 {
        return Err(invalid("stock OCI policy projection changed"));
    }
    let policy: Value = serde_json::from_slice(STOCK_OCI)?;
    let mut config = json!({
        "ociVersion": "1.3.0",
        "root": {"path": "rootfs", "readonly": true},
        "process": {
            "terminal": false,
            "args": payload.args(),
            "env": ["HOME=/tmp", "PATH=/usr/bin", "PI_OFFLINE=1", "WE_DIRECT_RUNC_STDIN=1"],
            "cwd": "/workspace",
            "user": {"uid": principal.uid, "gid": principal.gid, "additionalGids": [], "umask": 63},
            "noNewPrivileges": true,
            "capabilities": {"bounding":[], "effective":[], "inheritable":[], "permitted":[], "ambient":[]},
            "apparmorProfile": "docker-default",
            "rlimits": [{"type":"RLIMIT_CORE","hard":0,"soft":0},{"type":"RLIMIT_NOFILE","hard":256,"soft":256}]
        },
        "mounts": [
            {"destination":"/proc","type":"proc","source":"proc","options":["ro","nosuid","nodev","noexec"]},
            {"destination":"/dev","type":"tmpfs","source":"tmpfs","options":["nosuid","noexec","mode=0755","size=65536"]},
            {"destination":"/tmp","type":"tmpfs","source":"tmpfs","options":["nosuid","nodev","noexec","mode=1777","size=16777216"]},
            {"destination":"/export","type":"bind","source":output,"options":["bind","rw","nosuid","nodev","noexec"]}
        ],
        "linux": {
            "namespaces": ( ["pid","mount","ipc","uts","network","cgroup"].map(|name| json!({"type":name})) ),
            "cgroupsPath": cgroup,
            "rootfsPropagation": "private",
            "resources": {"pids":{"limit":48},"memory":{"limit":536870912},"devices":[{"allow":false,"access":"rwm"}]},
            // The pinned runc also appends stock device rules/nodes. The
            // request is not evidence that the applied device set is empty.
            "devices": [],
            "maskedPaths": ["/proc/acpi","/proc/asound","/proc/interrupts","/proc/kcore","/proc/keys","/proc/latency_stats","/proc/sched_debug","/proc/scsi","/proc/timer_list","/proc/timer_stats"],
            "readonlyPaths": ["/proc/bus","/proc/fs","/proc/irq","/proc/sys","/proc/sysrq-trigger"],
            "seccomp": policy["linux"]["seccomp"]
        }
    });
    if payload == Payload::WorkspaceTool {
        workspace_tool::configure(&mut config, principal, output)?;
    } else if payload == Payload::HostedOneInit {
        let mounts = config["mounts"].as_array_mut().ok_or_else(|| invalid("OCI mounts missing"))?;
        let state = output.with_file_name("pi-host");
        for (target, source, mode) in [
            ("/spool", "coding-spool", "rw"),
            ("/profile", "coding-public", "ro"),
            ("/config", "coding-public-config", "ro"),
        ] {
            mounts.push(json!({
                "destination":target, "type":"bind", "source":state.join(source),
                "options":["bind",mode,"nosuid","nodev","noexec"]
            }));
        }
    }
    Ok(serde_json::to_vec(&config)?)
}

impl OciPlan {
    pub fn project(
        attempt: ControlledAttemptKey,
        private_base: &Path,
        pins: ResourcePins,
        schedule: HandoffSchedule,
    ) -> io::Result<Self> {
        Self::project_attempt(attempt, private_base, pins, schedule, Payload::Receiver, DeploymentScope::Legacy)
    }

    pub(super) fn project_hosted(
        attempt: ControlledAttemptKey,
        private_base: &Path,
        pins: ResourcePins,
        schedule: HandoffSchedule,
    ) -> io::Result<Self> {
        Self::project_attempt(attempt, private_base, pins, schedule, Payload::HostedOneInit, DeploymentScope::Legacy)
    }

    pub(super) fn project_a11h(
        attempt: ControlledAttemptKey,
        pins: ResourcePins,
        schedule: HandoffSchedule,
    ) -> io::Result<Self> {
        let scope = DeploymentScope::A11h;
        if pins.runc_executable_sha256 != super::stock_runtime::V153_RUNC_SHA256 {
            return Err(invalid("A11h requires the exact static stock runtime"));
        }
        Self::project_attempt(attempt, Path::new(scope.base()), pins, schedule, Payload::HostedOneInit, scope)
    }

    fn project_attempt(
        attempt: ControlledAttemptKey,
        private_base: &Path,
        pins: ResourcePins,
        schedule: HandoffSchedule,
        payload: Payload,
        scope: DeploymentScope,
    ) -> io::Result<Self> {
        attempt
            .validate()
            .map_err(|_| invalid("invalid Campaign attempt"))?;
        let cgroup = format!(
            "/system.slice/we-direct-{}.service/workload/{}",
            attempt.attempt_id, attempt.attempt_id
        );
        Self::project_subject(
            PlanSubject::Attempt(attempt, payload, scope),
            private_base,
            pins,
            schedule,
            cgroup,
        )
    }

    // Projection only. This does not authorize any effect.
    pub(super) fn diagnostic(
        id: String,
        pins: ResourcePins,
        schedule: HandoffSchedule,
    ) -> io::Result<Self> {
        if !sha(&id)
            || pins.principal.uid == 99000
            || pins.principal.gid == 99000
            || pins.runc_executable_sha256 != super::stock_runtime::DIAGNOSTIC_RUNC_SHA256
        {
            return Err(invalid("not a fresh stock diagnostic projection"));
        }
        let cgroup = format!("{DIAGNOSTIC_CGROUP_BASE}/{id}/workload/{id}");
        Self::project_subject(
            PlanSubject::Diagnostic(id),
            Path::new(DIAGNOSTIC_ALLOCATION_BASE),
            pins,
            schedule,
            cgroup,
        )
    }

    fn project_subject(
        subject: PlanSubject,
        private_base: &Path,
        pins: ResourcePins,
        schedule: HandoffSchedule,
        cgroup: String,
    ) -> io::Result<Self> {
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
        let (id, payload) = match &subject {
            PlanSubject::Attempt(key, payload, _) => (&key.attempt_id, *payload),
            PlanSubject::Diagnostic(id) => (id, Payload::RootDiagnostic),
        };
        let allocation = private_base.join(id);
        // sockaddr_un on Linux reserves one byte for the terminating NUL.
        if allocation.join("p").as_os_str().len() > 107 {
            return Err(invalid("private pidfd socket path is too long"));
        }
        let config = project_config(payload, pins.principal, &allocation.join("out"), cgroup)?;
        let config_sha256 = crate::digest(&config);
        Ok(Self {
            subject,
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
        match &self.subject {
            PlanSubject::Attempt(key, _, _) => &key.attempt_id,
            PlanSubject::Diagnostic(id) => id,
        }
    }

    pub(super) fn payload(&self) -> Payload {
        match self.subject {
            PlanSubject::Attempt(_, payload, _) => payload,
            PlanSubject::Diagnostic(_) => Payload::RootDiagnostic,
        }
    }

    pub(super) fn deployment_scope(&self) -> DeploymentScope {
        match self.subject {
            PlanSubject::Attempt(_, _, scope) => scope,
            PlanSubject::Diagnostic(_) => DeploymentScope::Legacy,
        }
    }

    pub(super) fn is_diagnostic(&self) -> bool {
        self.payload() == Payload::RootDiagnostic
    }

    pub(super) fn is_hosted(&self) -> bool {
        self.payload() == Payload::HostedOneInit
    }

    pub(super) fn runtime_site(&self) -> super::runtime::Site<'_> {
        super::runtime::Site { allocation: self.allocation(), id: self.attempt_id() }
    }

    pub fn config(&self) -> (&[u8], &str) {
        (&self.config, &self.config_sha256)
    }

    pub fn selected_conversion_sha256(&self) -> &'static str {
        if self.is_diagnostic() {
            super::diagnostic::reference::CONVERSION_SHA256
        } else {
            governed_conversion_sha256(self.deployment_scope())
        }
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
    pub(super) fn require_create_window(&self, now_ms: u64) -> io::Result<u64> {
        let end = self.schedule.launch_deadline(now_ms)?;
        if matches!(&self.subject, PlanSubject::Attempt(key, ..) if end >= key.expires_at_unix_ms as u64)
        {
            return Err(invalid("direct OCI window exceeds selected attempt"));
        }
        Ok(end)
    }

    pub fn create_arguments(&self, now_ms: u64) -> io::Result<Vec<String>> {
        self.require_create_window(now_ms)?;
        Ok(self.runtime_site().arguments(super::runtime::Op::Create))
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
        if !matches!(&self.subject, PlanSubject::Attempt(key, ..) if waiter.attempt() == key)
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
pub(super) mod tests;
