//! Root-only phase adapter and outer settlement. The integrity owner gets
//! an exact-member handoff, not a launcher capability or archive access.
use super::*;
use rustix::fs::{
    Mode, OFlags, ResolveFlags, fchmod, fchown, fgetxattr, mkdirat, open, openat, openat2,
};
use rustix::io::Errno;
use rustix::process::Gid;
use selection::RootPin;
use slice_campaign::controlled_builder_admission::{
    HostedGateBDispositionFor, HostedGateBHarness, HostedGateBRunCapture,
};

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const BUILD_RESULT: &str = "gate-b-build-settlement.json";
const LINKED_BINARY: &str = "gate-b-build-executable";
const BUILD_DIAGNOSTICS: &str = "gate-b-build-stderr";
const BUILD_SCHEMA: &str = "work-engine.controlled-a11.gate-b-build-settlement.v1";
const RECORD_CAP: usize = 16 * 1024;
const PLAN: &str = "gate-b-protected-plan.json";
const FREEZE: &str = "gate-b-harness-freeze.json";
const PREBUILD: &str = "gate-b-pre-build-subject.json";
const CLEARED_EXECUTABLE: &str = "cleared-executable";

struct AttemptArchive {
    path: PathBuf,
    dir: File,
    mode: u32,
    gid: Option<u32>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BuildSubject {
    attempt: AttemptPins,
    parent: String,
    commit: String,
    tree: String,
    task_patch_digest: String,
    gate_a_receipt_sha256: String,
    execution_policy_sha256: String,
}

impl BuildSubject {
    fn selected(export: &CheckedControlledExport, policy: &str) -> Self {
        Self {
            attempt: export.attempt().clone(),
            parent: export.parent().into(),
            commit: export.commit().into(),
            tree: export.tree().into(),
            task_patch_digest: export.task_patch_digest().into(),
            gate_a_receipt_sha256: export.gate_a_digest().into(),
            execution_policy_sha256: policy.into(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BuildSettlement {
    schema: String,
    subject: BuildSubject,
    build_intent_sha256: String,
    build_integrity_sha256: String,
    build_closure_sha256: String,
    executable_sha256: String,
    stderr_sha256: String,
}

struct RetainedBuild {
    record_bytes: Vec<u8>,
    artifact: Vec<u8>,
    sha256: String,
    record: BuildSettlement,
}

struct SettledRun {
    selected: Selection,
    export: CheckedControlledExport,
    archive: AttemptArchive,
    harness: CheckedHarness,
    integrity: HostedGateBDisposition,
    intent_sha256: String,
    streams: SettledStreams,
}

impl SettledRun {
    /// Only the private Run transition can produce these inputs. Its
    /// outward launcher stdout is the capture worker's settled terminal
    /// transfer, not the evaluator's stdout. Diagnostics are not case evidence.
    fn publish(self) -> Result<String> {
        self.archive.check_path()?;
        let terminal = &self.streams.stdout;
        let oracle = &self.harness.oracle;
        let plan = &self.selected.harness;
        let encoded = self
            .integrity
            .encode_settled_run(
                &self.export,
                HostedGateBRunCapture {
                    producer: &self.selected.producer,
                    harness: HostedGateBHarness {
                        freeze_manifest_sha256: plan.freeze_manifest_sha256.clone(),
                        freeze_entries_sha256: self.harness.entries_sha256,
                        freeze_entry_count: u32::try_from(self.harness.entry_count).map_err(
                            |_| Error::Refused("Gate B harness entry count exceeds bound".into()),
                        )?,
                        harness_version: plan.harness_version.clone(),
                        cases_sha256: self.harness.oracle_sha256,
                    },
                    case_ids: &plan.case_ids,
                    oracle,
                    terminal,
                    run_intent_sha256: &self.intent_sha256,
                },
            )
            .map_err(|e| Error::Refused(e.to_string()))?;
        for (name, bytes) in [
            ("gate-b-oracle", oracle.as_slice()),
            ("gate-b-terminal", terminal.as_slice()),
            ("gate-b-terminal-execution", &encoded.execution),
            ("gate-b-result.json", &encoded.result),
        ] {
            self.archive.write(name, bytes, Mode::RUSR)?;
        }
        Ok(digest(&encoded.result))
    }
}

// Fixed preparation for the independent owner. No Candidate bytes, Campaign
// object store or effect descriptors enter the handoff. Protected runtime,
// evaluator, and workers are read directly at the exact plan pins.
pub(crate) fn prepare_integrity(owner: &ControlledSelectionOwner) -> Result<String> {
    exact_effect_parent()?;
    let selected = Selection::read(owner)?;
    let export = owner
        .read_current_export_for_review()
        .map_err(campaign)?
        .ok_or_else(|| Error::Refused("Gate B has no current export".into()))?;
    owner
        .check_hosted_gate_b_preparation(&export)
        .map_err(campaign)?;
    let plan = owner.hosted_gate_b_document().map_err(campaign)?;
    let harness = selected.verify_harness()?;
    let subject = serde_json::to_vec(&BuildSubject::selected(&export, &selected.sha256))?;
    let handoff = open_handoff(&selected, export.attempt(), true)?;
    handoff.write(PLAN, plan.as_bytes(), MODE_READ)?;
    handoff.write(FREEZE, &harness.freeze, MODE_READ)?;
    handoff.write(PREBUILD, &subject, MODE_READ)?;
    Ok(digest(&subject))
}

// No request supplies a path, argv, pin or bytes. The decision is read again
// in the live Campaign cut. A missing Build clearance consumes no archive.
pub(crate) fn build(owner: &ControlledSelectionOwner) -> Result<String> {
    exact_effect_parent()?;
    let selected = Selection::read(owner)?;
    let export = selected_export(owner)?;
    let integrity = owner
        .read_hosted_gate_b_disposition(&export, HostedGateBDispositionFor::Build)
        .map_err(campaign)?;
    let subject = BuildSubject::selected(&export, &selected.sha256);
    let handoff = open_handoff(&selected, export.attempt(), false)?;
    check_prebuild(&handoff, &selected, &subject)?;
    let archive = open_settlement(&selected, export.attempt(), true)?;
    let stage = owner
        .prepare_hosted_gate_b_stage(&export)
        .map_err(campaign)?;
    let (launcher, intent) = start_current(
        owner,
        &selected,
        &export,
        &stage,
        PhaseInput::Build,
        &integrity,
    )?;
    archive.retain_build(
        subject.clone(),
        &intent,
        integrity.record_sha256(),
        integrity.closure_sha256(),
        launcher.settle()?,
    )?;
    let retained = archive.read_build(&subject)?;
    // No diagnostics, Run terminal, or Run launch authority cross this cut.
    // The settlement marker follows the exact inert executable bytes.
    handoff.write(LINKED_BINARY, &retained.artifact, MODE_READ)?;
    handoff.write(BUILD_RESULT, &retained.record_bytes, MODE_READ)?;
    Ok(retained.sha256)
}

pub(crate) fn run(owner: &ControlledSelectionOwner) -> Result<String> {
    exact_effect_parent()?;
    let selected = Selection::read(owner)?;
    let export = selected_export(owner)?;
    let subject = BuildSubject::selected(&export, &selected.sha256);
    let archive = open_settlement(&selected, export.attempt(), false)?;
    let prior = archive.read_build(&subject)?;
    let handoff = open_handoff(&selected, export.attempt(), false)?;
    check_prebuild(&handoff, &selected, &subject)?;
    if handoff.read(BUILD_RESULT, RECORD_CAP, 0o440)? != prior.record_bytes
        || handoff.read(LINKED_BINARY, ARTIFACT_LIMIT, 0o440)? != prior.artifact
    {
        return refuse("Gate B integrity handoff differs from the exact retained Build");
    }

    let integrity = owner
        .read_hosted_gate_b_disposition(
            &export,
            HostedGateBDispositionFor::Run {
                executable_sha256: &prior.record.executable_sha256,
                build_settlement_sha256: &prior.sha256,
                build_intent_sha256: &prior.record.build_intent_sha256,
            },
        )
        .map_err(campaign)?;
    let harness = selected.verify_harness()?;
    let stage = AttemptArchive::open(
        &selected.stage,
        export.attempt(),
        false,
        0o710,
        Some(selected.execution_gid),
    )?;
    stage.write(
        CLEARED_EXECUTABLE,
        &prior.artifact,
        Mode::from_bits_truncate(0o555),
    )?;
    let linked = stage.path.join(CLEARED_EXECUTABLE);
    let (launcher, intent_sha256) = start_current(
        owner,
        &selected,
        &export,
        &stage.path.join("candidate"),
        PhaseInput::Run {
            linked: FilePin {
                path: &linked,
                sha256: &prior.record.executable_sha256,
            },
        },
        &integrity,
    )?;
    let streams = launcher.settle()?;
    archive.check_path()?;
    SettledRun {
        selected,
        export,
        archive,
        harness,
        integrity,
        intent_sha256,
        streams,
    }
    .publish()
}

const MODE_READ: Mode = Mode::RUSR.union(Mode::RGRP);

fn campaign(error: slice_campaign::CampaignError) -> Error {
    Error::Refused(error.to_string())
}

fn check_prebuild(
    archive: &AttemptArchive,
    plan: &Selection,
    subject: &BuildSubject,
) -> Result<()> {
    if digest(&archive.read(PLAN, 64 * 1024, 0o440)?) != plan.sha256
        || digest(&archive.read(FREEZE, 1024 * 1024, 0o440)?) != plan.harness.freeze_manifest_sha256
        || archive.read(PREBUILD, RECORD_CAP, 0o440)? != serde_json::to_vec(subject)?
    {
        return refuse("Gate B independent pre-build handoff is not exact");
    }
    Ok(())
}

fn open_settlement(
    selected: &Selection,
    key: &AttemptPins,
    create: bool,
) -> Result<AttemptArchive> {
    AttemptArchive::open(&selected.settlement, key, create, 0o700, None)
}

fn open_handoff(selected: &Selection, key: &AttemptPins, create: bool) -> Result<AttemptArchive> {
    AttemptArchive::open(
        &selected.integrity_handoff,
        key,
        create,
        0o710,
        Some(selected.integrity_read_gid),
    )
}

fn selected_export(owner: &ControlledSelectionOwner) -> Result<CheckedControlledExport> {
    // Historical readback is permitted here only to choose the attempt path.
    // It is not dispatch authority; start_current rejoins under the effect cut.
    owner
        .read_current_export()
        .map_err(|e| Error::Refused(e.to_string()))?
        .ok_or_else(|| Error::Refused("Gate B has no checked selected export".into()))
}

impl AttemptArchive {
    fn open(
        pin: &RootPin,
        attempt: &AttemptPins,
        create: bool,
        mode: u32,
        gid: Option<u32>,
    ) -> Result<Self> {
        attempt
            .validate()
            .map_err(|e| Error::Refused(e.to_string()))?;
        let root_path = &pin.root;
        protected(root_path, true, 0)?;
        let root = File::from(open(root_path, DIR, Mode::empty()).map_err(io::Error::from)?);
        let meta = root.metadata()?;
        if (meta.uid(), meta.dev(), meta.ino(), meta.mode() & 0o7777)
            != (0, pin.device, pin.inode, mode)
            || gid.is_some_and(|gid| meta.gid() != gid)
        {
            return refuse("Gate B directory root differs from protected selection");
        }
        no_acl(&root)?;
        let name = attempt.attempt_id.as_str();
        if create {
            mkdirat(&root, name, Mode::RWXU).map_err(io::Error::from)?;
        }
        let dir = File::from(
            openat2(
                &root,
                name,
                DIR,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
            )
            .map_err(io::Error::from)?,
        );
        if create {
            if let Some(gid) = gid {
                fchown(&dir, None, Some(Gid::from_raw(gid))).map_err(io::Error::from)?;
            }
            fchmod(&dir, Mode::from_bits_truncate(mode)).map_err(io::Error::from)?;
            dir.sync_all()?;
            root.sync_all()?;
        }
        let archive = Self {
            path: root_path.join(name),
            dir,
            mode,
            gid,
        };
        archive.check_path()?;
        Ok(archive)
    }

    fn check_path(&self) -> Result<()> {
        let opened = self.dir.metadata()?;
        let visible = fs::symlink_metadata(&self.path)?;
        if !visible.is_dir()
            || (opened.dev(), opened.ino()) != (visible.dev(), visible.ino())
            || opened.uid() != rustix::process::geteuid().as_raw()
            || opened.mode() & 0o7777 != self.mode
            || self.gid.is_some_and(|gid| opened.gid() != gid)
        {
            return refuse("Gate B attempt directory is not in exact root-adapter custody");
        }
        no_acl(&self.dir)
    }

    fn retain_build(
        &self,
        subject: BuildSubject,
        intent: &str,
        integrity: &str,
        closure: &str,
        streams: SettledStreams,
    ) -> Result<String> {
        self.check_path()?;
        for pin in [intent, integrity, closure] {
            sha256_hex(pin)?;
        }
        if streams.stdout.len() > ARTIFACT_LIMIT || !streams.stdout.starts_with(b"\x7fELF") {
            return refuse("Gate B settled build did not yield bounded ELF bytes");
        }
        self.write(LINKED_BINARY, &streams.stdout, Mode::RUSR | Mode::XUSR)?;
        self.write(BUILD_DIAGNOSTICS, &streams.stderr, Mode::RUSR)?;
        let record = serde_json::to_vec(&BuildSettlement {
            schema: BUILD_SCHEMA.into(),
            subject,
            build_intent_sha256: intent.into(),
            build_integrity_sha256: integrity.into(),
            build_closure_sha256: closure.into(),
            executable_sha256: digest(&streams.stdout),
            stderr_sha256: digest(&streams.stderr),
        })?;
        // The non-replace record is last. An interrupted write cannot be
        // adopted as settlement, nor can it reopen either phase intent.
        self.write(BUILD_RESULT, &record, Mode::RUSR)?;
        Ok(digest(&record))
    }

    fn read_build(&self, subject: &BuildSubject) -> Result<RetainedBuild> {
        self.check_path()?;
        let bytes = self.read(BUILD_RESULT, RECORD_CAP, 0o400)?;
        let record: BuildSettlement = serde_json::from_slice(&bytes)?;
        if record.schema != BUILD_SCHEMA || &record.subject != subject {
            return refuse("Gate B build settlement crosses the selected export or policy");
        }
        for pin in [
            &record.build_intent_sha256,
            &record.build_integrity_sha256,
            &record.build_closure_sha256,
            &record.executable_sha256,
            &record.stderr_sha256,
        ] {
            sha256_hex(pin)?;
        }
        if digest(&self.read(BUILD_DIAGNOSTICS, DIAGNOSTIC_LIMIT, 0o400)?) != record.stderr_sha256 {
            return refuse("Gate B retained build diagnostics differ from settlement");
        }
        let artifact = self.read(LINKED_BINARY, ARTIFACT_LIMIT, 0o500)?;
        if !artifact.starts_with(b"\x7fELF") || digest(&artifact) != record.executable_sha256 {
            return refuse("Gate B retained executable differs from settlement");
        }
        Ok(RetainedBuild {
            sha256: digest(&bytes),
            record_bytes: bytes,
            artifact,
            record,
        })
    }

    fn write(&self, name: &str, bytes: &[u8], mode: Mode) -> Result<()> {
        use std::io::Write;
        self.check_path()?;
        let mut file = File::from(
            openat(
                &self.dir,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(io::Error::from)?,
        );
        file.write_all(bytes)?;
        if let Some(gid) = self.gid {
            fchown(&file, None, Some(Gid::from_raw(gid))).map_err(io::Error::from)?;
        }
        fchmod(&file, mode).map_err(io::Error::from)?;
        file.sync_all()?;
        self.dir.sync_all()?;
        Ok(())
    }

    fn read(&self, name: &str, cap: usize, mode: u32) -> Result<Vec<u8>> {
        self.check_path()?;
        let file = File::from(
            openat2(
                &self.dir,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
            )
            .map_err(io::Error::from)?,
        );
        let meta = file.metadata()?;
        let parent = self.dir.metadata()?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != parent.uid()
            || self.gid.is_some_and(|gid| meta.gid() != gid)
            || meta.dev() != parent.dev()
            || meta.mode() & 0o7777 != mode
            || meta.len() > cap as u64
        {
            return refuse("Gate B archive member custody differs");
        }
        no_acl(&file)?;
        let mut bytes = Vec::new();
        (&file).take(cap as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != meta.len() {
            return refuse("Gate B archive member changed on readback");
        }
        file.sync_all()?;
        self.dir.sync_all()?;
        Ok(bytes)
    }
}

fn no_acl(file: &File) -> Result<()> {
    for name in ["system.posix_acl_access", "system.posix_acl_default"] {
        let mut byte = [0; 1];
        match fgetxattr(file, name, &mut byte[..]) {
            Err(Errno::NODATA | Errno::NOTSUP) => {}
            _ => return refuse("Gate B adapter directory has an unselected ACL"),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "keeper/tests.rs"]
mod tests;
