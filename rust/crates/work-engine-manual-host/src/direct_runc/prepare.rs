//! One private Host preparation transaction. No OCI/observer dispatch, enabled
//! config publication, approval, launch clock, workload cleanup, or replay.
pub(super) mod continuation;
mod host;
mod kernel;

use super::archive::{get_json, save, save_json};
use super::containment::field_read;
use super::observe::{PolicyPin, no_device_program};
use super::oci::{STOCK_CONVERTED_SHA256, governed_conversion_sha256};
use super::policy::AppArmor;
use super::resources::workspace_tool::{self as tool, ToolRoot};
use super::resources::{
    AttemptImage, NODE_SHA256, PlacementPin, Reservation, RootReceipt, check_prepared_loop,
    check_principal, fs_type, group_file, hash, immutable_image, is_sha, membership, open,
    prepared_mount, protected, read_private, service_cgroup, verify_fixture, verify_root_device,
};
use super::runtime::control;
use super::selection::{Selection, group_empty, wall};
use super::stock_runtime::{Closure, RUNC_SHA256, governed_sha256, v153};
use super::{
    DirectoryIdentity, InitGeneration, ReceiverPrincipal, ResourcePins, invalid, seccomp, zero,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use slice_campaign::controlled_builder_admission::direct_runc::{
    self as campaign, BASE, DeploymentScope, PreparedLoop,
};
use slice_campaign_identity::ControlledAttemptKey;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const POLICY_SOURCE_SHA256: &str =
    "3cbf794de53f4cbacc52de2410496faeba5e529a3ad7ac137399bb28a581bb25";
const A11H_POLICY_SOURCE_SHA256: &str =
    "27962535b1f308a4f000c29e0a87701d6acf72de4fd05be2830cbeffe39d9c77";
const A11H_STAGE: &str = "/var/lib/work-engine/a11h-stage";
const A11H_LAUNCHER: &str = "/usr/local/libexec/work-engine-a11h/work-engine-direct-runc-experiment";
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
    workspace_tool_provenance_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IndependentPolicy {
    seccomp_conversion_sha256: String,
    seccomp: seccomp::Reference,
    device_pre_verifier_input_sha256: String,
}

impl Request {
    fn is_hosted(&self) -> bool {
        matches!(self.schema, 2 | 3)
    }

    fn shape(&self) -> io::Result<()> {
        self.shape_for_scope(DeploymentScope::Legacy)
    }

    fn shape_for_scope(&self, scope: DeploymentScope) -> io::Result<()> {
        let text = |s: &str, max| {
            !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control)
        };
        if !matches!(
            (
                scope,
                self.schema,
                self.workspace_tool_provenance_sha256.as_deref()
            ),
            (DeploymentScope::Legacy, 1, None)
                | (DeploymentScope::Legacy, 2, Some(tool::PROVENANCE_SHA256))
                | (DeploymentScope::A11h, 3, Some(tool::PROVENANCE_SHA256))
        ) || !text(&self.administrator_reference, 512)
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
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_tool_backing: Option<super::InputIdentity>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_tool_root: Option<ToolRoot>,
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

fn private_backing(file: &File, len: u64, sha256: &str) -> io::Result<()> {
    let m = file.metadata()?;
    if !m.is_file()
        || m.uid() != 0
        || m.gid() != 0
        || m.nlink() != 1
        || m.mode() & 0o7177 != 0
        || m.len() != len
        || hash(file, len)? != sha256
    {
        return Err(invalid(
            "staged image custody/bytes differ from the reproduced fixture",
        ));
    }
    Ok(())
}

fn copy_backing(
    dir: &File,
    path: &Path,
    journal: &str,
    input: &mut File,
    len: u64,
    sha256: &str,
) -> io::Result<super::InputIdentity> {
    let mut dst = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(path)?;
    if io::copy(&mut input.take(len + 1), &mut dst)? != len {
        return Err(invalid("fixture copy length differs"));
    }
    dst.sync_all()?;
    drop(dst);
    let backing = open(path, false)?;
    let identity = kernel::identity(&backing)?;
    save_json(
        dir,
        journal,
        &json!({"image_sha256":sha256,"backing":identity}),
    )?;
    if hash(&backing, len)? != sha256 {
        return Err(invalid("staged backing bytes differ"));
    }
    kernel::seal_backing(&backing, path)?;
    immutable_image(&backing, identity, len)?;
    backing.sync_all()?;
    dir.sync_all()?;
    Ok(identity)
}

pub(super) fn prepare(scope: DeploymentScope, staged: &Path, expected: &str) -> io::Result<()> {
    if scope == DeploymentScope::A11h && staged.as_os_str() != A11H_STAGE {
        return Err(invalid("A11h requires its exact sealed staging directory"));
    }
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
    request.shape_for_scope(scope)?;
    if scope == DeploymentScope::A11h {
        campaign::check_host_preparation(scope, &request.prebuild_sha256, request.prebuild_document.as_bytes()).map_err(invalid)?;
    }
    if request.host_boot_id != host::boot_id()? {
        return Err(invalid(
            "preparation is not approved for the current Host boot",
        ));
    }
    let (launcher_path, launcher_dependencies) = scoped_launcher(scope, &request.launcher_sha256)?;
    let base = Path::new(scope.base());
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
    if scope == DeploymentScope::Legacy {
        campaign::check_host_preparation(scope, &request.prebuild_sha256, request.prebuild_document.as_bytes()).map_err(invalid)?;
    }
    request.controller(&"0".repeat(64))?;
    let system_slice = group_file(Path::new("/sys/fs/cgroup/system.slice"))?;
    if field_read(&system_slice, "cgroup.type")? != "domain\n" {
        return Err(invalid("system.slice is not a Host cgroup v2 domain"));
    }
    no_device_program(&system_slice)?;
    check_principal(request.principal, &request.receiver_reservation_reference)?;
    host::principal_readback(request.principal)?;
    let closure = Closure::open_governed(scope, governed_sha256(scope))?;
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
        policy_source_sha256(scope),
    )?)?;
    policy.seccomp.validate()?;
    if scope == DeploymentScope::A11h {
        v153::check_policy(&policy.seccomp_conversion_sha256, &policy.seccomp, &policy.device_pre_verifier_input_sha256)?;
    }
    if policy.seccomp_conversion_sha256 != governed_conversion_sha256(scope)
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
    let image = AttemptImage::selected(request.is_hosted());
    source_hash(staged, image.provenance.0, 4096, image.provenance.1)?;
    source_hash(
        staged,
        image.inventory.0,
        4 * 1024 * 1024,
        image.inventory.1,
    )?;
    let mut image_source = open(&staged.join(image.source), false)?;
    private_backing(&image_source, image.len, image.sha256)?;
    let mut workspace_tool_source = if request.is_hosted() {
        source_hash(
            staged,
            tool::INPUT_PROVENANCE,
            64 * 1024,
            tool::PROVENANCE_SHA256,
        )?;
        source_hash(
            staged,
            tool::INPUT_INVENTORY,
            tool::INVENTORY_LEN,
            tool::INVENTORY_SHA256,
        )?;
        let input = open(&staged.join(tool::INPUT_IMAGE), false)?;
        private_backing(&input, tool::IMAGE_LEN, tool::IMAGE_SHA256)?;
        Some(input)
    } else {
        None
    };
    request.shape_for_scope(scope)?;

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
        scope,
        &request.prebuild_sha256,
        request.prebuild_document.as_bytes(),
    )
    .map_err(invalid)?;
    save_json(
        &base_dir,
        INTENT,
        &json!({"schema":request.schema,"request_sha256":expected,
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

        let backing_identity = copy_backing(
            &dir,
            &allocation.join("root.squashfs"),
            "prepare-backing.json",
            &mut image_source,
            image.len,
            image.sha256,
        )?;
        let workspace_tool_backing = if let Some(input) = &mut workspace_tool_source {
            let slot = allocation.join(super::oci::workspace_tool::SLOT);
            host::subdir(&slot, 0o700)?;
            host::subdir(&slot.join("b"), 0o700)?;
            host::subdir(&tool::target(&allocation), 0o700)?;
            let id = copy_backing(
                &dir,
                &allocation.join(tool::BACKING),
                "prepare-tool-backing.json",
                input,
                tool::IMAGE_LEN,
                tool::IMAGE_SHA256,
            )?;
            if id == backing_identity {
                return Err(invalid("workspace tool shares the receiver backing"));
            }
            Some(id)
        } else {
            None
        };

        let intent = CustodyIntent {
            schema: request.schema,
            attempt_id: attempt_id.clone(),
            administrator_request_sha256: expected.into(),
            launcher_sha256: request.launcher_sha256.clone(),
            preparer: InitGeneration::observe(&attempt_id, std::process::id())?,
            controller,
            controller_teardown,
            backing: backing_identity,
            workspace_tool_backing,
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
        request.shape_for_scope(scope)?;
        // Journal intent before the one exact transient-unit start request.
        save_json(
            &dir,
            "prepare-unit-intent.json",
            &json!({"unit":host::service(&attempt_id)?,"intent_sha256":intent_sha}),
        )?;
        host::start_keeper(
            &attempt_id,
            &intent_sha,
            &launcher_path,
            "__prepare-custody",
            request.is_hosted(),
            scope,
        )?;
        let (unit, custody, custody_sha256) =
            verified_custody(&allocation, &dir, &attempt_id, &intent_sha, &intent)?;
        request.controller(&attempt_id)?;
        closure.recheck()?;
        let apparmor = serde_json::to_value(aa.check(Instant::now() + Duration::from_secs(5))?)?;
        fence
            .recheck(
                &request.prebuild_sha256,
                request.prebuild_document.as_bytes(),
            )
            .map_err(invalid)?;
        request.shape_for_scope(scope)?;
        let prepared = prepared_readback(
            &request,
            expected,
            Coordinates {
                attempt_id,
                operation_id,
                reference: campaign.reference().clone(),
                receipt: campaign.receipt().clone(),
            },
            (launcher_path, launcher_dependencies),
            (unit, custody, custody_sha256),
            apparmor,
        )?;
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Coordinates {
    attempt_id: String,
    operation_id: String,
    reference: slice_campaign::CampaignRef,
    receipt: slice_campaign::OperationReceipt,
}

fn verified_custody(
    allocation: &Path,
    dir: &File,
    attempt_id: &str,
    intent_sha: &str,
    intent: &CustodyIntent,
) -> io::Result<(host::Unit, Custody, String)> {
    use super::preflight_trace::step;
    let unit = step("keeper.systemd-custody-show", || host::unit(attempt_id))?;
    let (custody, custody_sha256): (Custody, _) = get_json(dir, UNIT_RECEIPT)?;
    if custody.schema != intent.schema
        || !AttemptImage::selected(matches!(intent.schema, 2 | 3)).matches_pins(&custody.resources)
        || custody.custody_intent_sha256 != intent_sha
        || custody.invocation_id != unit.invocation_id
        || custody.placement.mount_keeper.pid != unit.main_pid
        || custody.placement.controller != intent.controller
        || custody.placement.controller_teardown != intent.controller_teardown
        || custody.policy != intent.policy
        || custody.resources.principal != intent.principal
        || custody.resources.loaded_apparmor_sha256 != intent.loaded_apparmor_sha256
    {
        return Err(invalid(
            "prepared mount and placement readbacks cross the selected unit",
        ));
    }
    let _keeper_ns = custody.placement.keeper_namespace(attempt_id)?;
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
    if custody.workspace_tool_root.as_ref().map(|r| r.backing) != intent.workspace_tool_backing {
        return Err(invalid(
            "prepared workspace-tool backing crosses the exact keeper intent",
        ));
    }
    // Custody schema 3 is the A11h-only keeper route. Legacy continuation
    // uses schema 1 and the original loop readback rules.
    let scope = if intent.schema == 3 { DeploymentScope::A11h } else { DeploymentScope::Legacy };
    check_receiver_loop_receipt(scope, dir, &custody.resources, Some(intent.backing))?;
    if let Some(root) = &custody.workspace_tool_root {
        root.check_selection(scope, &custody.resources)?;
        root.check_admin_views(allocation, unit.main_pid)?;
    }
    custody.placement.keeper_namespace(attempt_id)?;
    Ok((unit, custody, custody_sha256))
}

fn check_receiver_loop_receipt(
    scope: DeploymentScope,
    dir: &File,
    resources: &ResourcePins,
    backing: Option<super::InputIdentity>,
) -> io::Result<()> {
    if scope == DeploymentScope::A11h {
        let (receipt, sha): (RootReceipt, _) = get_json(dir, "prepared-root.json")?;
        if sha != resources.protected_root_receipt_sha256
            || receipt.root != resources.root
            || backing.is_some_and(|expected| receipt.backing != expected)
        {
            return Err(invalid("A11h receiver receipt crosses prepared custody"));
        }
        check_prepared_loop(scope, PreparedLoop::Receiver, receipt.loop_number, receipt.loop_rdev)?;
        if receipt.loop_rdev != receipt.root.device {
            return Err(invalid("A11h receiver mount crosses the exact loop receipt"));
        }
    }
    Ok(())
}

fn prepared_readback(
    request: &Request,
    expected: &str,
    coordinates: Coordinates,
    (launcher_path, launcher_dependencies): (PathBuf, BTreeMap<String, String>),
    (unit, custody, custody_sha256): (host::Unit, Custody, String),
    apparmor: serde_json::Value,
) -> io::Result<PreparedHost> {
    let (task_sha256, task_byte_bound) = if request.is_hosted() {
        (
            super::receiver::HOSTED_TASK_SHA256.into(),
            super::receiver::HOSTED_TASK_BYTES as usize,
        )
    } else {
        (
            crate::digest(super::receiver::PROMPT.as_bytes()),
            super::receiver::PROMPT.len(),
        )
    };
    Ok(PreparedHost {
        schema: request.schema,
        status: "prepared-no-launch-authority".into(),
        host_boot_id: request.host_boot_id.clone(),
        kernel: fs::read_to_string("/proc/sys/kernel/osrelease")?
            .trim_end()
            .into(),
        administrator_reference: request.administrator_reference.clone(),
        administrator_request_sha256: expected.into(),
        approval_id: request.approval_id.clone(),
        attempt_id: coordinates.attempt_id,
        operation_id: coordinates.operation_id,
        task_sha256,
        task_byte_bound,
        prebuild_sha256: request.prebuild_sha256.clone(),
        reference: coordinates.reference,
        campaign_receipt: coordinates.receipt,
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
        policy_source_sha256: policy_source_sha256(if request.schema == 3 { DeploymentScope::A11h } else { DeploymentScope::Legacy }).into(),
        device_pre_verifier_input_sha256: kernel::DEVICE_INPUT_SHA256.into(),
    })
}

fn prepared_mount_rows<'a>(raw: &'a str, target: &str, mount_id: u64) -> Vec<&'a str> {
    let needle = mount_id.to_string();
    let fields = |row: &'a str| -> Vec<&'a str> { row.split_ascii_whitespace().take(5).collect() };
    let selected = |f: &[&str]| {
        f.first() == Some(&needle.as_str())
            || f.get(4).is_some_and(|p| {
                *p == target
                    || p.strip_prefix(target)
                        .is_some_and(|tail| tail.starts_with('/'))
            })
    };
    let parents: std::collections::BTreeSet<_> = raw
        .split_terminator('\n')
        .map(fields)
        .filter(|f| selected(f))
        .filter_map(|f| f.get(1).copied())
        .collect();
    raw.split_terminator('\n')
        .filter(|row| {
            let f = fields(row);
            selected(&f) || f.first().is_some_and(|id| parents.contains(id)) || !row.contains(" - ")
        })
        .collect()
}

fn record_mount_refusal(
    dir: &File,
    checkpoint: &str,
    invocation_id: &str,
    mount_id: u64,
    reason: &str,
    rows: &[&str],
) -> io::Error {
    match save_json(
        dir,
        "prepare-mount-refusal.json",
        &json!({
            "schema":1, "checkpoint":checkpoint, "invocation_id":invocation_id,
            "keeper_pid":std::process::id(), "mount_id":mount_id, "error":reason,
            "mountinfo_rows":rows,
        }),
    ) {
        Ok(sha) => invalid(format!("{reason}; prepare-mount-refusal.json sha256={sha}")),
        Err(e) => invalid(format!(
            "{reason}; exact mountinfo refusal archive failed: {e}"
        )),
    }
}

pub(super) fn keeper(scope: DeploymentScope, attempt: &str, intent_sha: &str, continued: bool) -> io::Result<()> {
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
    let allocation = Path::new(scope.base()).join(attempt);
    let dir = protected(&allocation, 0o700)?;
    let leaf = if continued {
        continuation::CUSTODY_INTENT
    } else {
        "prepare-custody-intent.json"
    };
    let (intent, sha): (CustodyIntent, _) = get_json(&dir, leaf)?;
    if continued {
        continuation::check_keeper_intent(&dir, attempt, intent_sha, &intent)?;
    }
    if sha != intent_sha
        || !matches!((scope, continued, intent.schema),
            (DeploymentScope::Legacy, true, 1) | (DeploymentScope::Legacy, false, 1 | 2)
                | (DeploymentScope::A11h, false, 3))
        || intent.workspace_tool_backing.is_some() != matches!(intent.schema, 2 | 3)
        || intent.workspace_tool_backing == Some(intent.backing)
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
    scoped_launcher(scope, &intent.launcher_sha256)?;
    intent.policy.validate(governed_conversion_sha256(scope))?;
    if scope == DeploymentScope::A11h {
        v153::check_policy(&intent.policy.seccomp_conversion_sha256, &intent.policy.seccomp, kernel::DEVICE_INPUT_SHA256)?;
    }
    let mount_namespace = host::keeper_namespace()?;
    let dir_id = DirectoryIdentity::observe(&dir)?;
    host::verify_parent_mount_not_shared(
        &dir,
        dir_id.mount_id,
        "allocation-parent",
        &invocation_id,
    )?;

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
    let hosted = matches!(intent.schema, 2 | 3);
    let unit = host::delegation_root(attempt)?;
    enable_workload_controllers(&unit, hosted)?;
    let cli_cgroup = service.join(format!("cli-{attempt}"));
    let workload = service.join("workload");
    fs::create_dir(&cli_cgroup)?;
    fs::create_dir(&workload)?;
    let cli = group_file(&cli_cgroup)?;
    let workload = group_file(&workload)?;
    enable_workload_controllers(&workload, hosted)?;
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
        &dir,
        DirectoryIdentity::observe(&protected(&bundle, 0o700)?)?.mount_id,
        "bundle-parent",
        &invocation_id,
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
    let image = AttemptImage::selected(hosted);
    let backing = open(&allocation.join("root.squashfs"), false)?;
    immutable_image(&backing, intent.backing, image.len)?;
    if hash(&backing, image.len)? != image.sha256 {
        return Err(invalid("sealed backing bytes crossed"));
    }
    let device = kernel::Loop::configure_for(scope, PreparedLoop::Receiver, &backing, |n, rdev| {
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
        schema: image.root_schema,
        fixture_provenance_sha256: image.provenance.1.into(),
        startup_closure_sha256: image.inventory.1.into(),
        image_sha256: image.sha256.into(),
        backing: intent.backing,
        reservation_sha256: intent.reservation_sha256,
        loop_number: device.number,
        loop_rdev: device.rdev,
        root: root.clone(),
        node_sha256: NODE_SHA256.into(),
        receiver_sha256: image.receiver.into(),
    };
    verify_root_device(&root_fd, &backing, &device.file, &root_receipt)?;
    let mountinfo = host::mountinfo()?;
    let target = root_path
        .to_str()
        .ok_or_else(|| invalid("invalid allocation path"))?;
    if let Err(error) = prepared_mount(&mountinfo, target, root.mount_id) {
        // Retain the selected target, any conflicting nested/overlaid rows,
        // and their direct parent rows from this same kernel observation.
        let rows = prepared_mount_rows(&mountinfo, target, root.mount_id);
        return Err(record_mount_refusal(
            &dir,
            "prepared-root",
            &invocation_id,
            root.mount_id,
            &error.to_string(),
            &rows,
        ));
    }
    verify_fixture(&root_fd, hosted)?;
    let protected_root_receipt_sha256 = save_json(&dir, "prepared-root.json", &root_receipt)?;
    let workspace_tool_root = intent
        .workspace_tool_backing
        .map(|backing| mount_workspace_tool(scope, &allocation, &dir, &invocation_id, backing))
        .transpose()?;
    let receipt = Custody {
        schema: intent.schema,
        custody_intent_sha256: sha,
        invocation_id,
        allocation: dir_id,
        unmounted_root,
        resources: ResourcePins {
            root,
            output,
            principal: intent.principal,
            fixture_provenance_sha256: image.provenance.1.into(),
            protected_root_receipt_sha256,
            startup_closure_sha256: image.inventory.1.into(),
            runc_executable_sha256: governed_sha256(scope).into(),
            loaded_apparmor_sha256: intent.loaded_apparmor_sha256,
        },
        workspace_tool_root,
        placement,
        policy: intent.policy,
    };
    if let Some(root) = &receipt.workspace_tool_root {
        root.check_selection(scope, &receipt.resources)?;
    }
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

fn mount_workspace_tool(
    scope: DeploymentScope,
    allocation: &Path,
    dir: &File,
    invocation: &str,
    backing_id: super::InputIdentity,
) -> io::Result<ToolRoot> {
    let path = tool::target(allocation);
    let bundle = path
        .parent()
        .ok_or_else(|| invalid("invalid workspace-tool bundle"))?;
    host::verify_parent_mount_not_shared(
        dir,
        DirectoryIdentity::observe(&protected(bundle, 0o700)?)?.mount_id,
        "tool-bundle-parent",
        invocation,
    )?;
    kernel::local_parent(bundle)?;
    let unmounted = DirectoryIdentity::observe(&protected(&path, 0o700)?)?;
    let backing = open(&allocation.join(tool::BACKING), false)?;
    immutable_image(&backing, backing_id, tool::IMAGE_LEN)?;
    if hash(&backing, tool::IMAGE_LEN)? != tool::IMAGE_SHA256 {
        return Err(invalid("sealed workspace-tool backing bytes crossed"));
    }
    let device = kernel::Loop::configure_for(scope, PreparedLoop::WorkspaceTool, &backing, |n, rdev| {
        save_json(dir, &format!("prepare-tool-loop-{n}.json"),
            &json!({"loop_number":n,"loop_rdev":rdev,"backing":backing_id,"phase":"configure-intended"})).map(|_| ())
    })?;
    save_json(
        dir,
        "prepare-tool-mount-intent.json",
        &json!({"target":path,"loop_number":device.number,"loop_rdev":device.rdev,"underlying":unmounted}),
    )?;
    let root = kernel::mount_root(&device.path, &path)?;
    let receipt = ToolRoot::measured(backing_id, device.number, device.rdev, root, unmounted);
    receipt.check_keeper_view(scope, allocation)?;
    Ok(receipt)
}

fn enable_workload_controllers(dir: &File, hosted: bool) -> io::Result<()> {
    let required: &[&str] = if hosted {
        &["memory", "pids", "cpu"]
    } else {
        &["memory", "pids"]
    };
    let has = |raw: &str| {
        required
            .iter()
            .all(|&c| raw.split_ascii_whitespace().any(|s| s == c))
    };
    if !field_read(dir, "cgroup.procs")?.is_empty()
        || field_read(dir, "cgroup.type")? != "domain\n"
        || !has(&field_read(dir, "cgroup.controllers")?)
    {
        return Err(invalid(
            "required controllers are not delegated to a fresh owned cgroup domain",
        ));
    }
    let controls: &[u8] = if hosted {
        b"+memory +pids +cpu"
    } else {
        b"+memory +pids"
    };
    control(dir, "cgroup.subtree_control")?.write_all(controls)?;
    if !has(&field_read(dir, "cgroup.subtree_control")?) {
        return Err(invalid(
            "required controllers not enabled at the selected workload boundary",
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
    selected: &Selection,
    prebuild_sha256: &str,
    expected: &str,
    continuation: Option<&continuation::ExecutionBasis>,
) -> io::Result<String> {
    let scope = selected.scope();
    let base = Path::new(scope.base());
    let allocation = base.join(&attempt.attempt_id);
    protected(base, 0o700)?;
    let dir = protected(&allocation, 0o700)?;
    let (readback, launcher) = if let Some(basis) = continuation {
        basis.check(base, &allocation, &dir, expected)?
    } else {
        let body = source_hash(&allocation, PASS, 128 * 1024, expected)?;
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
        if complete.prepared_host_sha256 != expected
            || complete.attempt_id != attempt.attempt_id
            || complete.request_sha256 != readback.administrator_request_sha256
        {
            return Err(invalid("crossed original preparation completion pointer"));
        }
        let sha = readback.launcher_sha256.clone();
        (readback, sha)
    };
    let placement = &selected.placement;
    let hosted = selected.hosted_job_sha256().is_some();
    let expected_schema = match (scope, hosted) {
        (DeploymentScope::Legacy, false) => 1,
        (DeploymentScope::Legacy, true) => 2,
        (DeploymentScope::A11h, true) => 3,
        _ => return Err(invalid("A11h does not admit a legacy preparation")),
    };
    if readback.schema != expected_schema
        || readback.custody.schema != expected_schema
        || !AttemptImage::selected(hosted).matches_pins(&readback.custody.resources)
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
        || readback.prebuild_sha256 != prebuild_sha256
        || readback.custody.resources != selected.resources
        || &readback.custody.placement != placement
        || readback.custody.policy != selected.policy
        || (scope == DeploymentScope::A11h && (readback.launcher_path.as_os_str() != A11H_LAUNCHER
            || readback.policy_source_sha256 != policy_source_sha256(scope)
            || readback.device_pre_verifier_input_sha256 != kernel::DEVICE_INPUT_SHA256))
        || readback.custody.unmounted_root != selected.unmounted_root
        || readback.custody.workspace_tool_root != selected.workspace_tool_root
        || readback.unit.main_pid != placement.mount_keeper.pid
        || readback.unit.name != host::service(&attempt.attempt_id)?
        || !within_lease(
            wall()?,
            selected.schedule().cleanup_until_ms,
            readback.preparation_expires_at_ms,
        )
    {
        return Err(invalid(
            "execution selection lacks an exact current completed preparation",
        ));
    }
    check_receiver_loop_receipt(scope, &dir, &readback.custody.resources, None)?;
    use super::preflight_trace::step;
    let current = step("keeper.systemd-generation-recheck", || {
        host::unit(&attempt.attempt_id)
    })?;
    if current.invocation_id != readback.unit.invocation_id
        || current.main_pid != readback.unit.main_pid
    {
        return Err(invalid("transient preparation unit generation changed"));
    }
    step("keeper.namespace-recheck", || {
        placement.keeper_namespace(&attempt.attempt_id)
    })?;
    if let Some(root) = &selected.workspace_tool_root {
        root.check_admin_views(&allocation, current.main_pid)?;
        placement.keeper_namespace(&attempt.attempt_id)?;
    }
    Ok(launcher)
}

pub(super) fn retained_campaign_receipt() -> io::Result<slice_campaign::OperationReceipt> {
    let base = protected(Path::new(BASE), 0o700)?;
    let (coord, _): (Coordinates, _) = get_json(&base, "preparation-coordinate.json")?;
    Ok(coord.receipt)
}

fn policy_source_sha256(scope: DeploymentScope) -> &'static str {
    match scope {
        DeploymentScope::Legacy => POLICY_SOURCE_SHA256,
        DeploymentScope::A11h => A11H_POLICY_SOURCE_SHA256,
    }
}

fn scoped_launcher(scope: DeploymentScope, expected: &str) -> io::Result<(PathBuf, BTreeMap<String, String>)> {
    if scope == DeploymentScope::A11h && fs::read_link("/proc/self/exe")?.as_os_str() != A11H_LAUNCHER {
        return Err(invalid("A11h launcher installation crossed"));
    }
    host::launcher(expected)
}

pub(super) fn verify_launcher(scope: DeploymentScope, expected: &str, principal: ReceiverPrincipal) -> io::Result<()> {
    scoped_launcher(scope, expected)?;
    host::principal_readback(principal)
}

pub(super) fn runtime_host_context() -> io::Result<()> {
    host::host_context(true)
}

pub(super) fn diagnostic_host_context() -> io::Result<()> {
    host::host_context(false)
}

pub(super) fn diagnostic_principal_readback(principal: ReceiverPrincipal) -> io::Result<()> {
    host::principal_readback(principal)
}

pub(super) fn diagnostic_device_reference(input: &[u8]) -> io::Result<String> {
    kernel::device_reference(input)
}

fn duplicate_preparation_fd(fd: i32) -> io::Result<File> {
    // SAFETY: fcntl only reads the supplied descriptor number. A successful
    // duplicate is a new owned descriptor, independent of inherited custody.
    let owned = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if owned < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(owned) })
}

fn backing_mount_id(file: &File) -> io::Result<u64> {
    fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse::<u64>().ok())
        .filter(|&id| id > 0)
        .ok_or_else(|| invalid("backing mount identity absent"))
}

fn with_diagnostic_backing<T>(
    allocation: &DirectoryIdentity,
    held: &File,
    visible: &File,
    mount_id: impl Fn(&File) -> io::Result<u64>,
    seal: impl FnOnce(&File) -> io::Result<T>,
) -> io::Result<T> {
    if mount_id(held)? != allocation.mount_id
        || mount_id(visible)? != allocation.mount_id
        || kernel::identity(held)? != kernel::identity(visible)?
    {
        return Err(invalid(
            "backing is not the retained inode on the allocation mount",
        ));
    }
    seal(held)
}

/// Only the fresh, protected diagnostic image in the private keeper's mount
/// namespace. No grant publication, cgroup effect, runtime or rollback.
pub(super) fn diagnostic_mount(id: &str, allocation_fd: i32, backing_fd: i32) -> io::Result<()> {
    use super::resources::{self, DIAGNOSTIC_IMAGE_LEN, DIAGNOSTIC_IMAGE_SHA256};
    host::host_context(false)?;
    if allocation_fd == backing_fd {
        return Err(invalid("preparation descriptors must be distinct"));
    }
    let allocation = duplicate_preparation_fd(allocation_fd)?;
    let backing = duplicate_preparation_fd(backing_fd)?;
    let allocation_identity = DirectoryIdentity::observe(&allocation)?;
    let visible = super::diagnostic::custody::open_allocation(id)?;
    if DirectoryIdentity::observe(&visible)? != allocation_identity {
        return Err(invalid("retained diagnostic allocation changed"));
    }
    for name in ["diagnostic-cleanup.json", "diagnostic-selection.json"] {
        if !super::archive::absent(&allocation, name)? {
            return Err(invalid(
                "cannot prepare already commissioned diagnostic scratch",
            ));
        }
    }
    let dir = Path::new(super::oci::DIAGNOSTIC_ALLOCATION_BASE).join(id);
    resources::protected(&dir.join("b"), 0o700)?;
    let target = dir.join("b/rootfs");
    let mountpoint = resources::protected(&target, 0o700)?;
    let unmounted_root = DirectoryIdentity::observe(&mountpoint)?;
    if unmounted_root.mount_id != allocation_identity.mount_id
        || fs::read_dir(resources::fd_path(&mountpoint))?
            .next()
            .transpose()?
            .is_some()
    {
        return Err(invalid(
            "diagnostic root mountpoint is not the fresh empty allocation child",
        ));
    }
    let backing_path = resources::fd_path(&allocation).join("root.squashfs");
    let current_backing = resources::open(&backing_path, false)?;
    with_diagnostic_backing(
        &allocation_identity,
        &backing,
        &current_backing,
        backing_mount_id,
        |file| {
            if file.metadata()?.len() != DIAGNOSTIC_IMAGE_LEN
                || resources::hash(file, DIAGNOSTIC_IMAGE_LEN)? != DIAGNOSTIC_IMAGE_SHA256
            {
                return Err(invalid("not the exact sealed diagnostic image"));
            }
            kernel::seal_backing(file, &backing_path)
        },
    )?;
    let loop_dev = kernel::Loop::configure(&backing, |_, _| Ok(()))?;
    let root = kernel::mount_root(&loop_dev.path, &target)?;
    let raw = resources::read_limit(File::open("/proc/self/mountinfo")?, 1024 * 1024)?;
    resources::prepared_mount(
        std::str::from_utf8(&raw).map_err(invalid)?,
        target
            .to_str()
            .ok_or_else(|| invalid("invalid diagnostic root mount path"))?,
        root.mount_id,
    )?;
    let observed = serde_json::json!({
        "id":id, "backing":kernel::identity(&backing)?,
        "loop_number":loop_dev.number, "loop_rdev":loop_dev.rdev,
        "root":root, "unmounted_root":unmounted_root,
    });
    writeln!(io::stdout().lock(), "{observed}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn diagnostic_backing_gate_refuses_an_outside_mount_before_sealing() {
        use super::*;
        use std::cell::Cell;

        // Two read-only handles to the exact same inode. Inject a different
        // mount ID for each side in turn, as with a crossed bind alias.
        let dir = File::open(env!("CARGO_MANIFEST_DIR")).unwrap();
        let allocation = DirectoryIdentity::observe(&dir).unwrap();
        let path = resources_path(&dir);
        let held = open(&path, false).unwrap();
        let visible = open(&path, false).unwrap();
        let effects = Cell::new(0);
        let inert_seal = |fd: &File| {
            assert_eq!(fd.as_raw_fd(), held.as_raw_fd());
            effects.set(effects.get() + 1);
            Ok(())
        };
        for crossed in [held.as_raw_fd(), visible.as_raw_fd()] {
            let result = with_diagnostic_backing(
                &allocation,
                &held,
                &visible,
                |fd| {
                    if fd.as_raw_fd() == crossed {
                        Ok(allocation.mount_id + 1)
                    } else {
                        backing_mount_id(fd)
                    }
                },
                inert_seal,
            );
            assert!(result.unwrap_err().to_string().contains("allocation mount"));
            assert_eq!(effects.get(), 0);
        }
        with_diagnostic_backing(&allocation, &held, &visible, backing_mount_id, inert_seal)
            .unwrap();
        assert_eq!(effects.get(), 1);

        fn resources_path(dir: &File) -> PathBuf {
            super::super::resources::fd_path(dir).join("Cargo.toml")
        }
    }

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
