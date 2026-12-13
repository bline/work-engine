//! Closed workspace-tool projection. No command bytes enter OCI config, argv
//! for runc, or the runtime's own state. A projection does not arm a tool,
//! pin an immutable root, verify confinement, or authorize command delivery.
use super::{DirectoryIdentity, OciPlan, Payload, ReceiverPrincipal, invalid, project_config, sha};
use crate::direct_runc::{resources::{fd_path, protected, service_cgroup}, runtime::Site};
use crate::pi_docker::coding::CodingToolIntent;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

pub(in crate::direct_runc) const SLOT: &str = "t";
pub(in crate::direct_runc) const ARCHIVE: &str = "tool-observations";

pub(in crate::direct_runc) fn call_archive(plan: &OciPlan, scope: &Scope) -> io::Result<File> {
    protected(&plan.allocation().join(ARCHIVE).join(scope.site().id), 0o700)
}

pub(in crate::direct_runc) fn idle(plan: &OciPlan) -> io::Result<()> {
    let slot = plan.allocation().join(SLOT);
    for (path, only) in [(&slot, "b"), (&slot.join("b"), "rootfs")] {
        let dir = protected(path, 0o700)?;
        let mut inventory = fs::read_dir(fd_path(&dir))?;
        let entry = inventory.next().transpose()?.ok_or_else(|| invalid("prepared workspace tool slot is incomplete"))?;
        if entry.file_name() != only || !entry.file_type()?.is_dir() || inventory.next().is_some() {
            return Err(invalid("workspace tool slot is not exactly idle"));
        }
    }
    Ok(())
}
// The only operation before a complete delimiter is the fixed shell builtin.
// No shell profile, exported functions, BASH_ENV or arbitrary arguments are
// admitted, and a partial EOF never executes. Source the fixed script from
// `-c`, rather than passing its pathname as Bash's script argument (which
// would retain FD 255 while blocked). The child command gets no reader for
// the control endpoint. This is not the receiver's atomic FD0.
pub(in crate::direct_runc) const ENTRY: &[&str] = &[
    "/usr/bin/bash",
    "--noprofile",
    "--norc",
    "-c",
    "source /workspace-tool-entry.sh",
];
pub(in crate::direct_runc) const SCRATCH_BYTES: u64 = 256 * 1024 * 1024;
pub(in crate::direct_runc) const SCRATCH_INODES: u64 = 32_768;
pub(in crate::direct_runc) const TMP_BYTES: u64 = 16 * 1024 * 1024;
pub(in crate::direct_runc) const TMP_INODES: u64 = 4096;
pub(in crate::direct_runc) const CPU_PERIOD_US: u64 = 100_000;
const MAX_COMMAND: usize = 8192;
pub(in crate::direct_runc) const ENV: &[&str] = &[
    "HOME=/scratch",
    "PATH=/toolchain/bin:/usr/bin:/bin",
    "TMPDIR=/tmp",
    "CARGO_HOME=/toolchain/cargo-home",
    "CARGO_NET_OFFLINE=true",
    "CARGO_TARGET_DIR=/scratch/target",
    "GIT_TERMINAL_PROMPT=0",
];

pub(super) fn configure(
    config: &mut Value,
    principal: ReceiverPrincipal,
    workspace: &Path,
) -> io::Result<()> {
    config["process"]["env"] = json!(ENV);
    config["linux"]["resources"]["cpu"] = json!({"quota":CPU_PERIOD_US, "period":CPU_PERIOD_US});
    let mounts = config["mounts"]
        .as_array_mut()
        .ok_or_else(|| invalid("missing stock mounts"))?;
    let tmpfs = |path, bytes, inodes, exec| {
        json!({
            "destination":path,"type":"tmpfs","source":"tmpfs",
            "options":["rw",exec,"nosuid","nodev","noswap", "mode=0700",
                format!("size={bytes}"),format!("nr_inodes={inodes}"),
                format!("uid={}",principal.uid),format!("gid={}",principal.gid)]
        })
    };
    // Keep the stock proc and its masks, and the minimal stock device mount.
    // Neither the receiver's export nor any Host/receiver state is mounted.
    if mounts.len() != 4
        || mounts[2]["destination"] != "/tmp"
        || mounts[3]["destination"] != "/export"
    {
        return Err(invalid("unexpected stock OCI mounts for workspace tool"));
    }
    mounts.truncate(2);
    mounts.push(tmpfs("/tmp", TMP_BYTES, TMP_INODES, "noexec"));
    mounts.push(tmpfs("/scratch", SCRATCH_BYTES, SCRATCH_INODES, "exec"));
    mounts.push(json!({
        "destination":"/workspace","type":"bind","source":workspace,
        "options":["bind","rw","nosuid","nodev","noexec"]
    }));
    Ok(())
}

#[derive(Clone, Debug)]
pub(in crate::direct_runc) struct Scope {
    id: String,
    slot: PathBuf,
    cgroup: PathBuf,
    workspace: DirectoryIdentity,
    deadline_ms: u64,
    config: Vec<u8>,
}

impl Scope {
    /// `workspace` is an expected pin for independent observation, not proof
    /// that the retained backing is a private volume. The caller must obtain
    /// it from keeper staging, not from the receiver or the tool request.
    pub(in crate::direct_runc) fn project(
        plan: &OciPlan,
        intent: &CodingToolIntent,
        session: &str,
        workspace: DirectoryIdentity,
        now_ms: u64,
        deadline_ms: u64,
    ) -> io::Result<Self> {
        if !plan.is_hosted()
            || intent.job_id != plan.attempt_id()
            || !sha(&intent.input_digest)
            || !sha(&intent.command_sha256)
            || session.is_empty()
            || session.len() > 256
            || intent.session_id != session
            || intent.call_id.is_empty()
            || intent.call_id.len() >= 128
            || intent.call_id.contains('\0')
            || deadline_ms <= now_ms
            || deadline_ms > plan.require_create_window(now_ms)?
            || workspace.inode == 0
            || workspace.mount_id == 0
            || [&plan.pins.root, &plan.pins.output].iter().any(|pin| {
                (pin.device, pin.inode) == (workspace.device, workspace.inode)
                    || pin.mount_id == workspace.mount_id
            })
        {
            return Err(invalid(
                "workspace tool intent crosses selected attempt/backing/window",
            ));
        }
        let encoded = serde_json::to_vec(intent)?;
        let mut subject = b"work-engine.direct-runc.workspace-tool.v1\0".to_vec();
        subject.extend(encoded);
        let id = crate::digest(&subject);
        let slot = plan.allocation().join(SLOT);
        if id == plan.attempt_id() || slot.join("p").as_os_str().len() > 107 {
            return Err(invalid(
                "crossed workspace tool subject or pidfd socket bound",
            ));
        }
        let cgroup = service_cgroup(plan.attempt_id())?
            .join("workload")
            .join(&id);
        let group = cgroup.strip_prefix("/sys/fs/cgroup").map_err(invalid)?;
        let config = project_config(
            Payload::WorkspaceTool,
            plan.principal(),
            &plan.allocation().join("workspace"),
            Path::new("/")
                .join(group)
                .to_str()
                .ok_or_else(|| invalid("non-UTF8 workspace cgroup"))?
                .into(),
        )?;
        Ok(Self {
            id,
            slot,
            cgroup,
            workspace,
            deadline_ms,
            config,
        })
    }

    pub(in crate::direct_runc) fn site(&self) -> Site<'_> {
        Site {
            allocation: &self.slot,
            id: &self.id,
        }
    }

    pub(in crate::direct_runc) fn cgroup(&self) -> &Path {
        &self.cgroup
    }
    pub(in crate::direct_runc) fn workspace(&self) -> &DirectoryIdentity {
        &self.workspace
    }
    pub(in crate::direct_runc) fn deadline_ms(&self) -> u64 {
        self.deadline_ms
    }
    pub(in crate::direct_runc) fn config(&self) -> &[u8] {
        &self.config
    }
}

/// Exact, single-use command material; execution must additionally consume
/// authority and the independent running confinement cut. Never persist it.
#[must_use]
pub(in crate::direct_runc) fn command_frame(
    intent: &CodingToolIntent,
    command: &str,
) -> io::Result<Vec<u8>> {
    if command.len() > MAX_COMMAND
        || command.trim().is_empty()
        || command.contains('\0')
        || crate::digest(command.as_bytes()) != intent.command_sha256
    {
        return Err(invalid(
            "workspace command differs from recorded intent or bounds",
        ));
    }
    let mut frame = command.as_bytes().to_vec();
    frame.push(0);
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_runc::runtime::Op;

    fn fixture() -> (OciPlan, CodingToolIntent, DirectoryIdentity) {
        let (attempt, pins, schedule) = super::super::tests::test_plan();
        let intent = CodingToolIntent {
            job_id: attempt.attempt_id.clone(),
            input_digest: "e".repeat(64),
            session_id: "session-1".into(),
            call_id: "call-1".into(),
            command_sha256: crate::digest(b"echo withheld"),
        };
        let plan =
            OciPlan::project_hosted(attempt, Path::new("/run/we-direct"), pins, schedule).unwrap();
        (
            plan,
            intent,
            DirectoryIdentity {
                device: 8,
                inode: 2,
                mount_id: 9,
            },
        )
    }

    #[test]
    fn tool_uses_own_stock_state_and_only_the_selected_workspace_bind() {
        let (plan, mut intent, workspace) = fixture();
        let scope = Scope::project(&plan, &intent, "session-1", workspace.clone(), 22, 36).unwrap();
        assert_eq!(scope.site().allocation, plan.allocation().join("t"));
        assert_eq!(
            scope.cgroup().parent().unwrap(),
            service_cgroup(plan.attempt_id()).unwrap().join("workload")
        );
        assert_ne!(scope.site().id, plan.attempt_id());
        assert!(sha(scope.site().id));
        assert_eq!(scope.cgroup().file_name().unwrap(), scope.site().id);
        assert_eq!(scope.workspace(), &workspace);
        assert_eq!(scope.deadline_ms(), 36);
        for op in [Op::Create, Op::Start, Op::Delete] {
            let args = scope.site().arguments(op);
            assert_eq!(args.last().unwrap(), scope.site().id);
            assert_eq!(args[1], plan.allocation().join("t/r").display().to_string());
            assert!(!args.iter().any(|x| x == "--force" || x == "--preserve-fds"));
        }
        let config: Value = serde_json::from_slice(scope.config()).unwrap();
        assert_eq!(config["process"]["args"], json!(ENTRY));
        assert_eq!(config["process"]["noNewPrivileges"], true);
        assert_eq!(
            config["linux"]["resources"]["cpu"],
            json!({"period":100000,"quota":100000})
        );
        let mounts = config["mounts"].as_array().unwrap();
        assert_eq!(
            mounts
                .iter()
                .map(|mount| mount["destination"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["/proc", "/dev", "/tmp", "/scratch", "/workspace"]
        );
        assert_eq!(
            mounts[4]["source"],
            json!(plan.allocation().join("workspace"))
        );
        assert_eq!(
            mounts[4]["options"],
            json!(["bind", "rw", "nosuid", "nodev", "noexec"])
        );
        let original_bytes = scope.config().to_vec();
        assert!(
            !std::str::from_utf8(&original_bytes)
                .unwrap()
                .contains("echo withheld")
        );
        intent.call_id = "call-2".into();
        let second = Scope::project(&plan, &intent, "session-1", workspace, 22, 36).unwrap();
        assert_ne!(second.site().id, scope.site().id);
    }

    #[test]
    fn cross_attempt_session_backing_command_and_deadline_refuse() {
        let (plan, mut intent, workspace) = fixture();
        assert!(Scope::project(&plan, &intent, "other", workspace.clone(), 22, 36).is_err());
        assert!(
            Scope::project(
                &plan,
                &intent,
                "session-1",
                plan.pins.output.clone(),
                22,
                36
            )
            .is_err()
        );
        for (start, end) in [(19, 36), (22, 22), (22, 91)] {
            assert!(
                Scope::project(&plan, &intent, "session-1", workspace.clone(), start, end).is_err()
            );
        }
        assert_eq!(
            command_frame(&intent, "echo withheld").unwrap(),
            b"echo withheld\0"
        );
        assert!(command_frame(&intent, "echo changed").is_err());
        for command in ["echo complete\0partial", "", &"x".repeat(8193)] {
            intent.command_sha256 = crate::digest(command.as_bytes());
            assert!(command_frame(&intent, command).is_err());
        }
        intent.job_id = "a".repeat(64);
        assert!(Scope::project(&plan, &intent, "session-1", workspace, 22, 36).is_err());
    }
}
