//! One private Host preparation transaction. No OCI/observer dispatch, enabled
//! config publication, approval, launch clock, workload cleanup, or replay.
mod host;
mod kernel;

use super::archive::{get_json, save, save_json};
use super::containment::field_read;
use super::observe::{PolicyPin, no_device_program};
use super::oci::STOCK_CONVERTED_SHA256;
use super::policy::AppArmor;
use super::resources::{
    FIXTURE_PROVENANCE_SHA256, IMAGE_LEN, IMAGE_SHA256, NODE_SHA256, PlacementPin, Reservation,
    RootReceipt, STARTUP_CLOSURE_SHA256, check_principal, fs_type, group_file, hash, immutable,
    is_sha, membership, open, prepared_mount, protected, read_limit, read_private, receiver_sha256,
    service_cgroup, verify_fixture, verify_root_device,
};
use super::runtime::control;
use super::selection::{group_empty, wall};
use super::stock_runtime::{Closure, RUNC_SHA256};
use super::{
    DirectoryIdentity, InitGeneration, ReceiverPrincipal, ResourcePins, invalid, seccomp, zero,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use slice_campaign::controlled_builder_admission::direct_runc::{self as campaign, BASE};
use slice_campaign_identity::ControlledAttemptKey;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const POLICY_SOURCE_SHA256: &str =
    "3cbf794de53f4cbacc52de2410496faeba5e529a3ad7ac137399bb28a581bb25";
const UNIT_RECEIPT: &str = "prepared-custody.json";
const INTENT: &str = "preparation-intent.json";
const PASS: &str = "prepared-host.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    schema: u32,
    host_boot_id: String,
    administrator_reference: String,
    launcher_sha256: String,
    prebuild_document: String,
    prebuild_sha256: String,
    // Coordinate selection only; not an approval document or clock.
    approval_id: String,
    controller_pid: u32,
    controller_start_ticks: u64,
    principal: ReceiverPrincipal,
    receiver_reservation_reference: String,
    preparation_expires_at_ms: u64,
    loaded_apparmor_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IndependentPolicy {
    seccomp_conversion_sha256: String,
    seccomp: seccomp::Reference,
    device_pre_verifier_input_sha256: String,
}

impl Request {
    fn shape(&self) -> io::Result<()> {
        let text = |s: &str, max| {
            !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control)
        };
        if self.schema != 1
            || !text(&self.administrator_reference, 512)
            || !text(&self.approval_id, 256)
            || !text(&self.receiver_reservation_reference, 512)
            || !self.principal.valid()
            || self.controller_pid <= 1
            || self.controller_start_ticks == 0
            || !is_sha(&self.launcher_sha256)
            || !is_sha(&self.loaded_apparmor_sha256)
            || self.preparation_expires_at_ms <= wall()?
            || !is_sha(&self.prebuild_sha256)
            || crate::digest(self.prebuild_document.as_bytes()) != self.prebuild_sha256
        {
            return Err(invalid(
                "invalid or expired administrator preparation request",
            ));
        }
        Ok(())
    }

    fn controller(
        &self,
        attempt: &str,
    ) -> io::Result<(InitGeneration, PathBuf, DirectoryIdentity)> {
        let c = InitGeneration::observe(attempt, self.controller_pid)?;
        let path = membership(c.pid)?;
        let dir = DirectoryIdentity::observe(&group_file(&path)?)?;
        let status = fs::read_to_string(format!("/proc/{}/stat", c.pid))?;
        if c.boot_id != self.host_boot_id
            || c.start_ticks != self.controller_start_ticks
            || InitGeneration::observe(attempt, c.pid)? != c
            || !matches!(
                status
                    .rsplit_once(") ")
                    .and_then(|(_, s)| s.as_bytes().first()),
                Some(b'R' | b'S' | b'D' | b'T' | b't' | b'I')
            )
        {
            return Err(invalid(
                "controller selection is not the exact live Host generation",
            ));
        }
        // Cgroup identity is re-observed in the keeper view after preparation.
        Ok((c, path, dir))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CustodyIntent {
    schema: u32,
    attempt_id: String,
    administrator_request_sha256: String,
    launcher_sha256: String,
    preparer: InitGeneration,
    controller: InitGeneration,
    controller_teardown: PathBuf,
    backing: super::InputIdentity,
    reservation_sha256: String,
    preparation_expires_at_ms: u64,
    principal: ReceiverPrincipal,
    loaded_apparmor_sha256: String,
    policy: PolicyPin,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Custody {
    schema: u32,
    custody_intent_sha256: String,
    invocation_id: String,
    allocation: DirectoryIdentity,
    unmounted_root: DirectoryIdentity,
    resources: ResourcePins,
    placement: PlacementPin,
    policy: PolicyPin,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PreparedHost {
    schema: u32,
    status: String,
    host_boot_id: String,
    kernel: String,
    administrator_reference: String,
    administrator_request_sha256: String,
    approval_id: String,
    attempt_id: String,
    operation_id: String,
    task_sha256: String,
    task_byte_bound: usize,
    prebuild_sha256: String,
    reference: slice_campaign::CampaignRef,
    campaign_receipt: slice_campaign::OperationReceipt,
    launcher_sha256: String,
    launcher_path: PathBuf,
    launcher_dependencies: BTreeMap<String, String>,
    preparation_expires_at_ms: u64,
    unit: UnitReceipt,
    custody_sha256: String,
    custody: Custody,
    apparmor: serde_json::Value,
    policy_source_sha256: String,
    device_pre_verifier_input_sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UnitReceipt {
    name: String,
    invocation_id: String,
    main_pid: u32,
}

fn source_hash(path: &Path, name: &str, limit: u64, expected: &str) -> io::Result<Vec<u8>> {
    let bytes = read_private(&path.join(name), limit)?;
    if crate::digest(&bytes) != expected {
        return Err(invalid(format!("sealed preparation input {name} differs")));
    }
    Ok(bytes)
}

fn private_backing(file: &File) -> io::Result<()> {
    let m = file.metadata()?;
    if !m.is_file()
        || m.uid() != 0
        || m.gid() != 0
        || m.nlink() != 1
        || m.mode() & 0o7177 != 0
        || m.len() != IMAGE_LEN
        || hash(file, IMAGE_LEN)? != IMAGE_SHA256
    {
        return Err(invalid(
            "staged image custody/bytes differ from the reproduced fixture",
        ));
    }
    Ok(())
}

pub(super) fn prepare(staged: &Path, expected: &str) -> io::Result<()> {
    host::host_context(true)?;
    unsafe { libc::umask(0o077) };
    if !host::safe_path(staged) || !is_sha(expected) {
        return Err(invalid(
            "prepare-host requires a canonical private staging directory and exact request SHA-256",
        ));
    }
    protected(staged, 0o700)?;
    let raw = source_hash(staged, "prepare-request.json", 32 * 1024, expected)?;
    let request: Request = serde_json::from_slice(&raw)?;
    request.shape()?;
    if request.host_boot_id != host::boot_id()? {
        return Err(invalid(
            "preparation is not approved for the current Host boot",
        ));
    }
    let (launcher_path, launcher_dependencies) = host::launcher(&request.launcher_sha256)?;
    let base = Path::new(BASE);
    let host_parent = base.parent().unwrap();
    let var = protected(
        Path::new("/var/lib"),
        fs::metadata("/var/lib")?.mode() & 0o7777,
    )?;
    if fs_type(&var)? != 0xef53 {
        return Err(invalid(
            "existing Host storage is not the selected ext4 family",
        ));
    }
    let check_existing = |p: &Path, exact: Option<u32>| -> io::Result<()> {
        match fs::symlink_metadata(p) {
            Ok(m) => {
                let f = protected(p, exact.unwrap_or(m.mode() & 0o7777))?;
                if fs_type(&f)? != 0xef53 {
                    return Err(invalid(
                        "existing protected storage is not the selected ext4 family",
                    ));
                }
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    };
    check_existing(host_parent, None)?;
    check_existing(base, Some(0o700))?;
    host::require_absent(&base.join(INTENT))?;
    host::require_absent(&base.join("campaign"))?;
    campaign::check_host_preparation(
        &request.prebuild_sha256,
        request.prebuild_document.as_bytes(),
    )
    .map_err(invalid)?;
    request.controller(&"0".repeat(64))?;
    let system_slice = group_file(Path::new("/sys/fs/cgroup/system.slice"))?;
    if field_read(&system_slice, "cgroup.type")? != "domain\n" {
        return Err(invalid("system.slice is not a Host cgroup v2 domain"));
    }
    no_device_program(&system_slice)?;
    check_principal(request.principal, &request.receiver_reservation_reference)?;
    host::principal_readback(request.principal)?;
    let closure = Closure::open(RUNC_SHA256)?;
    // Use the accepted loaded policy-generation reader, not label text alone.
    let aa = AppArmor::pin(
        "docker-default",
        &request.loaded_apparmor_sha256,
        Instant::now() + Duration::from_secs(5),
    )?;
    let policy: IndependentPolicy = serde_json::from_slice(&source_hash(
        staged,
        "independent-policy.json",
        4096,
        POLICY_SOURCE_SHA256,
    )?)?;
    policy.seccomp.validate()?;
    if policy.seccomp_conversion_sha256 != STOCK_CONVERTED_SHA256
        || policy.device_pre_verifier_input_sha256 != kernel::DEVICE_INPUT_SHA256
    {
        return Err(invalid(
            "offline policy identities are not from the selected stock conversion",
        ));
    }
    let device = source_hash(staged, "device-input.raw", 512, kernel::DEVICE_INPUT_SHA256)?;
    kernel::check_device_source(&device)?;
    let preflight_cbpf = read_private(&staged.join("cbpf-reference.raw"), 32768)?;
    policy.seccomp.verify(&preflight_cbpf)?;
    source_hash(
        staged,
        "fixture-provenance.json",
        4096,
        FIXTURE_PROVENANCE_SHA256,
    )?;
    source_hash(
        staged,
        "startup-inventory.json",
        4 * 1024 * 1024,
        STARTUP_CLOSURE_SHA256,
    )?;
    let mut image = open(&staged.join("fixture.squashfs"), false)?;
    private_backing(&image)?;
    request.shape()?;

    // First durable allocation work. Never relax existing ancestors or
    // replace a prior fence; an uncertain partial attempt stays unavailable.
    host::private_existing_or_new(
        host_parent,
        fs::metadata(host_parent)
            .map(|m| m.mode() & 0o7777)
            .unwrap_or(0o700),
    )?;
    let base_dir = host::private_existing_or_new(base, 0o700)?;
    let lock = base.join("authorization.lock");
    match OpenOptions::new()
        .write(true)
        .mode(0o600)
        .create_new(true)
        .open(&lock)
    {
        Ok(mut f) => {
            f.write_all(b"work-engine direct-runc protected authority\n")?;
            f.sync_all()?;
            base_dir.sync_all()?;
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let fence = campaign::HostPreparation::lock(
        &request.prebuild_sha256,
        request.prebuild_document.as_bytes(),
    )
    .map_err(invalid)?;
    save_json(
        &base_dir,
        INTENT,
        &json!({"schema":1,"request_sha256":expected,
        "administrator_reference":request.administrator_reference,"host_boot_id":request.host_boot_id,
        "prebuild_sha256":request.prebuild_sha256,"approval_id":request.approval_id,
        "effect_scope":"preparation-only", "disposition":"no-retry-on-partial"}),
    )?;
    let after_intent = (|| {
        let device_ebpf_sha256 = kernel::device_reference(&device)?;
        let policy = PolicyPin {
            seccomp_conversion_sha256: policy.seccomp_conversion_sha256,
            seccomp: policy.seccomp,
            device_ebpf_sha256,
        };
        let campaign = fence
            .bootstrap(
                &request.prebuild_sha256,
                request.prebuild_document.as_bytes(),
            )
            .map_err(invalid)?;
        let (attempt_id, operation_id) =
            campaign::coordinates(&campaign.reference().root_id, &request.approval_id)
                .map_err(invalid)?;
        save_json(
            &base_dir,
            "preparation-coordinate.json",
            &json!({"attempt_id":attempt_id,"operation_id":operation_id,"reference":campaign.reference(),"receipt":campaign.receipt()}),
        )?;
        let (controller, controller_teardown, _) = request.controller(&attempt_id)?;
        let service = service_cgroup(&attempt_id)?;
        if service.starts_with(&controller_teardown) || controller_teardown.starts_with(&service) {
            return Err(invalid("controller teardown overlaps the surviving unit"));
        }
        host::require_absent(&service)?;
        let allocation = base.join(&attempt_id);
        let dir = host::subdir(&allocation, 0o700)?;
        host::subdir(&allocation.join("b"), 0o700)?;
        host::subdir(&allocation.join("b/rootfs"), 0o700)?;
        let output = host::subdir(&allocation.join("out"), 0o700)?;
        zero(unsafe {
            libc::fchown(
                output.as_raw_fd(),
                request.principal.uid,
                request.principal.gid,
            )
        })?;
        output.sync_all()?;
        let reservation_sha256 = save_json(
            &dir,
            "receiver-reservation.json",
            &Reservation {
                schema: 1,
                attempt_id: attempt_id.clone(),
                principal: request.principal,
                owner_reference: request.receiver_reservation_reference.clone(),
            },
        )?;

        let backing_path = allocation.join("root.squashfs");
        let mut dst = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(&backing_path)?;
        if io::copy(&mut (&mut image).take(IMAGE_LEN + 1), &mut dst)? != IMAGE_LEN {
            return Err(invalid("fixture copy length differs"));
        }
        dst.sync_all()?;
        drop(dst);
        let backing = open(&backing_path, false)?;
        let backing_identity = kernel::identity(&backing)?;
        save_json(
            &dir,
            "prepare-backing.json",
            &json!({"image_sha256":IMAGE_SHA256,"backing":backing_identity}),
        )?;
        if hash(&backing, IMAGE_LEN)? != IMAGE_SHA256 {
            return Err(invalid("staged backing bytes differ"));
        }
        kernel::seal_backing(&backing, &backing_path)?;
        immutable(&backing, backing_identity)?;
        backing.sync_all()?;
        dir.sync_all()?;

        let intent = CustodyIntent {
            schema: 1,
            attempt_id: attempt_id.clone(),
            administrator_request_sha256: expected.into(),
            launcher_sha256: request.launcher_sha256.clone(),
            preparer: InitGeneration::observe(&attempt_id, std::process::id())?,
            controller,
            controller_teardown,
            backing: backing_identity,
            reservation_sha256,
            preparation_expires_at_ms: request.preparation_expires_at_ms,
            principal: request.principal,
            loaded_apparmor_sha256: request.loaded_apparmor_sha256.clone(),
            policy,
        };
        let intent_sha = save_json(&dir, "prepare-custody-intent.json", &intent)?;
        fence
            .recheck(
                &request.prebuild_sha256,
                request.prebuild_document.as_bytes(),
            )
            .map_err(invalid)?;
        request.shape()?;
        // Journal intent before the one exact transient-unit start request.
        save_json(
            &dir,
            "prepare-unit-intent.json",
            &json!({"unit":host::service(&attempt_id)?,"intent_sha256":intent_sha}),
        )?;
        host::start_keeper(&attempt_id, &intent_sha, &launcher_path)?;
        let unit = host::unit(&attempt_id)?;
        let (custody, custody_sha256): (Custody, _) = get_json(&dir, UNIT_RECEIPT)?;
        if custody.schema != 1
            || custody.custody_intent_sha256 != intent_sha
            || custody.invocation_id != unit.invocation_id
            || custody.placement.mount_keeper.pid != unit.main_pid
            || custody.placement.controller != intent.controller
            || custody.placement.controller_teardown != intent.controller_teardown
            || custody.policy != intent.policy
            || custody.resources.principal != request.principal
            || custody.resources.loaded_apparmor_sha256 != request.loaded_apparmor_sha256
        {
            return Err(invalid(
                "prepared mount and placement readbacks cross the selected unit",
            ));
        }
        let _keeper_ns = custody.placement.keeper_namespace(&attempt_id)?;
        let host_root = allocation.join("b/rootfs");
        let outer_root = DirectoryIdentity::observe(&open(&host_root, true)?)?;
        let keeper_root = PathBuf::from(format!("/proc/{}/root", unit.main_pid))
            .join(host_root.strip_prefix("/").map_err(invalid)?);
        if outer_root.device != custody.unmounted_root.device
            || outer_root.inode != custody.unmounted_root.inode
            || DirectoryIdentity::observe(&open(&keeper_root, true)?)? != custody.resources.root
        {
            return Err(invalid(
                "prepared mount not isolated to the selected keeper view",
            ));
        }
        custody.placement.keeper_namespace(&attempt_id)?;
        request.controller(&attempt_id)?;
        closure.recheck()?;
        let apparmor = serde_json::to_value(aa.check(Instant::now() + Duration::from_secs(5))?)?;
        fence
            .recheck(
                &request.prebuild_sha256,
                request.prebuild_document.as_bytes(),
            )
            .map_err(invalid)?;
        request.shape()?;
        let prepared = PreparedHost {
            schema: 1,
            status: "prepared-no-launch-authority".into(),
            host_boot_id: request.host_boot_id.clone(),
            kernel: fs::read_to_string("/proc/sys/kernel/osrelease")?
                .trim_end()
                .into(),
            administrator_reference: request.administrator_reference.clone(),
            administrator_request_sha256: expected.into(),
            approval_id: request.approval_id.clone(),
            attempt_id,
            operation_id,
            task_sha256: crate::digest(super::receiver::PROMPT.as_bytes()),
            task_byte_bound: super::receiver::PROMPT.len(),
            prebuild_sha256: request.prebuild_sha256.clone(),
            reference: campaign.reference().clone(),
            campaign_receipt: campaign.receipt().clone(),
            launcher_sha256: request.launcher_sha256.clone(),
            launcher_path,
            launcher_dependencies,
            preparation_expires_at_ms: request.preparation_expires_at_ms,
            unit: UnitReceipt {
                name: unit.name,
                invocation_id: unit.invocation_id,
                main_pid: unit.main_pid,
            },
            custody_sha256,
            custody,
            apparmor,
            policy_source_sha256: POLICY_SOURCE_SHA256.into(),
            device_pre_verifier_input_sha256: kernel::DEVICE_INPUT_SHA256.into(),
        };
        let bytes = serde_json::to_vec(&prepared)?;
        let sha = save(&dir, PASS, &bytes)?;
        // The protected per-attempt record plus this one completion pointer
        // comprise PASS. Either alone may be a partial publication.
        save_json(
            &base_dir,
            "preparation-complete.json",
            &json!({"attempt_id":prepared.attempt_id,"prepared_host_sha256":sha,"request_sha256":expected}),
        )?;
        println!(
            "{}",
            json!({"status":prepared.status,"readback":allocation.join(PASS),"sha256":sha})
        );
        Ok(())
    })();
    if let Err(ref e) = after_intent {
        let error = e.to_string().chars().take(1024).collect::<String>();
        let held = save_json(
            &base_dir,
            "preparation-hold.json",
            &json!({"schema":1,"request_sha256":expected,"status":"hold-no-retry","error":error}),
        );
        if let Err(archive_error) = held {
            return Err(invalid(format!(
                "preparation outcome unresolved; inspect exact intent before action: {e}; HOLD record not durable: {archive_error}"
            )));
        }
    }
    after_intent
}

pub(super) fn keeper(attempt: &str, intent_sha: &str) -> io::Result<()> {
    // This internal mode does not trust argv or ambient environment to grant
    // custody. It can only continue the live preparation's protected intent.
    host::host_context(false)?;
    if !is_sha(attempt) || !is_sha(intent_sha) {
        return Err(invalid("invalid private preparation custody binding"));
    }
    let service = service_cgroup(attempt)?;
    let supervisor_cgroup = service.join("supervisor");
    let mount_keeper = InitGeneration::observe(attempt, std::process::id())?;
    let invocation_id = std::env::var("INVOCATION_ID")
        .ok()
        .filter(|s| host::is_invocation(s))
        .ok_or_else(|| invalid("preparation keeper must be systemd MainPID"))?;
    if membership(mount_keeper.pid)? != supervisor_cgroup {
        return Err(invalid(
            "preparation keeper outside reserved delegated subgroup",
        ));
    }
    let allocation = Path::new(BASE).join(attempt);
    let dir = protected(&allocation, 0o700)?;
    let (intent, sha): (CustodyIntent, _) = get_json(&dir, "prepare-custody-intent.json")?;
    if sha != intent_sha
        || intent.schema != 1
        || intent.attempt_id != attempt
        || intent.preparer.runtime_id != attempt
        || intent.preparer.boot_id != mount_keeper.boot_id
        || intent.controller.runtime_id != attempt
        || InitGeneration::observe(attempt, intent.preparer.pid)? != intent.preparer
        || intent.preparation_expires_at_ms <= wall()?
    {
        return Err(invalid(
            "preparation keeper intent changed or its owner is no longer current",
        ));
    }
    host::launcher(&intent.launcher_sha256)?;
    intent.policy.validate(STOCK_CONVERTED_SHA256)?;
    let mount_namespace = host::keeper_namespace()?;
    let dir_id = DirectoryIdentity::observe(&dir)?;
    host::verify_parent_mount_not_shared(dir_id.mount_id)?;

    let controller = intent.controller;
    let controller_teardown = intent.controller_teardown;
    if service.starts_with(&controller_teardown)
        || controller_teardown.starts_with(&service)
        || InitGeneration::observe(attempt, controller.pid)? != controller
        || membership(controller.pid)? != controller_teardown
    {
        return Err(invalid(
            "cannot bind the exact independent controller teardown leaf",
        ));
    }
    let teardown_dir = DirectoryIdentity::observe(&group_file(&controller_teardown)?)?;
    let supervisor = group_file(&supervisor_cgroup)?;
    if field_read(&supervisor, "cgroup.procs")? != format!("{}\n", mount_keeper.pid) {
        return Err(invalid(
            "preparation subgroup is not owned solely by its keeper",
        ));
    }
    let unit = host::delegation_root(attempt)?;
    enable_workload_controllers(&unit)?;
    let cli_cgroup = service.join(format!("cli-{attempt}"));
    let workload = service.join("workload");
    fs::create_dir(&cli_cgroup)?;
    fs::create_dir(&workload)?;
    let cli = group_file(&cli_cgroup)?;
    let workload = group_file(&workload)?;
    enable_workload_controllers(&workload)?;
    no_device_program(&workload)?;
    if !group_empty(&cli)? || !group_empty(&workload)? {
        return Err(invalid(
            "CLI/workload preparation groups are not fresh domains",
        ));
    }
    let placement = PlacementPin {
        controller,
        controller_teardown,
        teardown_dir,
        supervisor_cgroup,
        supervisor_dir: DirectoryIdentity::observe(&supervisor)?,
        mount_keeper,
        mount_namespace,
        cli_cgroup,
        cli_dir: DirectoryIdentity::observe(&cli)?,
        workload_parent: DirectoryIdentity::observe(&workload)?,
    };
    let bundle = allocation.join("b");
    host::verify_parent_mount_not_shared(
        DirectoryIdentity::observe(&protected(&bundle, 0o700)?)?.mount_id,
    )?;
    kernel::local_parent(&bundle)?;
    let root_path = bundle.join("rootfs");
    let unmounted_root = DirectoryIdentity::observe(&protected(&root_path, 0o700)?)?;
    let out = open(&allocation.join("out"), true)?;
    let m = out.metadata()?;
    if m.uid() != intent.principal.uid
        || m.gid() != intent.principal.gid
        || m.mode() & 0o7777 != 0o700
        || fs::read_dir(super::resources::fd_path(&out))?
            .next()
            .is_some()
    {
        return Err(invalid(
            "prepared output is not fresh for the exact reservation",
        ));
    }
    let output = DirectoryIdentity::observe(&out)?;
    let backing = open(&allocation.join("root.squashfs"), false)?;
    immutable(&backing, intent.backing)?;
    if hash(&backing, IMAGE_LEN)? != IMAGE_SHA256 {
        return Err(invalid("sealed backing bytes crossed"));
    }
    let device = kernel::Loop::configure(&backing, |n, rdev| {
        save_json(&dir, &format!("prepare-loop-{n}.json"),
        &json!({"loop_number":n,"loop_rdev":rdev,"backing":intent.backing,"phase":"configure-intended"})).map(|_| ())
    })?;
    save_json(
        &dir,
        "prepare-mount-intent.json",
        &json!({"target":root_path,"loop_number":device.number,"loop_rdev":device.rdev,"underlying":unmounted_root}),
    )?;
    let root = kernel::mount_root(&device.path, &root_path)?;
    let root_fd = open(&root_path, true)?;
    let root_receipt = RootReceipt {
        schema: 2,
        fixture_provenance_sha256: FIXTURE_PROVENANCE_SHA256.into(),
        startup_closure_sha256: STARTUP_CLOSURE_SHA256.into(),
        image_sha256: IMAGE_SHA256.into(),
        backing: intent.backing,
        reservation_sha256: intent.reservation_sha256,
        loop_number: device.number,
        loop_rdev: device.rdev,
        root: root.clone(),
        node_sha256: NODE_SHA256.into(),
        receiver_sha256: receiver_sha256(),
    };
    verify_root_device(&root_fd, &backing, &device.file, &root_receipt)?;
    let mountinfo = String::from_utf8(read_limit(
        File::open("/proc/self/mountinfo")?,
        1024 * 1024,
    )?)
    .map_err(invalid)?;
    prepared_mount(
        &mountinfo,
        root_path
            .to_str()
            .ok_or_else(|| invalid("invalid allocation path"))?,
        root.mount_id,
    )?;
    verify_fixture(&root_fd)?;
    let protected_root_receipt_sha256 = save_json(&dir, "prepared-root.json", &root_receipt)?;
    let receipt = Custody {
        schema: 1,
        custody_intent_sha256: sha,
        invocation_id,
        allocation: dir_id,
        unmounted_root,
        resources: ResourcePins {
            root,
            output,
            principal: intent.principal,
            fixture_provenance_sha256: FIXTURE_PROVENANCE_SHA256.into(),
            protected_root_receipt_sha256,
            startup_closure_sha256: STARTUP_CLOSURE_SHA256.into(),
            runc_executable_sha256: RUNC_SHA256.into(),
            loaded_apparmor_sha256: intent.loaded_apparmor_sha256,
        },
        placement,
        policy: intent.policy,
    };
    save_json(&dir, UNIT_RECEIPT, &receipt)?;
    // Only the namespace itself holds the prepared mount afterwards. These
    // FDs must not block the separately authorized ordinary unmount.
    drop((
        root_fd, device, backing, out, dir, unit, cli, workload, supervisor,
    ));
    host::notify_ready()?;
    // No socket/stdio commands. No automatic restart, lease renewal, stop or
    // cleanup; the lease fences new use but cannot kill in-flight settlement.
    loop {
        unsafe { libc::pause() };
    }
}

fn enable_workload_controllers(dir: &File) -> io::Result<()> {
    let available = field_read(dir, "cgroup.controllers")?;
    if !field_read(dir, "cgroup.procs")?.is_empty()
        || field_read(dir, "cgroup.type")? != "domain\n"
        || !["memory", "pids"]
            .iter()
            .all(|c| available.split_ascii_whitespace().any(|s| &s == c))
    {
        return Err(invalid(
            "memory/pids are not delegated to a fresh owned cgroup domain",
        ));
    }
    control(dir, "cgroup.subtree_control")?.write_all(b"+memory +pids")?;
    let effective = field_read(dir, "cgroup.subtree_control")?;
    if !["memory", "pids"]
        .iter()
        .all(|c| effective.split_ascii_whitespace().any(|s| &s == c))
    {
        return Err(invalid(
            "memory/pids not enabled at the selected workload boundary",
        ));
    }
    Ok(())
}

fn within_lease(now: u64, cleanup_until: u64, expiry: u64) -> bool {
    now < expiry && cleanup_until <= expiry
}

/// Join a subsequently approved Host selection to the completed preparation.
/// The readback cannot confer launch or disposal authority by itself.
pub(super) fn check_selection(
    attempt: &ControlledAttemptKey,
    resources: &ResourcePins,
    placement: &PlacementPin,
    policy: &PolicyPin,
    unmounted_root: &DirectoryIdentity,
    expected: &str,
    cleanup_until_ms: u64,
) -> io::Result<String> {
    let base = Path::new(BASE);
    let body = read_private(&base.join(&attempt.attempt_id).join(PASS), 128 * 1024)?;
    let readback: PreparedHost = serde_json::from_slice(&body)?;
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Complete {
        attempt_id: String,
        prepared_host_sha256: String,
        request_sha256: String,
    }
    let complete: Complete = serde_json::from_slice(&read_private(
        &base.join("preparation-complete.json"),
        4096,
    )?)?;
    host::require_absent(&base.join("preparation-hold.json"))?;
    if !is_sha(expected)
        || crate::digest(&body) != expected
        || complete.prepared_host_sha256 != expected
        || complete.attempt_id != attempt.attempt_id
        || complete.request_sha256 != readback.administrator_request_sha256
        || readback.schema != 1
        || readback.status != "prepared-no-launch-authority"
        || readback.host_boot_id != host::boot_id()?
        || readback.attempt_id != attempt.attempt_id
        || readback.operation_id != attempt.operation_id
        || readback.reference.root_id != attempt.root_id
        || readback.reference.identity != attempt.identity
        || readback.reference.revision != attempt.revision
        || readback.approval_id != attempt.approval_id
        || readback.task_sha256 != attempt.task_sha256
        || readback.task_byte_bound as u64 != attempt.task_byte_bound
        || &readback.custody.resources != resources
        || &readback.custody.placement != placement
        || &readback.custody.policy != policy
        || &readback.custody.unmounted_root != unmounted_root
        || readback.unit.main_pid != placement.mount_keeper.pid
        || readback.unit.name != host::service(&attempt.attempt_id)?
        || !within_lease(
            wall()?,
            cleanup_until_ms,
            readback.preparation_expires_at_ms,
        )
    {
        return Err(invalid(
            "execution selection lacks an exact current completed preparation",
        ));
    }
    let current = host::unit(&attempt.attempt_id)?;
    if current.invocation_id != readback.unit.invocation_id
        || current.main_pid != readback.unit.main_pid
    {
        return Err(invalid("transient preparation unit generation changed"));
    }
    placement.keeper_namespace(&attempt.attempt_id)?;
    Ok(readback.launcher_sha256)
}

pub(super) fn verify_launcher(expected: &str, principal: ReceiverPrincipal) -> io::Result<()> {
    host::launcher(expected)?;
    host::principal_readback(principal)
}

pub(super) fn runtime_host_context() -> io::Result<()> {
    host::host_context(true)
}

#[cfg(test)]
mod tests {
    #[test]
    fn preparation_is_not_an_execution_clock_and_covers_exact_cleanup_edge() {
        assert!(!super::within_lease(120, 125, 120));
        assert!(!super::within_lease(99, 121, 120));
        assert!(super::within_lease(99, 120, 120));
    }

    #[test]
    fn preparation_request_refuses_an_embedded_launch_schedule() {
        let mut request = serde_json::json!({
            "schema": 1, "host_boot_id": "fixture", "administrator_reference": "fixture",
            "launcher_sha256": "a".repeat(64), "prebuild_document": "{}",
            "prebuild_sha256": crate::digest(b"{}"), "approval_id": "fixture",
            "controller_pid": 122, "controller_start_ticks": 9,
            "principal": { "uid": 47600, "gid": 47601 },
            "receiver_reservation_reference": "fixture", "preparation_expires_at_ms": u64::MAX,
            "loaded_apparmor_sha256": "b".repeat(64)
        });
        assert!(
            serde_json::from_value::<super::Request>(request.clone())
                .unwrap()
                .shape()
                .is_ok()
        );
        request["schedule"] = serde_json::json!({});
        assert!(serde_json::from_value::<super::Request>(request).is_err());
    }

    #[test]
    #[ignore = "requires independently generated stock export artifacts; no kernel filter installation"]
    fn independent_stock_exports_match_runtime_verifier() {
        let source = std::path::PathBuf::from(std::env::var_os("WE_DIRECT_STOCK_EXPORT").unwrap());
        let raw = std::fs::read(source.join("independent-policy.json")).unwrap();
        assert_eq!(crate::digest(&raw), super::POLICY_SOURCE_SHA256);
        let policy: super::IndependentPolicy = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            policy.seccomp_conversion_sha256,
            super::STOCK_CONVERTED_SHA256
        );
        assert_eq!(
            policy.device_pre_verifier_input_sha256,
            super::kernel::DEVICE_INPUT_SHA256
        );
        for leaf in ["cbpf.first.raw", "cbpf.replay.raw"] {
            let mut bytes = std::fs::read(source.join(leaf)).unwrap();
            policy.seccomp.verify(&bytes).unwrap();
            *bytes.last_mut().unwrap() ^= 0x1;
            assert!(policy.seccomp.verify(&bytes).is_err());
        }
        let devices = std::fs::read(source.join("ebpf-input.first.raw")).unwrap();
        super::kernel::check_device_source(&devices).unwrap();
    }
}
