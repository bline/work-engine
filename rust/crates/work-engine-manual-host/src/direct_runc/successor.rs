//! One specific pre-Arm HOLD on the retained dev-laptop allocation. No generic
//! generation counter, replay, cleanup operation, or Campaign admission port.
use super::archive::{absent, save, save_json};
use super::containment::{Frontier, field_read};
use super::launch::{fresh, host_boundary};
use super::prepare;
use super::resources::{
    Prepared, checked_group, fd_path, open, protected, read_limit, read_private,
};
use super::selection::{Selection, group_empty, wall};
use super::{HandoffSchedule, OciPlan, invalid, zero};
use serde::{Deserialize, Serialize};
use serde_json::json;
use slice_campaign::controlled_builder_admission::direct_runc as campaign;
use slice_campaign_identity::ControlledAttemptKey;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(super) const HOLD_SHA: &str =
    "90bcc05235bc07262d960060d544ada4d1c7ab5f1b42249d105a6569977d062a";
const DISABLED_SHA: &str = "f25747d644f52de3b292d62728c993256b66bff4d78b84064311a01148526fa7";
const ATTEMPT: &str = "9864d6557a95de4df9aa8598b2a6141b95f5a0361fe1f02bd6b992dc1c0082a4";
const PRIOR_STAGE: &str = "/var/lib/work-engine/direct-runc-execution-corrective-9864d655";
const STAGE: &str = "/var/lib/work-engine/direct-runc-execution-successor-9864d655";
const EXE: &str = "work-engine-direct-runc-experiment";
const CONFIG_DIR: &str = "/etc/work-engine";
const CONFIG: &str = "direct-runc-experiment.json";
const PENDING: &str = ".direct-runc-experiment.successor-9864d655.pending";
const DISABLE_PENDING: &str = ".direct-runc-experiment.successor-9864d655.disable";
const START: u64 = 1795839300000; // 2026-11-28 04:15Z, inclusive
const END: u64 = 1795847400000; // 06:30Z, exclusive; +240s < original lease
const ACTIVE_MS: u64 = 60_000;

#[derive(Clone, Copy)]
pub(super) struct DispatchPaths {
    pub intent: &'static str,
    pub grant: &'static str,
    pub stdout: &'static str,
    pub stderr: &'static str,
}

pub(super) const FIRST: DispatchPaths = DispatchPaths {
    intent: "execution-dispatch-intent.json",
    grant: "cleanup-grant.json",
    stdout: "supervisor.stdout",
    stderr: "supervisor.stderr",
};
pub(super) const NEXT: DispatchPaths = DispatchPaths {
    intent: "execution-dispatch-successor-intent.json",
    grant: "cleanup-grant-successor.json",
    stdout: "supervisor-successor.stdout",
    stderr: "supervisor-successor.stderr",
};

// Exact positive precommit witness: complete supervisor/observer traces end
// at the attributed Arm error *before* wait-owner or Campaign/OCI entry.
// The admin envelope verifies all 29 members and their cross-record joins.
// Check the protected originals against the same bytes at the use boundary.
const ALLOC_EVIDENCE: [(&str, &str); 4] = [
    (
        FIRST.intent,
        "4f1b4f9088e763b5435113ca24e6774f0f11bc4b9c27e55045b4e14abd332214",
    ),
    (
        FIRST.grant,
        "baaef709c32daa4a0bea6ec9c3c4c95adc6e081ee35b43ceb07299f58a86df76",
    ),
    (
        FIRST.stdout,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    ),
    (
        FIRST.stderr,
        "3007e2621e6f76f97106053beb9c3bf06d6d3ae78cfdacf7fde5876a1416cec7",
    ),
];
const PREPARED_LEAVES: &[&str] = &[
    "b",
    "out",
    "root.squashfs",
    "receiver-reservation.json",
    "prepare-backing.json",
    "prepare-custody-intent.json",
    "prepare-unit-intent.json",
    "prepare-continuation-unit-intent.json",
    "prepare-continuation-custody-intent.json",
    "prepare-loop-9.json",
    "prepare-mount-intent.json",
    "prepared-custody.json",
    "prepared-host-continuation.json",
    "prepared-root.json",
];

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

impl FileIdentity {
    fn from(m: &fs::Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
        }
    }
    fn of(path: &Path) -> io::Result<Self> {
        Ok(Self::from(&fs::symlink_metadata(path)?))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cut {
    start_at_ms: u64,
    boot_anchor_ns: u64,
    proposal_sha256: String,
    successor_hold_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    selector: FileIdentity,
    proposal_sha256: String,
    successor_hold_sha256: String,
    cleanup_grant_sha256: String,
    approval_sha256: String,
}

impl Cut {
    fn require_open(&self, schedule: HandoffSchedule) -> io::Result<()> {
        let mut raw = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        zero(unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut raw) })?;
        let boot = (raw.tv_sec as u64)
            .checked_mul(1_000_000_000)
            .and_then(|s| s.checked_add(raw.tv_nsec as u64))
            .ok_or_else(|| invalid("boot clock overflow"))?;
        if self.start_at_ms != schedule.start_at_ms
            || self.successor_hold_sha256 != HOLD_SHA
            || !dispatch_window(self.start_at_ms, self.boot_anchor_ns, wall()?, boot)
        {
            return Err(invalid("successor dispatch window is not current"));
        }
        Ok(())
    }
}

fn dispatch_window(start: u64, boot_anchor: u64, now: u64, boot: u64) -> bool {
    (START..END).contains(&start)
        && (start..start + ACTIVE_MS).contains(&now)
        && boot
            .checked_sub(boot_anchor)
            .is_some_and(|elapsed| elapsed < ACTIVE_MS * 1_000_000)
}

pub(super) fn schedule_shape(attempt: &ControlledAttemptKey, s: HandoffSchedule) -> bool {
    attempt.attempt_id == ATTEMPT
        && (START..END).contains(&s.start_at_ms)
        && s.max_run_ms == ACTIVE_MS
        && s.launch_until_ms == s.start_at_ms + 120_000
        && s.cleanup_until_ms == s.start_at_ms + 240_000
        && u64::try_from(attempt.expires_at_unix_ms).ok() == Some(s.cleanup_until_ms)
}

fn require_exact_entries(
    dir: &File,
    names: impl IntoIterator<Item = &'static str>,
) -> io::Result<()> {
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    let expected: BTreeSet<_> = names.into_iter().map(OsString::from).collect();
    let actual = fs::read_dir(fd_path(dir))?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<io::Result<BTreeSet<_>>>()?;
    if expected != actual {
        return Err(invalid(format!(
            "unexpected retained inventory (missing {:?}; extra {:?})",
            expected.difference(&actual).collect::<Vec<_>>(),
            actual.difference(&expected).collect::<Vec<_>>()
        )));
    }
    Ok(())
}

fn exact_bytes(path: &Path, digest: &str, cap: u64) -> io::Result<Vec<u8>> {
    let f = open(path, false)?;
    let m = f.metadata()?;
    if !m.is_file()
        || m.uid() != 0
        || m.gid() != 0
        || m.mode() & 0o7177 != 0
        || m.nlink() != 1
        || m.len() > cap
    {
        return Err(invalid(format!(
            "not protected predecessor evidence: {}",
            path.display()
        )));
    }
    let raw = read_limit(f, cap)?;
    if crate::digest(&raw) != digest
        || raw.len() as u64 != m.len()
        || FileIdentity::of(path)? != FileIdentity::from(&m)
    {
        return Err(invalid(format!(
            "exact predecessor evidence crossed: {}",
            path.display()
        )));
    }
    Ok(raw)
}

fn require_predecessor(allocation: &File, grant_published: bool) -> io::Result<()> {
    require_exact_entries(
        allocation,
        PREPARED_LEAVES
            .iter()
            .copied()
            .chain(ALLOC_EVIDENCE.map(|(name, _)| name))
            .chain(grant_published.then_some(NEXT.grant)),
    )?;
    let a = fd_path(allocation);
    for (name, digest) in ALLOC_EVIDENCE {
        exact_bytes(&a.join(name), digest, 16 << 10)?;
    }
    let prior = protected(Path::new(PRIOR_STAGE), 0o700)?;
    if FileIdentity::from(&prior.metadata()?)
        != (FileIdentity {
            device: 64513,
            inode: 2754864,
        })
    {
        return Err(invalid("predecessor stage identity crossed"));
    }
    let stage = fd_path(&prior);
    exact_bytes(
        &stage.join("EXECUTION-AND-CLEANUP-RESULT.tar"),
        HOLD_SHA,
        4 << 20,
    )?;
    exact_bytes(
        &stage.join("dispatch-once.json"),
        "cadc6c0051f51b128fc0b8e8dea7070801a3147c784824c3cd86134e9aa336bd",
        4096,
    )?;
    exact_bytes(
        &stage.join("dispatch.stderr"),
        "ff19a50decfb1c6f2e1454af5252b6df5a3d798775208bf5c8e83fa8c680c54f",
        256 << 10,
    )?;
    for pid in ["1879688", "1879714", "1879729", "1879759"] {
        match fs::symlink_metadata(Path::new("/proc").join(pid)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
            Ok(_) => {
                return Err(invalid(
                    "predecessor process slot is not vacant; reconcile without dispatch",
                ));
            }
        }
    }
    Ok(())
}

fn original_selector(config: &File) -> io::Result<Vec<u8>> {
    let path = fd_path(config).join(CONFIG);
    let id = FileIdentity {
        device: 64513,
        inode: 30278827,
    };
    if FileIdentity::of(&path)? != id {
        return Err(invalid("exact predecessor selector inode crossed"));
    }
    let raw = exact_bytes(&path, DISABLED_SHA, 1 << 20)?;
    if FileIdentity::of(&path)? != id {
        return Err(invalid("exact predecessor selector identity changed"));
    }
    Ok(raw)
}

fn require_pristine_frontier(selected: &Selection, attempt: &str) -> io::Result<()> {
    let p = &selected.placement;
    let supervisor = checked_group(&p.supervisor_cgroup, &p.supervisor_dir)?;
    let service_path = super::resources::service_cgroup(attempt)?;
    let workload = checked_group(&service_path.join("workload"), &p.workload_parent)?;
    let service = super::resources::group_file(&service_path)?;
    let mut children = Vec::new();
    for e in fs::read_dir(fd_path(&service))? {
        let e = e?;
        if !e.file_type()?.is_file() {
            children.push(e.file_name());
        }
    }
    children.sort_unstable();
    if children
        != [
            format!("cli-{attempt}").into(),
            std::ffi::OsString::from("supervisor"),
            "workload".into(),
        ]
        || !field_read(&service, "cgroup.procs")?.is_empty()
        || field_read(&supervisor, "cgroup.procs")? != format!("{}\n", p.mount_keeper.pid)
        || fs::read_dir(fd_path(&supervisor))?
            .any(|e| !e.and_then(|f| f.file_type()).is_ok_and(|t| t.is_file()))
        || !group_empty(&selected.cli()?)?
        || !group_empty(&workload)?
    {
        return Err(invalid(
            "retained service/keeper/CLI/workload is not the exact empty frontier",
        ));
    }
    Frontier::arm(attempt, &p.workload_parent)?;
    Ok(())
}

fn stage(path: &Path) -> io::Result<File> {
    if path != Path::new(STAGE) || std::env::current_exe()? != path.join(EXE) {
        return Err(invalid("not the exact successor stage executable"));
    }
    protected(path, 0o700)
}

pub(super) fn publish(path: &Path, expected: &str) -> io::Result<()> {
    host_boundary()?;
    let _trace = super::preflight_trace::start()?;
    prepare::runtime_host_context()?;
    let staging = stage(path)?;
    let cut: Cut = serde_json::from_slice(&read_private(
        &fd_path(&staging).join("successor-cut.json"),
        4096,
    )?)?;
    let config = protected(Path::new(CONFIG_DIR), 0o755)?;
    let proposal = read_private(&fd_path(&staging).join("proposed-config.json"), 1 << 20)?;
    if crate::digest(&proposal) != expected
        || cut.proposal_sha256 != expected
        || !absent(&staging, "dispatch-once.json")?
        || !absent(&staging, "publication-intent.json")?
    {
        return Err(invalid("successor cut or one-shot stage crossed"));
    }
    let grant = read_private(&fd_path(&staging).join("NOT-A-GRANT.cleanup.json"), 8192)?;
    let receipt = prepare::retained_campaign_receipt()?;
    campaign::publish_retained_successor(&proposal, &receipt, super::preflight_trace::edge, DISABLED_SHA,
        |key, prebuild_sha, raw| {
            let (selected, plan) = Selection::parse(raw, &key)?;
            if !selected.is_successor() {
                return Err(invalid("not the selected successor of the consumed dispatch"));
            }
            cut.require_open(selected.schedule())?;
            let launcher = selected.check_preparation(&key, prebuild_sha)?;
            prepare::verify_launcher(slice_campaign::controlled_builder_admission::direct_runc::DeploymentScope::Legacy, &launcher, plan.principal())?;
            // The preparation join already checked the outside view. The
            // post-unmount pin describes the keeper's private bundle, not
            // the outside mount. Inspect the active mount in the keeper view.
            selected.placement.enter_mount_view(&key.attempt_id)?;
            require_pristine_frontier(&selected, &key.attempt_id)?;
            let prepared = Prepared::open(&plan, &selected.resources)?;
            selected.check_cleanup_bytes(&plan, &prepared.dir, &grant)?;
            require_predecessor(&prepared.dir, false)?;
            require_exact_entries(&prepared.bundle, ["rootfs"])?;
            fresh(&prepared, NEXT)?;
            Ok((key, selected, plan, prepared))
        },
        |(key, selected, plan, prepared)| {
            let prior = original_selector(&config)?;
            if !absent(&config, DISABLE_PENDING)? {
                return Err(invalid("unresolved selector disable transaction"));
            }
            cut.require_open(selected.schedule())?;
            save(&staging, "predecessor-disabled-selection.json", &prior)?;
            let pending = fd_path(&config).join(PENDING);
            let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600)
                .custom_flags(libc::O_NOFOLLOW).open(&pending)?;
            f.write_all(&proposal)?;
            f.sync_all()?;
            config.sync_all()?;
            save_json(&staging, "publication-intent.json", &json!({
                "selector":FileIdentity::from(&f.metadata()?), "proposal_sha256":expected,
                "successor_hold_sha256":HOLD_SHA, "cleanup_grant_sha256":selected.cleanup_sha256(),
                "approval_sha256":key.approval_sha256,
            }))?;
            selected.placement.keeper_namespace(&key.attempt_id)?;
            prepared.recheck(&plan)?;
            if fs::read_dir(fd_path(&prepared.output))?.next().is_some() {
                return Err(invalid("output no longer pristine at publication"));
            }
            require_pristine_frontier(&selected, &key.attempt_id)?;
            require_predecessor(&prepared.dir, false)?;
            require_exact_entries(&prepared.bundle, ["rootfs"])?;
            cut.require_open(selected.schedule())?;
            save(&prepared.dir, NEXT.grant, &grant)?;
            // CAS for cooperating root owners under the Campaign authority FLOCK.
            // The old bytes are durably saved and the predecessor HOLD unchanged.
            original_selector(&config)?;
            exact_bytes(&pending, expected, 1 << 20)?;
            if FileIdentity::of(&pending)? != FileIdentity::from(&f.metadata()?)
                || FileIdentity::of(Path::new(CONFIG_DIR))? != FileIdentity::from(&config.metadata()?)
            {
                return Err(invalid("successor pending selector or protected directory crossed"));
            }
            cut.require_open(selected.schedule())?;
            fs::rename(pending, fd_path(&config).join(CONFIG))?;
            config.sync_all()
        }).map_err(invalid)?;
    println!(
        "{}",
        json!({"status":"SUCCESSOR-SELECTION-PUBLISHED", "proposal_sha256":expected})
    );
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dispatch {
    time_ms: u64,
    approval_sha256: String,
    host_selection_sha256: String,
    launcher_sha256: String,
    cleanup_grant_sha256: String,
    successor_hold_sha256: String,
}

pub(super) fn verify_dispatch(
    key: &ControlledAttemptKey,
    plan: &OciPlan,
    selected: &Selection,
    launcher: &str,
) -> io::Result<(File, String)> {
    let dir = stage(Path::new(STAGE))?;
    let a = fd_path(&dir);
    let raw = read_private(&a.join("dispatch-once.json"), 8192)?;
    let dispatch: Dispatch = serde_json::from_slice(&raw)?;
    let cut: Cut = serde_json::from_slice(&read_private(&a.join("successor-cut.json"), 4096)?)?;
    let publication: Publication =
        serde_json::from_slice(&read_private(&a.join("publication-intent.json"), 4096)?)?;
    let schedule = selected.schedule();
    cut.require_open(schedule)?;
    let selector = Path::new(CONFIG_DIR).join(CONFIG);
    if publication.approval_sha256 != key.approval_sha256
        || publication.cleanup_grant_sha256 != selected.cleanup_sha256()
        || publication.successor_hold_sha256 != HOLD_SHA
        || publication.proposal_sha256 != cut.proposal_sha256
        || dispatch.approval_sha256 != key.approval_sha256
        || dispatch.host_selection_sha256 != key.host_selection_sha256
        || dispatch.launcher_sha256 != launcher
        || dispatch.cleanup_grant_sha256 != selected.cleanup_sha256()
        || dispatch.successor_hold_sha256 != HOLD_SHA
        || !(schedule.start_at_ms..schedule.start_at_ms + ACTIVE_MS).contains(&dispatch.time_ms)
        || dispatch.time_ms > wall()?
    {
        return Err(invalid(
            "successor one-shot dispatch does not join the selected generation",
        ));
    }
    exact_bytes(&selector, &cut.proposal_sha256, 1 << 20)?;
    exact_bytes(
        &a.join("predecessor-disabled-selection.json"),
        DISABLED_SHA,
        1 << 20,
    )?;
    let config = protected(Path::new(CONFIG_DIR), 0o755)?;
    if FileIdentity::of(&selector)? != publication.selector
        || !absent(&config, PENDING)?
        || !absent(&config, DISABLE_PENDING)?
    {
        return Err(invalid(
            "successor selector generation crossed before dispatch",
        ));
    }
    selected.placement.enter_mount_view(&key.attempt_id)?;
    // An outside FD keeps its old mount ID across setns. Open once in
    // the keeper view and return that same verified FD to the intent writer.
    let allocation = protected(plan.allocation(), 0o700)?;
    require_pristine_frontier(selected, &key.attempt_id)?;
    require_predecessor(&allocation, true)?;
    selected.cleanup(plan, &allocation)?;
    cut.require_open(schedule)?;
    Ok((allocation, crate::digest(&raw)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successor_window_is_one_absolute_bounded_boottime_and_wall_interval() {
        assert!(dispatch_window(START, 100, START, 100));
        assert!(dispatch_window(END - 1, 100, END - 1, 100));
        for (start, now, boot) in [
            (START - 1, START, 100),
            (END, END, 100),
            (START, START - 1, 100),
            (START, START + ACTIVE_MS, 100),
            (START, START, 99),
            (START, START, 100 + ACTIVE_MS * 1_000_000),
        ] {
            assert!(!dispatch_window(start, 100, now, boot));
        }
        assert!(END + 240_000 < 1795848778895);
    }

    #[test]
    fn four_dispatch_paths_are_disjoint_and_no_unknown_inventory_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let file = File::open(dir.path()).unwrap();
        let old = [FIRST.intent, FIRST.grant, FIRST.stdout, FIRST.stderr];
        let next = [NEXT.intent, NEXT.grant, NEXT.stdout, NEXT.stderr];
        for name in old {
            fs::write(dir.path().join(name), []).unwrap();
        }
        require_exact_entries(&file, old).unwrap();
        assert!(next.iter().all(|n| !old.contains(n)));
        for artifact in [
            NEXT.intent,
            NEXT.stdout,
            ".wait-owner.pending",
            ".cleanup-grant-successor.json.pending",
            "r",
        ] {
            fs::write(dir.path().join(artifact), []).unwrap();
            assert!(require_exact_entries(&file, old).is_err());
            fs::remove_file(dir.path().join(artifact)).unwrap();
        }
        fs::remove_file(dir.path().join(FIRST.stdout)).unwrap();
        assert!(require_exact_entries(&file, old).is_err());
    }
}
