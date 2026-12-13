//! One preparation-only continuation of an exact pre-READY keeper failure.
//! Original HOLD and launch gate remain authoritative; this path emits only
//! a separate continuation readback. No bootstrap, provisioning or OCI port.
use super::super::{InputIdentity, resources::{IMAGE_SHA256, immutable, read_limit}};
use super::*;
use host::failed_keeper::{AT_EFFECT, BEFORE, Failed, HISTORY};
use std::os::unix::fs::FileTypeExt;

const EXE: &str = "work-engine-direct-runc-experiment";
const CONFIG: &str = "/etc/work-engine/direct-runc-experiment.json";
const ONE_SHOT: &str = "preparation-continuation-intent.json";
const COMPLETE: &str = "preparation-continuation-complete.json";
const HOLD: &str = "preparation-continuation-hold.json";
const READBACK: &str = "prepared-host-continuation.json";
const UNIT_INTENT: &str = "prepare-continuation-unit-intent.json";
const SPENT_ARCHIVE: &str = "HOST-PREPARATION-CONTINUATION.tar";
pub(super) const CUSTODY_INTENT: &str = "prepare-continuation-custody-intent.json";
pub(in super::super) const KEEPER_VERB: &str = "__continue-prepare-custody";
const BASE_PRIOR: &[&str] = &[
    INTENT,
    "preparation-coordinate.json",
    "preparation-hold.json",
];
const ALLOCATION_PRIOR: &[&str] = &[
    "prepare-backing.json",
    "prepare-custody-intent.json",
    "prepare-unit-intent.json",
    "receiver-reservation.json",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    schema: u32,
    scope: String,
    administrator_reference: String,
    launcher_sha256: String,
    prior_archive_sha256: String,
    prior: BTreeMap<String, String>,
    prior_stage: PathBuf,
    prior_stage_identity: InputIdentity,
    prior_base_identity: InputIdentity,
    failed_keeper_pid: u32,
    failed_keeper_invocation: String,
    failed_keeper_fragment_sha256: String,
    spent_keeper_hold: SpentHold,
    controller_group_identity: InputIdentity,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SpentHold {
    stage: PathBuf,
    stage_identity: InputIdentity,
    archive_sha256: String,
    request_sha256: String,
}

impl SpentHold {
    fn shape(&self) -> bool {
        host::safe_path(&self.stage) && is_sha(&self.archive_sha256) && is_sha(&self.request_sha256)
    }

    fn verify(&self) -> io::Result<()> {
        if kernel::identity(&protected(&self.stage, 0o700)?)? != self.stage_identity {
            return Err(invalid("spent keeper HOLD stage identity crossed"));
        }
        source_hash(&self.stage, SPENT_ARCHIVE, 128 * 1024, &self.archive_sha256)?;
        source_hash(
            &self.stage,
            "continuation-request.json",
            16 * 1024,
            &self.request_sha256,
        )?;
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnitIntent {
    unit: String,
    intent_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinuationIntent {
    schema: u32,
    attempt_id: String,
    request_sha256: String,
    disposition: String,
    failed_invocation_id: String,
    prior_archive_sha256: String,
    prior: BTreeMap<String, String>,
    spent_keeper_hold: SpentHold,
    failed_before_sha256: String,
    failed_history_sha256: String,
}

/// Schema-3 Host selection binds the distinct execution binary and the
/// protected, successful continuation lineage. Neither keeper nor PASS is a grant.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::direct_runc) struct ExecutionBasis {
    stage_identity: InputIdentity,
    archive_sha256: String,
    completion_sha256: String,
    intent_sha256: String,
    request_sha256: String,
    execution_launcher_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    attempt_id: String,
    prepared_host_sha256: String,
    request_sha256: String,
    prior_hold_sha256: String,
}

impl ExecutionBasis {
    fn check_link(
        &self,
        complete: &Completion,
        intent: &ContinuationIntent,
        decision: &Decision,
        prepared: &PreparedHost,
        expected: &str,
    ) -> io::Result<()> {
        let hold = &decision.prior["preparation-hold.json"];
        if complete.attempt_id != prepared.attempt_id
            || complete.prepared_host_sha256 != expected
            || complete.request_sha256 != self.request_sha256
            || &complete.prior_hold_sha256 != hold
            || intent.schema != 2
            || intent.attempt_id != prepared.attempt_id
            || intent.request_sha256 != self.request_sha256
            || intent.disposition != "preparation-once-no-launch-no-retry"
            || intent.failed_invocation_id != decision.failed_keeper_invocation
            || intent.prior_archive_sha256 != decision.prior_archive_sha256
            || intent.prior != decision.prior
            || intent.spent_keeper_hold != decision.spent_keeper_hold
            || prepared.administrator_request_sha256 != self.request_sha256
            || prepared.administrator_reference != decision.administrator_reference
            || prepared.launcher_sha256 != decision.launcher_sha256
            || prepared.unit.invocation_id == intent.failed_invocation_id
            || prepared.launcher_sha256 == self.execution_launcher_sha256
        {
            return Err(invalid(
                "continuation completion, decision, intent or launcher crossed",
            ));
        }
        Ok(())
    }

    pub(super) fn check(
        &self,
        base: &Path,
        allocation: &Path,
        dir: &File,
        expected: &str,
    ) -> io::Result<(PreparedHost, String)> {
        use super::super::preflight_trace::step;
        let (readback, decision, old, reserved) =
            step("keeper.archived-lineage-and-reservation", || {
                host::require_absent(&base.join(HOLD))?;
                host::require_absent(&base.join("preparation-complete.json"))?;
                host::require_absent(&allocation.join(PASS))?;
                let readback: PreparedHost = serde_json::from_slice(&source_hash(
                    allocation,
                    READBACK,
                    128 * 1024,
                    expected,
                )?)?;
                let stage = readback
                    .launcher_path
                    .parent()
                    .ok_or_else(|| invalid("missing keeper stage"))?;
                if !is_sha(&self.execution_launcher_sha256)
                    || readback.launcher_path != stage.join(EXE)
                    || kernel::identity(&protected(stage, 0o700)?)? != self.stage_identity
                {
                    return Err(invalid(
                        "wrong continuation archive custody or execution launcher pin",
                    ));
                }
                source_hash(stage, SPENT_ARCHIVE, 128 * 1024, &self.archive_sha256)?;
                let decision: Decision = serde_json::from_slice(&source_hash(
                    stage,
                    "continuation-request.json",
                    16 * 1024,
                    &self.request_sha256,
                )?)?;
                decision.shape()?;
                let complete: Completion = serde_json::from_slice(&source_hash(
                    base,
                    COMPLETE,
                    4096,
                    &self.completion_sha256,
                )?)?;
                let intent: ContinuationIntent = serde_json::from_slice(&source_hash(
                    base,
                    ONE_SHOT,
                    16 * 1024,
                    &self.intent_sha256,
                )?)?;
                self.check_link(&complete, &intent, &decision, &readback, expected)?;
                if kernel::identity(&protected(base, 0o700)?)? != decision.prior_base_identity
                    || kernel::identity(&protected(&decision.prior_stage, 0o700)?)?
                        != decision.prior_stage_identity
                {
                    return Err(invalid("original preparation base or HOLD stage crossed"));
                }
                source_hash(
                    &decision.prior_stage,
                    "HOST-PREPARATION.tar",
                    4 << 20,
                    &decision.prior_archive_sha256,
                )?;
                decision.spent_keeper_hold.verify()?;
                let old: Request = serde_json::from_slice(&decision.read(
                    &decision.prior_stage,
                    "prepare-request.json",
                    32 * 1024,
                )?)?;
                old.shape()?;
                let hold: serde_json::Value =
                    serde_json::from_slice(&decision.read(base, "preparation-hold.json", 4096)?)?;
                let coord: Coordinates = serde_json::from_slice(&decision.read(
                    base,
                    "preparation-coordinate.json",
                    8192,
                )?)?;
                let reserved: Reservation = serde_json::from_slice(&decision.read(
                    allocation,
                    "receiver-reservation.json",
                    4096,
                )?)?;
                if old.is_hosted() || hold["status"] != "hold-no-retry"
                    || hold["request_sha256"] != decision.prior["prepare-request.json"]
                    || old.host_boot_id != readback.host_boot_id
                    || old.preparation_expires_at_ms != readback.preparation_expires_at_ms
                    || old.prebuild_sha256 != readback.prebuild_sha256
                    || old.approval_id != readback.approval_id
                    || coord.attempt_id != readback.attempt_id
                    || coord.operation_id != readback.operation_id
                    || coord.reference != readback.reference
                    || serde_json::to_value(&coord.receipt)?
                        != serde_json::to_value(&readback.campaign_receipt)?
                    || reserved.schema != 1
                    || reserved.attempt_id != readback.attempt_id
                    || reserved.principal != old.principal
                    || reserved.owner_reference != old.receiver_reservation_reference
                {
                    return Err(invalid(
                        "original HOLD, lease, Campaign or reservation no longer joins",
                    ));
                }
                Ok((readback, decision, old, reserved))
            })?;
        step("keeper.reserved-principal-shape", || {
            check_principal(reserved.principal, &reserved.owner_reference)
        })?;
        let (custody_intent, custody_intent_sha): (CustodyIntent, _) =
            get_json(dir, CUSTODY_INTENT)?;
        let (unit_intent, _): (UnitIntent, _) = get_json(dir, UNIT_INTENT)?;
        if custody_intent.administrator_request_sha256 != self.request_sha256
            || custody_intent.launcher_sha256 != decision.launcher_sha256
            || custody_intent.preparation_expires_at_ms != old.preparation_expires_at_ms
            || custody_intent.principal != old.principal
            || custody_intent.loaded_apparmor_sha256 != old.loaded_apparmor_sha256
            || custody_intent.reservation_sha256 != decision.prior["receiver-reservation.json"]
            || unit_intent.unit != readback.unit.name
            || unit_intent.intent_sha256 != custody_intent_sha
        {
            return Err(invalid("retained keeper intent crossed"));
        }
        let (unit, custody, actual_sha) = step("keeper.unit-and-namespace-custody", || {
            verified_custody(
                allocation,
                dir,
                &readback.attempt_id,
                &custody_intent_sha,
                &custody_intent,
            )
        })?;
        if actual_sha != readback.custody_sha256
            || unit.invocation_id != readback.unit.invocation_id
            || unit.main_pid != readback.unit.main_pid
            || serde_json::to_value(&custody)? != serde_json::to_value(&readback.custody)?
        {
            return Err(invalid("retained keeper generation or custody crossed"));
        }
        step("keeper.live-executable-and-argv", || {
            let proc = Path::new("/proc").join(unit.main_pid.to_string());
            let live = File::open(proc.join("exe"))?;
            let installed = super::super::stock_runtime::installed(&readback.launcher_path)?;
            let argv = read_limit(File::open(proc.join("cmdline"))?, 8192)?;
            let expected_argv = format!(
                "{}\0{}\0{}\0{}\0",
                readback.launcher_path.display(),
                KEEPER_VERB,
                readback.attempt_id,
                custody_intent_sha
            );
            if kernel::identity(&live)? != kernel::identity(&installed)?
                || argv != expected_argv.as_bytes()
                || step("keeper.live-executable-sha256", || hash(&live, 256 << 20))?
                    != decision.launcher_sha256
            {
                return Err(invalid("live keeper executable or typed arguments crossed"));
            }
            Ok(())
        })?;
        step("host.controller-generation", || {
            recheck_controller(&old, &custody_intent, decision.controller_group_identity)
        })?;
        step("host.apparmor-and-kernel", || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let aa = AppArmor::pin("docker-default", &old.loaded_apparmor_sha256, deadline)?;
            if serde_json::to_value(aa.check(deadline)?)? != readback.apparmor
                || fs::read_to_string("/proc/sys/kernel/osrelease")?.trim_end() != readback.kernel
            {
                return Err(invalid(
                    "retained enforcing AppArmor or kernel generation crossed",
                ));
            }
            Ok(())
        })?;
        Ok((readback, self.execution_launcher_sha256.clone()))
    }
}

impl Decision {
    fn shape(&self) -> io::Result<()> {
        if self.schema != 2
            || self.scope != "reconcile-both-holds-and-prepare-keeper-once-no-launch"
            || self.administrator_reference.trim().is_empty()
            || self.administrator_reference.len() > 512
            || self.administrator_reference.chars().any(char::is_control)
            || !is_sha(&self.launcher_sha256)
            || !is_sha(&self.prior_archive_sha256)
            || self.failed_keeper_pid <= 1
            || !host::is_invocation(&self.failed_keeper_invocation)
            || !is_sha(&self.failed_keeper_fragment_sha256)
            || !self.spent_keeper_hold.shape()
            || self.spent_keeper_hold.stage == self.prior_stage
            || self.spent_keeper_hold.archive_sha256 == self.prior_archive_sha256
            || !host::safe_path(&self.prior_stage)
            || self.prior.len() != BASE_PRIOR.len() + ALLOCATION_PRIOR.len() + 1
            || !BASE_PRIOR
                .iter()
                .chain(ALLOCATION_PRIOR)
                .chain([&"prepare-request.json"])
                .all(|name| self.prior.get(*name).is_some_and(|s| is_sha(s)))
        {
            return Err(invalid(
                "invalid exact preparation-only continuation decision",
            ));
        }
        Ok(())
    }

    fn read(&self, path: &Path, name: &str, limit: u64) -> io::Result<Vec<u8>> {
        let expected = self
            .prior
            .get(name)
            .ok_or_else(|| invalid("unbound prior artifact"))?;
        source_hash(path, name, limit, expected)
    }
}

pub(super) fn check_keeper_intent(
    dir: &File,
    attempt: &str,
    intent_sha: &str,
    custody: &CustodyIntent,
) -> io::Result<()> {
    let base = Path::new(BASE);
    let (intent, _): (ContinuationIntent, _) = get_json(&protected(base, 0o700)?, ONE_SHOT)?;
    let (unit, _): (UnitIntent, _) = get_json(dir, UNIT_INTENT)?;
    let hold = intent
        .prior
        .get("preparation-hold.json")
        .ok_or_else(|| invalid("prior HOLD not pinned"))?;
    if intent.schema != 2
        || intent.attempt_id != attempt
        || intent.request_sha256 != custody.administrator_request_sha256
        || intent.disposition != "preparation-once-no-launch-no-retry"
        || !is_sha(&intent.prior_archive_sha256)
        || !intent.spent_keeper_hold.shape()
        || !is_sha(&intent.failed_before_sha256)
        || !is_sha(&intent.failed_history_sha256)
        || std::env::var("INVOCATION_ID").ok().as_deref()
            == Some(intent.failed_invocation_id.as_str())
        || unit.unit != host::service(attempt)?
        || unit.intent_sha256 != intent_sha
    {
        return Err(invalid("continuation keeper outside exact one-shot intent"));
    }
    source_hash(base, "preparation-hold.json", 4096, hold)?;
    intent.spent_keeper_hold.verify()?;
    host::require_absent(Path::new(CONFIG))?;
    host::require_absent(&base.join("authorization.revoked"))?;
    Ok(())
}

fn exact_children(path: &Path, expected: &[&str]) -> io::Result<()> {
    let mut names = fs::read_dir(path)?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    let mut expected = expected
        .iter()
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
    expected.sort();
    if names != expected {
        return Err(invalid(format!(
            "retained preparation directory is not at its exact pre-keeper boundary: {}",
            path.display()
        )));
    }
    Ok(())
}

fn probe_no_loop(backing: InputIdentity) -> io::Result<()> {
    // Enumerate the kernel block inventory, not just our last idle-node sample
    // or path strings. Never configure/displace any device during reconciliation.
    let mut idle = false;
    for (i, item) in fs::read_dir("/sys/block")?.enumerate() {
        if i >= 8192 {
            return Err(invalid("kernel block inventory exceeded bound"));
        }
        let name = item?.file_name();
        let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix("loop")) else {
            continue;
        };
        let number = suffix.parse::<u32>().map_err(invalid)?;
        let file = open(&Path::new("/dev").join(&name), false)?;
        let m = file.metadata()?;
        if !m.file_type().is_block_device()
            || libc::major(m.rdev()) != 7
            || libc::minor(m.rdev()) != number
        {
            return Err(invalid("loop inventory node disagrees with kernel"));
        }
        match kernel::Loop::status(&file)? {
            Some(info) if info.backs(backing) => {
                return Err(invalid(
                    "retained image inode already held by a loop device",
                ));
            }
            None => idle = true,
            _ => (),
        }
    }
    if !idle {
        return Err(invalid("no exact existing inactive loop node available"));
    }
    Ok(())
}

fn recheck_controller(
    request: &Request,
    intent: &CustodyIntent,
    expected: InputIdentity,
) -> io::Result<()> {
    let (actual, path, dir) = request.controller(&intent.attempt_id)?;
    if actual != intent.controller
        || path != intent.controller_teardown
        || (dir.device, dir.inode) != (expected.device, expected.inode)
        || field_read(&group_file(&path)?, "cgroup.procs")? != format!("{}\n", actual.pid)
        || fs::read_dir(&path)?.any(|entry| {
            entry
                .and_then(|e| e.file_type())
                .map_or(true, |t| t.is_dir())
        })
    {
        return Err(invalid(
            "retained controller generation or exclusive teardown leaf crossed",
        ));
    }
    Ok(())
}

pub(in super::super) fn run(staged: &Path, expected: &str) -> io::Result<()> {
    host::host_context(true)?;
    unsafe { libc::umask(0o077) };
    if !host::safe_path(staged) || !is_sha(expected) {
        return Err(invalid(
            "continuation requires an exact protected administrator decision",
        ));
    }
    let staged_dir = protected(staged, 0o700)?;
    let decision: Decision = serde_json::from_slice(&source_hash(
        staged,
        "continuation-request.json",
        16 * 1024,
        expected,
    )?)?;
    decision.shape()?;
    let stage = &decision.prior_stage;
    let base = Path::new(BASE);
    let base_dir = protected(base, 0o700)?;
    if kernel::identity(&base_dir)? != decision.prior_base_identity
        || kernel::identity(&protected(stage, 0o700)?)? != decision.prior_stage_identity
        || staged == stage
        || staged == decision.spent_keeper_hold.stage
    {
        return Err(invalid(
            "retained base or stage crossed the recorded identity",
        ));
    }
    decision.spent_keeper_hold.verify()?;
    let old_raw = decision.read(stage, "prepare-request.json", 32 * 1024)?;
    let old_sha = crate::digest(&old_raw);
    let mut request: Request = serde_json::from_slice(&old_raw)?;
    request.shape()?; // Keep the exact original preparation expiry; no renewal.
    if request.is_hosted() {
        return Err(invalid("retained inert continuation is not hosted preparation"));
    }
    if request.host_boot_id != host::boot_id()?
        || request.launcher_sha256 == decision.launcher_sha256
    {
        return Err(invalid(
            "continuation requires original boot and a distinct corrected launcher",
        ));
    }
    let launcher = host::launcher(&decision.launcher_sha256)?;
    if launcher.0 != staged.join(EXE) {
        return Err(invalid(
            "corrected launcher is not in the exact continuation stage",
        ));
    }
    // The original protected launcher is historical input, never executed here.
    let old_launcher = stage.join(EXE);
    if hash(
        &super::super::stock_runtime::installed(&old_launcher)?,
        256 << 20,
    )? != request.launcher_sha256
    {
        return Err(invalid("original launcher provenance changed"));
    }
    let coord_raw = decision.read(base, "preparation-coordinate.json", 8192)?;
    let coord: Coordinates = serde_json::from_slice(&coord_raw)?;
    let fence = campaign::RetainedHostPreparation::lock(
        &request.prebuild_sha256,
        request.prebuild_document.as_bytes(),
        &coord.reference,
        &coord.receipt,
    )
    .map_err(invalid)?;
    host::require_absent(Path::new(CONFIG))?;
    exact_children(
        base,
        &[
            "authorization.lock",
            "campaign",
            INTENT,
            "preparation-coordinate.json",
            "preparation-hold.json",
            &coord.attempt_id,
        ],
    )?;
    if decision.read(base, "preparation-coordinate.json", 8192)? != coord_raw
        || campaign::coordinates(&coord.reference.root_id, &request.approval_id).map_err(invalid)?
            != (coord.attempt_id.clone(), coord.operation_id.clone())
    {
        return Err(invalid(
            "retained Campaign coordinates crossed the original selection",
        ));
    }
    let old_intent: serde_json::Value =
        serde_json::from_slice(&decision.read(base, INTENT, 4096)?)?;
    let old_hold: serde_json::Value =
        serde_json::from_slice(&decision.read(base, "preparation-hold.json", 4096)?)?;
    if old_intent
        != json!({"schema":1,"request_sha256":old_sha,
        "administrator_reference":request.administrator_reference,"host_boot_id":request.host_boot_id,
        "prebuild_sha256":request.prebuild_sha256,"approval_id":request.approval_id,
        "effect_scope":"preparation-only","disposition":"no-retry-on-partial"})
        || old_hold["schema"] != 1
        || old_hold["status"] != "hold-no-retry"
        || old_hold["request_sha256"] != old_sha
    {
        return Err(invalid(
            "original request, preparation intent and HOLD do not join",
        ));
    }
    let attempt = coord.attempt_id.clone();
    let allocation = base.join(&attempt);
    let dir = protected(&allocation, 0o700)?;
    exact_children(
        &allocation,
        &[
            "b",
            "out",
            "root.squashfs",
            ALLOCATION_PRIOR[0],
            ALLOCATION_PRIOR[1],
            ALLOCATION_PRIOR[2],
            ALLOCATION_PRIOR[3],
        ],
    )?;
    let bundle = allocation.join("b");
    let rootfs = bundle.join("rootfs");
    for (path, children) in [(&bundle, &["rootfs"][..]), (&rootfs, &[][..])] {
        let fd = protected(path, 0o700)?;
        if fs_type(&fd)? != 0xef53 {
            return Err(invalid("retained underlying directory not ext4"));
        }
        exact_children(path, children)?;
    }
    let outer_root = DirectoryIdentity::observe(&protected(&rootfs, 0o700)?)?;
    let allocation_mount = DirectoryIdentity::observe(&dir)?.mount_id;
    if outer_root.mount_id != allocation_mount
        || DirectoryIdentity::observe(&protected(&bundle, 0o700)?)?.mount_id != allocation_mount
    {
        return Err(invalid(
            "retained bundle or underlying root already on another mount",
        ));
    }
    let out = open(&allocation.join("out"), true)?;
    let m = out.metadata()?;
    if m.uid() != request.principal.uid
        || m.gid() != request.principal.gid
        || m.mode() & 0o7777 != 0o700
        || DirectoryIdentity::observe(&out)?.mount_id != allocation_mount
    {
        return Err(invalid("retained receiver output custody crossed"));
    }
    exact_children(&super::super::resources::fd_path(&out), &[])?;
    let raw = decision.read(&allocation, "prepare-custody-intent.json", 8192)?;
    let old_custody_sha = crate::digest(&raw);
    let mut custody: CustodyIntent = serde_json::from_slice(&raw)?;
    let old_unit: UnitIntent =
        serde_json::from_slice(&decision.read(&allocation, "prepare-unit-intent.json", 4096)?)?;
    let reserved: Reservation =
        serde_json::from_slice(&decision.read(&allocation, "receiver-reservation.json", 4096)?)?;
    let backing_receipt: serde_json::Value =
        serde_json::from_slice(&decision.read(&allocation, "prepare-backing.json", 4096)?)?;
    if custody.schema != 1
        || custody.attempt_id != attempt
        || custody.administrator_request_sha256 != old_sha
        || custody.launcher_sha256 != request.launcher_sha256
        || custody.principal != request.principal
        || custody.loaded_apparmor_sha256 != request.loaded_apparmor_sha256
        || custody.preparation_expires_at_ms != request.preparation_expires_at_ms
        || custody.reservation_sha256 != decision.prior["receiver-reservation.json"]
        || reserved.schema != 1
        || reserved.attempt_id != attempt
        || reserved.principal != request.principal
        || reserved.owner_reference != request.receiver_reservation_reference
        || old_unit.unit != host::service(&attempt)?
        || old_unit.intent_sha256 != old_custody_sha
        || backing_receipt != json!({"image_sha256":IMAGE_SHA256,"backing":custody.backing})
    {
        return Err(invalid(
            "retained custody, backing, principal or unit ledger differs",
        ));
    }
    custody.policy.validate(STOCK_CONVERTED_SHA256)?;
    let backing = open(&allocation.join("root.squashfs"), false)?;
    immutable(&backing, custody.backing)?;
    let image = AttemptImage::selected(false);
    private_backing(&backing, image.len, image.sha256)?;
    probe_no_loop(custody.backing)?;
    check_principal(request.principal, &request.receiver_reservation_reference)?;
    host::principal_readback(request.principal)?;
    recheck_controller(&request, &custody, decision.controller_group_identity)?;
    let system_slice = group_file(Path::new("/sys/fs/cgroup/system.slice"))?;
    if field_read(&system_slice, "cgroup.type")? != "domain\n" {
        return Err(invalid("system.slice is not a Host cgroup v2 domain"));
    }
    no_device_program(&system_slice)?;
    let closure = Closure::open(RUNC_SHA256)?;
    let aa = AppArmor::pin(
        "docker-default",
        &request.loaded_apparmor_sha256,
        Instant::now() + Duration::from_secs(5),
    )?;
    let boot = request.host_boot_id.clone();
    let failed = Failed {
        attempt: &attempt,
        pid: decision.failed_keeper_pid,
        invocation: &decision.failed_keeper_invocation,
        launcher: old_launcher
            .to_str()
            .ok_or_else(|| invalid("invalid original launcher path"))?,
        intent: &old_custody_sha,
        boot: &boot,
        fragment_sha256: &decision.failed_keeper_fragment_sha256,
    };
    let before = failed.current()?;
    let failed_before_sha = save_json(&staged_dir, BEFORE, &before)?;
    let history = failed.history()?;
    let failed_history_sha = save_json(&staged_dir, HISTORY, &history)?;
    failed.check_current(&before)?;
    failed.check_history(&history)?;
    request.shape()?;
    fence
        .recheck(
            &request.prebuild_sha256,
            request.prebuild_document.as_bytes(),
        )
        .map_err(invalid)?;
    // This is the only new grant/fence. Once durable, never resume its partial
    // outcome, including if the keeper name was reset but no new unit started.
    save_json(
        &base_dir,
        ONE_SHOT,
        &json!({"schema":2, "attempt_id":attempt, "request_sha256":expected,
        "disposition":"preparation-once-no-launch-no-retry", "failed_invocation_id":decision.failed_keeper_invocation,
        "prior_archive_sha256":decision.prior_archive_sha256, "prior":decision.prior,
        "spent_keeper_hold":decision.spent_keeper_hold,
        "failed_before_sha256":failed_before_sha,"failed_history_sha256":failed_history_sha}),
    )?;
    let outcome = (|| {
        request.launcher_sha256 = decision.launcher_sha256.clone();
        request.administrator_reference = decision.administrator_reference.clone();
        custody.administrator_request_sha256 = expected.into();
        custody.launcher_sha256 = request.launcher_sha256.clone();
        custody.preparer = InitGeneration::observe(&attempt, std::process::id())?;
        let custody_sha = save_json(&dir, CUSTODY_INTENT, &custody)?;
        save_json(
            &dir,
            UNIT_INTENT,
            &json!({"unit":old_unit.unit,"intent_sha256":custody_sha}),
        )?;
        request.shape()?;
        fence
            .recheck(
                &request.prebuild_sha256,
                request.prebuild_document.as_bytes(),
            )
            .map_err(invalid)?;
        host::require_absent(Path::new(CONFIG))?;
        recheck_controller(&request, &custody, decision.controller_group_identity)?;
        decision.spent_keeper_hold.verify()?;
        let at_effect = failed.current()?;
        save_json(&staged_dir, AT_EFFECT, &at_effect)?;
        // Re-establish governing identity and safety, not equality of raw
        // observations. The attributed journal is already durably witnessed.
        failed.check_current(&at_effect)?;
        host::release_failed_name(&attempt)?;
        request.shape()?;
        host::start_keeper(&attempt, &custody_sha, &launcher.0, KEEPER_VERB, false, DeploymentScope::Legacy)?;
        let observed = verified_custody(&allocation, &dir, &attempt, &custody_sha, &custody)?;
        if observed.0.invocation_id == decision.failed_keeper_invocation
            || DirectoryIdentity::observe(&protected(&rootfs, 0o700)?)? != outer_root
        {
            return Err(invalid(
                "keeper generation or original underlying root changed",
            ));
        }
        recheck_controller(&request, &custody, decision.controller_group_identity)?;
        let apparmor = serde_json::to_value(aa.check(Instant::now() + Duration::from_secs(5))?)?;
        closure.recheck()?;
        fence
            .recheck(
                &request.prebuild_sha256,
                request.prebuild_document.as_bytes(),
            )
            .map_err(invalid)?;
        request.shape()?;
        host::require_absent(Path::new(CONFIG))?;
        decision.read(base, "preparation-hold.json", 4096)?;
        let prepared = prepared_readback(&request, expected, coord, launcher, observed, apparmor)?;
        let sha = save_json(&dir, READBACK, &prepared)?;
        save_json(
            &base_dir,
            COMPLETE,
            &json!({"attempt_id":attempt,"prepared_host_sha256":sha,
            "request_sha256":expected,"prior_hold_sha256":decision.prior["preparation-hold.json"]}),
        )?;
        println!(
            "{}",
            json!({"status":prepared.status,"readback":allocation.join(READBACK),"sha256":sha})
        );
        Ok(())
    })();
    if let Err(ref e) = outcome {
        let error = e.to_string().chars().take(1024).collect::<String>();
        if let Err(archive) = save_json(
            &base_dir,
            HOLD,
            &json!({"schema":1,"request_sha256":expected,"status":"hold-no-retry","error":error}),
        ) {
            return Err(invalid(format!(
                "{e}; continuation disposition not durable: {archive}; reconcile without retry"
            )));
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuation_decision_cannot_change_expiry_or_request_execution() {
        let prior: BTreeMap<_, _> = BASE_PRIOR
            .iter()
            .chain(ALLOCATION_PRIOR)
            .chain([&"prepare-request.json"])
            .map(|name| (*name, "a".repeat(64)))
            .collect();
        let mut value = json!({"schema":2,"scope":"reconcile-both-holds-and-prepare-keeper-once-no-launch",
            "administrator_reference":"fixture","launcher_sha256":"b".repeat(64),"prior_archive_sha256":"c".repeat(64),
            "prior":prior,"prior_stage":"/var/lib/work-engine/fixture", "prior_stage_identity":{"device":1,"inode":2},
            "prior_base_identity":{"device":1,"inode":3},"failed_keeper_pid":91,"failed_keeper_invocation":"3".repeat(32),
            "failed_keeper_fragment_sha256":"d".repeat(64),"spent_keeper_hold":{"stage":"/var/lib/work-engine/fixture-spent",
              "stage_identity":{"device":1,"inode":4},"archive_sha256":"e".repeat(64),"request_sha256":"f".repeat(64)},
            "controller_group_identity":{"device":4,"inode":5}});
        assert!(
            serde_json::from_value::<Decision>(value.clone())
                .unwrap()
                .shape()
                .is_ok()
        );
        let mut missing = value.clone();
        missing["prior"]
            .as_object_mut()
            .unwrap()
            .remove("preparation-hold.json");
        assert!(
            serde_json::from_value::<Decision>(missing)
                .unwrap()
                .shape()
                .is_err()
        );
        let mut missing = value.clone();
        missing.as_object_mut().unwrap().remove("spent_keeper_hold");
        assert!(serde_json::from_value::<Decision>(missing).is_err());
        let mut reused = value.clone();
        reused["spent_keeper_hold"]["stage"] = reused["prior_stage"].clone();
        assert!(
            serde_json::from_value::<Decision>(reused)
                .unwrap()
                .shape()
                .is_err()
        );
        value["preparation_expires_at_ms"] = json!(u64::MAX);
        assert!(serde_json::from_value::<Decision>(value.clone()).is_err());
        value
            .as_object_mut()
            .unwrap()
            .remove("preparation_expires_at_ms");
        value["schedule"] = json!({});
        assert!(serde_json::from_value::<Decision>(value).is_err());
    }

    #[test]
    #[ignore = "requires unprivileged, digest-verified administrator archive fixture"]
    fn archived_typed_execution_proposal_selects_only_the_exact_retained_basis() {
        let dir = std::env::var_os("WE_DIRECT_RUNC_TYPED_EXECUTION_FIXTURE").unwrap();
        let dir = Path::new(&dir);
        let read = |name| fs::read(dir.join(name)).unwrap();
        let pass = read(READBACK);
        let prepared: PreparedHost = serde_json::from_slice(&pass).unwrap();
        let decision: Decision =
            serde_json::from_slice(&read("continuation-request.json")).unwrap();
        decision.shape().unwrap();
        let complete: Completion = serde_json::from_slice(&read(COMPLETE)).unwrap();
        let intent: ContinuationIntent = serde_json::from_slice(&read(ONE_SHOT)).unwrap();
        let proposal = read("host-selection.PROPOSAL.json");
        let document: serde_json::Value = serde_json::from_slice(&proposal).unwrap();
        let approval_raw = read("campaign-approval.PROPOSAL.json");
        let approval: serde_json::Value = serde_json::from_slice(&approval_raw).unwrap();
        let key = serde_json::from_value::<slice_campaign_identity::ControlledAttemptKey>(json!({
            "rootId":approval["rootId"], "identity":approval["identity"], "revision":prepared.reference.revision,
            "objectiveSha256":approval["objectiveSha256"], "baseline":approval["baseline"],
            "approvalId":approval["approvalId"], "approvalSha256":crate::digest(&approval_raw),
            "attemptId":prepared.attempt_id, "operationId":prepared.operation_id,
            "serverJobSha256":approval["serverJobSha256"], "hostSelectionSha256":approval["hostSelectionSha256"],
            "taskSha256":approval["taskSha256"], "taskByteBound":approval["taskByteBound"],
            "expiresAtUnixMs":approval["expiresAtUnixMs"]
        })).unwrap();
        key.validate().unwrap();
        assert_eq!(key.host_selection_sha256, crate::digest(&proposal));
        let parse = |raw: &[u8]| super::super::Selection::parse(raw, &key);
        let (selected, _) = parse(&proposal).unwrap();
        assert!(selected.typed_continuation());
        assert!(selected.schedule().cleanup_until_ms < prepared.preparation_expires_at_ms);
        let exact: ExecutionBasis =
            serde_json::from_value(document["continuation"].clone()).unwrap();
        let link = |basis: &ExecutionBasis,
                    done: &Completion,
                    intent: &ContinuationIntent,
                    expected: &str| {
            basis.check_link(done, intent, &decision, &prepared, expected)
        };
        let expected = crate::digest(&pass);
        link(&exact, &complete, &intent, &expected).unwrap();
        let mut wrong: Completion = serde_json::from_slice(&read(COMPLETE)).unwrap();
        wrong.prior_hold_sha256 = "1".repeat(64);
        assert!(link(&exact, &wrong, &intent, &expected).is_err());
        let mut wrong: ContinuationIntent = serde_json::from_slice(&read(ONE_SHOT)).unwrap();
        wrong.spent_keeper_hold.archive_sha256 = "2".repeat(64);
        assert!(link(&exact, &complete, &wrong, &expected).is_err());
        let mut wrong: ExecutionBasis =
            serde_json::from_value(document["continuation"].clone()).unwrap();
        wrong.execution_launcher_sha256 = prepared.launcher_sha256.clone();
        assert!(link(&wrong, &complete, &intent, &expected).is_err());
        assert!(link(&exact, &complete, &intent, &"3".repeat(64)).is_err());
        let mut wrong_schema = document.clone();
        wrong_schema["schema"] = json!(2);
        assert!(parse(&serde_json::to_vec(&wrong_schema).unwrap()).is_err());
        let mut no_basis = document;
        no_basis.as_object_mut().unwrap().remove("continuation");
        assert!(parse(&serde_json::to_vec(&no_basis).unwrap()).is_err());
    }

    #[test]
    fn retained_inventory_rejects_a_prior_continuation_or_ambiguous_partial() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        fs::create_dir(root.join("campaign")).unwrap();
        fs::write(root.join("preparation-hold.json"), b"original").unwrap();
        let names = &["campaign", "preparation-hold.json"];
        assert!(exact_children(root, names).is_ok());
        for extra in [
            ONE_SHOT,
            COMPLETE,
            HOLD,
            "prepare-loop-19.json",
            ".preparation-continuation-intent.json.pending",
        ] {
            fs::write(root.join(extra), b"partial").unwrap();
            assert!(exact_children(root, names).is_err(), "accepted {extra}");
            fs::remove_file(root.join(extra)).unwrap();
        }
    }
}
