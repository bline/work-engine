//! Independent phase dispositions selected by a protected plan before their
//! per-attempt bytes exist. The keeper and linked code cannot write this root.
use super::*;
use crate::controlled_builder_admission::HostedGateBDispositionFor;
use rustix::fs::open;
use std::path::{Path, PathBuf};

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::DIRECTORY);
const BUILD_RECORD: &str = "gate-b-build-integrity.json";
const LINK_RECORD: &str = "gate-b-link-integrity.json";

// Read just the portion of the exact protected Host document we own. The
// Host's closed parser separately checks the whole document before effects.
#[derive(Deserialize)]
struct Selection {
    schema: u32,
    settlement: RootPin,
    stage: RootPin,
    integrity_handoff: RootPin,
    execution_uid: u32,
    execution_gid: u32,
    integrity_read_gid: u32,
    producer: String,
    integrity_archive: ArchivePin,
    harness: HarnessPin,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RootPin {
    root: PathBuf,
    device: u64,
    inode: u64,
}

#[derive(Deserialize)]
struct HarnessPin {
    freeze_manifest_sha256: String,
    harness_version: String,
    oracle: DigestPin,
    case_ids: Vec<String>,
}

#[derive(Deserialize)]
struct DigestPin {
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchivePin {
    root: PathBuf,
    uid: u32,
    device: u64,
    inode: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BuildIntegrity {
    schema: String,
    disposition: String,
    attempt: A11AttemptKey,
    export: ExportIdentity,
    gate_a_receipt_sha256: String,
    harness_freeze_sha256: String,
    execution_policy_sha256: String,
    build_closure_sha256: String,
}

impl Selection {
    fn parse(document: &str, builder_uid: u32, builder_gid: u32) -> Result<Self> {
        let plan: Self = serde_json::from_str(document)
            .map_err(|_| invalid("malformed protected Gate B selection"))?;
        let cases = &plan.harness.case_ids;
        let roots = [
            &plan.settlement.root,
            &plan.stage.root,
            &plan.integrity_handoff.root,
            &plan.integrity_archive.root,
        ];
        if plan.schema != 2
            || [0, u32::MAX, builder_uid].contains(&plan.execution_uid)
            || [0, u32::MAX, builder_uid, plan.execution_uid].contains(&plan.integrity_archive.uid)
            || [0, u32::MAX, builder_gid].contains(&plan.execution_gid)
            || [0, u32::MAX, builder_gid, plan.execution_gid].contains(&plan.integrity_read_gid)
            || [
                plan.settlement.inode,
                plan.stage.inode,
                plan.integrity_handoff.inode,
                plan.integrity_archive.inode,
            ]
            .contains(&0)
            || roots.iter().enumerate().any(|(i, p)| {
                roots[i + 1..]
                    .iter()
                    .any(|q| p.starts_with(q) || q.starts_with(p))
            })
            || !(1..=256).contains(&cases.len())
            || cases
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != cases.len()
        {
            return Err(invalid(
                "Gate B selected principals, paths or case order differ",
            ));
        }
        require_text(&plan.producer, "protected Gate B producer")?;
        require_text(
            &plan.harness.harness_version,
            "protected Gate B harness version",
        )?;
        require_sha(
            &plan.harness.freeze_manifest_sha256,
            "Gate B exact evaluator freeze",
        )?;
        require_sha(&plan.harness.oracle.sha256, "Gate B exact typed oracle")?;
        Ok(plan)
    }

    fn settlement_archive(&self) -> ArchivePin {
        ArchivePin {
            root: self.settlement.root.clone(),
            uid: 0,
            device: self.settlement.device,
            inode: self.settlement.inode,
        }
    }
}

impl ArchivePin {
    fn open_attempt(&self, key: &A11AttemptKey, private: bool) -> Result<Option<File>> {
        key.validate()?;
        if !self.root.is_absolute()
            || self.root == Path::new("/")
            || self.root.components().collect::<PathBuf>().as_os_str() != self.root.as_os_str()
        {
            return Err(invalid("Gate B archive path is not canonical"));
        }
        let mut dir = File::from(open("/", DIR, Mode::empty()).map_err(|e| io(e.into()))?);
        for component in self.root.components().skip(1) {
            if !matches!(component, std::path::Component::Normal(_)) {
                return Err(invalid("Gate B archive path is not canonical"));
            }
            dir = File::from(
                openat(&dir, component.as_os_str(), DIR, Mode::empty())
                    .map_err(|e| io(e.into()))?,
            );
            let meta = dir.metadata().map_err(io)?;
            if (meta.uid() != 0 && meta.uid() != self.uid) || meta.mode() & 0o7022 != 0 {
                return Err(invalid(
                    "Gate B archive ancestry is mutable by another principal",
                ));
            }
        }
        let meta = dir.metadata().map_err(io)?;
        if (meta.uid(), meta.dev(), meta.ino()) != (self.uid, self.device, self.inode)
            || (private && meta.mode() & 0o7777 != 0o700)
        {
            return Err(invalid("Gate B archive differs from the protected root"));
        }
        let attempt = match openat(&dir, key.attempt_id.as_str(), DIR, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(e) => return Err(io(e.into())),
        };
        let meta = attempt.metadata().map_err(io)?;
        if meta.uid() != self.uid
            || meta.dev() != self.device
            || meta.mode() & 0o7022 != 0
            || (private && meta.mode() & 0o7777 != 0o700)
        {
            return Err(invalid("Gate B attempt is not in selected archive custody"));
        }
        Ok(Some(attempt))
    }
}

pub(crate) fn check_selected_principals(
    document: &str,
    builder_uid: u32,
    builder_gid: u32,
) -> Result<()> {
    Selection::parse(document, builder_uid, builder_gid).map(|_| ())
}

pub(crate) fn check_independent_disposition(
    document: &str,
    held: &CheckedControlledExport,
    purpose: HostedGateBDispositionFor<'_>,
    builder_uid: u32,
    builder_gid: u32,
) -> Result<(String, String)> {
    let selection = Selection::parse(document, builder_uid, builder_gid)?;
    let policy = raw_sha256(document.as_bytes());
    let freeze = &selection.harness.freeze_manifest_sha256;
    let attempt = held.attempt();
    let export = ExportIdentity {
        commit: held.commit().into(),
        tree: held.tree().into(),
        task_patch_digest: held.task_patch_digest().into(),
    };
    let dir = selection
        .integrity_archive
        .open_attempt(attempt, false)?
        .ok_or_else(|| invalid("independent Gate B attempt archive is absent"))?;
    let name = match purpose {
        HostedGateBDispositionFor::Build => BUILD_RECORD,
        HostedGateBDispositionFor::Run { .. } => LINK_RECORD,
    };
    let (archive, bytes) = OwnerArchive::capture(dir, selection.integrity_archive.uid, name)?;
    let closure = match purpose {
        HostedGateBDispositionFor::Build => check_build(
            &archive,
            &bytes,
            attempt,
            &export,
            held.gate_a_digest(),
            &policy,
            freeze,
        )?,
        HostedGateBDispositionFor::Run {
            executable_sha256,
            build_settlement_sha256,
            ..
        } => check_hosted_link(
            &archive,
            &bytes,
            attempt,
            &export,
            &policy,
            freeze,
            executable_sha256,
            build_settlement_sha256,
        )?,
    };
    Ok((archive.record_sha256, closure))
}

/// Select only the hosted route's own keeper and integrity recorder. The
/// Build and Run approvals are separate retained files in that recorder.
pub(in super::super) fn read_selected_hosted(
    selection: &ControlledSelectionOwner,
    held: &CheckedControlledExport,
    builder_uid: u32,
    builder_gid: u32,
) -> Result<Option<GateBObservation>> {
    let document = selection.hosted_gate_b_document()?;
    let plan = Selection::parse(document, builder_uid, builder_gid)?;
    let policy = raw_sha256(document.as_bytes());
    let attempt = held.attempt();
    let keeper_pin = plan.settlement_archive();
    let Some(dir) = keeper_pin.open_attempt(attempt, true)? else {
        return Ok(None);
    };
    let Some((keeper, _)) =
        OwnerArchive::capture_if_present(dir, keeper_pin.uid, "gate-b-result.json")?
    else {
        return Ok(None);
    };
    let integrity_dir = plan
        .integrity_archive
        .open_attempt(attempt, false)?
        .ok_or_else(|| invalid("selected Gate B integrity archive absent"))?;
    let (link, _) = OwnerArchive::capture(
        integrity_dir.try_clone().map_err(io)?,
        plan.integrity_archive.uid,
        LINK_RECORD,
    )?;
    let integrity = IntegrityOwner::selected(link, builder_uid)?;
    let checked = hosted_readback::read(
        &keeper,
        &integrity,
        &plan.harness.case_ids,
        &policy,
        held,
        |join| {
            let (build, bytes) =
                OwnerArchive::capture(integrity_dir, plan.integrity_archive.uid, BUILD_RECORD)?;
            let closure = check_build(
                &build,
                &bytes,
                attempt,
                &ExportIdentity {
                    commit: held.commit().into(),
                    tree: held.tree().into(),
                    task_patch_digest: held.task_patch_digest().into(),
                },
                held.gate_a_digest(),
                &policy,
                &plan.harness.freeze_manifest_sha256,
            )?;
            if build.record_sha256 != join.build_integrity_sha256
                || closure != join.build_closure_sha256
            {
                return Err(invalid(
                    "Gate B Build settlement differs from the independent Build decision",
                ));
            }
            selection.check_hosted_gate_b_intents(held, join)
        },
    )?;
    if checked.as_ref().is_some_and(|seen| {
        seen.producer != plan.producer
            || seen.harness.freeze_manifest_sha256 != plan.harness.freeze_manifest_sha256
            || seen.harness.harness_version != plan.harness.harness_version
            || seen.harness.cases_sha256 != plan.harness.oracle.sha256
    }) {
        return Err(invalid(
            "Gate B terminal archive differs from protected producer or harness",
        ));
    }
    Ok(checked)
}

#[allow(clippy::too_many_arguments)]
fn check_hosted_link(
    archive: &OwnerArchive,
    bytes: &[u8],
    attempt: &A11AttemptKey,
    export: &ExportIdentity,
    policy: &str,
    freeze: &str,
    executable_sha256: &str,
    build_settlement_sha256: &str,
) -> Result<String> {
    let link: LinkIntegrity = serde_json::from_slice(bytes)
        .map_err(|_| invalid("malformed Gate B link integrity decision"))?;
    check_link(archive, &link, attempt, export, policy, freeze)?;
    if executable_sha256 != link.executable_sha256
        || link.build_settlement_sha256.as_deref() != Some(build_settlement_sha256)
    {
        return Err(invalid(
            "Gate B link decision names another executable or build settlement",
        ));
    }
    Ok(link.linked_closure_sha256)
}

fn check_build(
    archive: &OwnerArchive,
    bytes: &[u8],
    attempt: &A11AttemptKey,
    export: &ExportIdentity,
    gate_a: &str,
    policy: &str,
    freeze: &str,
) -> Result<String> {
    let build: BuildIntegrity = serde_json::from_slice(bytes)
        .map_err(|_| invalid("malformed Gate B pre-build integrity decision"))?;
    if build.schema != "work-engine.controlled-a11.gate-b-build-integrity.v1"
        || build.disposition != "no_interference_in_exact_build_inputs"
        || &build.attempt != attempt
        || &build.export != export
        || build.gate_a_receipt_sha256 != gate_a
        || build.execution_policy_sha256 != policy
        || build.harness_freeze_sha256 != freeze
    {
        return Err(invalid("Gate B exact pre-build integrity did not pass"));
    }
    archive.require_member("gate-b-build-closure", &build.build_closure_sha256)?;
    Ok(build.build_closure_sha256)
}

#[cfg(test)]
mod tests;
