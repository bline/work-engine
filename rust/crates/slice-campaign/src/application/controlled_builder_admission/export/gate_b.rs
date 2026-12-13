//! Current-effect cut for the hosted Gate B keeper. The Campaign owns the
//! attempt, Gate A and selected export. The Host owns what it prepares and
//! spawns, and must verify the independently selected execution prerequisites.
use super::*;
use crate::publication::controlled_a11::{ExportIdentity, HostedGateBIntentJoin};
use serde::Serialize;
use std::io::Write;

mod stage;
use stage::Stage;

const INTENT_SCHEMA: &str = "work-engine.controlled-a11.gate-b-phase-intent.v2";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostedGateBPhase {
    Build,
    Run,
}

impl HostedGateBPhase {
    fn intent(self) -> &'static str {
        match self {
            Self::Build => "gate-b-build-intent.json",
            Self::Run => "gate-b-run-intent.json",
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Run => "run",
        }
    }
}

/// A Run disposition is checked against a measured linked artifact, never
/// against a digest selected by the evaluator or by an ingress request.
#[derive(Clone, Copy)]
pub enum HostedGateBDispositionFor<'a> {
    Build,
    Run {
        executable_sha256: &'a str,
        build_settlement_sha256: &'a str,
        build_intent_sha256: &'a str,
    },
}

impl HostedGateBDispositionFor<'_> {
    fn phase(self) -> HostedGateBPhase {
        match self {
            Self::Build => HostedGateBPhase::Build,
            Self::Run { .. } => HostedGateBPhase::Run,
        }
    }
}

/// A readback of an independent protected decision, not a launch grant.
/// No consumer may construct this from a request or admit arbitrary bytes.
pub struct HostedGateBDisposition {
    phase: HostedGateBPhase,
    plan_sha256: String,
    export_sha256: String,
    builder_uid: u32,
    builder_gid: u32,
    record_sha256: String,
    closure_sha256: String,
    prior_build: Option<PriorBuild>,
}

struct PriorBuild {
    settlement_sha256: String,
    intent_sha256: String,
    executable_sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PhaseIntent {
    schema: String,
    phase: HostedGateBPhase,
    attempt: ControlledAttemptKey,
    export: ExportIdentity,
    gate_a_receipt_sha256: String,
    execution_policy_sha256: String,
    phase_integrity_sha256: String,
    closure_sha256: String,
    prior_build: Option<BuildIntentRef>,
    stage: StageIdentity,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BuildIntentRef {
    settlement_sha256: String,
    intent_sha256: String,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct StageIdentity {
    path: PathBuf,
    device: u64,
    inode: u64,
}

pub use crate::publication::controlled_a11::ObservedHarness as HostedGateBHarness;
pub use crate::publication::controlled_a11::hosted_publication::{
    HostedGateBRunCapture, HostedGateBRunMembers,
};

impl HostedGateBDisposition {
    pub fn record_sha256(&self) -> &str {
        &self.record_sha256
    }

    pub fn closure_sha256(&self) -> &str {
        &self.closure_sha256
    }

    /// Encode bytes for the trusted keeper after exact Run settlement. This
    /// does not attest the capture or authorize an archive or effect. The
    /// downstream reader must join the independently selected owner records.
    pub fn encode_settled_run(
        &self,
        export: &CheckedControlledExport,
        capture: HostedGateBRunCapture<'_>,
    ) -> Result<HostedGateBRunMembers> {
        let prior = self
            .prior_build
            .as_ref()
            .filter(|_| self.phase == HostedGateBPhase::Run)
            .ok_or_else(|| invalid("Gate B publication requires a Run disposition"))?;
        if self.export_sha256 != export_fingerprint(export)? {
            return Err(invalid("Gate B publication crosses the checked export"));
        }
        crate::publication::controlled_a11::hosted_publication::encode(
            export,
            &self.plan_sha256,
            &self.record_sha256,
            &self.closure_sha256,
            &prior.executable_sha256,
            &prior.settlement_sha256,
            capture,
        )
    }
}

fn export_fingerprint(export: &CheckedControlledExport) -> Result<String> {
    let bytes = serde_json::to_vec(&(
        export.attempt(),
        export.parent(),
        export.commit(),
        export.tree(),
        export.task_patch_digest(),
        export.gate_a_digest(),
    ))
    .map_err(invalid)?;
    Ok(raw_sha256(&bytes))
}

impl ControlledSelectionOwner {
    /// Obtain the opaque plan from protected selection, not a request. This
    /// read does not grant a build or run effect.
    pub fn hosted_gate_b_document(&self) -> Result<&str> {
        let direct = self
            .direct_export
            .as_ref()
            .ok_or_else(|| invalid("no originating direct-runc Gate B owner"))?;
        direct.recheck()?;
        let source = self
            .export_source
            .as_ref()
            .ok_or_else(|| invalid("protected export source unselected"))?;
        source.check_root()?;
        let document = source
            .selected
            .hosted_gate_b
            .as_deref()
            .ok_or_else(|| invalid("hosted Gate B execution unselected"))?;
        let owner = self
            .inner
            .lock()
            .map_err(|_| invalid("Campaign owner gate poisoned"))?;
        if direct.scope() == super::super::direct_runc::DeploymentScope::A11h {
            stage::check_a11h_roots(document)?;
        }
        stage::check_custody_roots(
            document,
            &[
                &source.selected.root,
                &owner.config.root,
                &owner.config.repository,
                &owner.config.workspace,
                Path::new(direct.scope().base()),
            ],
        )?;
        Ok(document)
    }

    /// Historical evidence join only. Reopen the two separate no-replace
    /// Campaign intents; the keeper's own names or digest claims cannot replace them.
    pub(crate) fn check_hosted_gate_b_intents(
        &self,
        export: &CheckedControlledExport,
        join: HostedGateBIntentJoin<'_>,
    ) -> Result<()> {
        let document = self.hosted_gate_b_document()?;
        let policy = raw_sha256(document.as_bytes());
        let source = self
            .export_source
            .as_ref()
            .ok_or_else(|| invalid("protected artifact source unselected"))?;
        let (pins, files) = source.attempt(export.attempt())?;
        let stage = Stage::checked(document, source, export.attempt())?;
        let identity = stage.identity()?;
        crate::subject_binding::verify_checked_export_stage(
            &pins.repository,
            export,
            &identity.path,
        )?;
        stage.check_linked(join.executable_sha256)?;
        if identity != stage.identity()? {
            return Err(invalid(
                "Gate B historical stage changed during export join",
            ));
        }
        check_intents(
            &files.dir,
            source.uid,
            export.attempt(),
            &export_identity(export),
            export.gate_a_digest(),
            &policy,
            &identity,
            join,
        )
    }

    /// Read the decision for these exact phase inputs from the archive named
    /// in the protected plan. D7 provides the independently observed builder
    /// UID; the archive cannot belong to that actor or the current keeper.
    pub fn read_hosted_gate_b_disposition(
        &self,
        export: &CheckedControlledExport,
        purpose: HostedGateBDispositionFor<'_>,
    ) -> Result<HostedGateBDisposition> {
        let document = self.hosted_gate_b_document()?;
        let builder = self
            .read_hosted_confinement(export.attempt())?
            .ok_or_else(|| invalid("Gate B independent builder identity unestablished"))?;
        let (record_sha256, closure_sha256) =
            crate::publication::controlled_a11::check_independent_disposition(
                document,
                export,
                purpose,
                builder.builder_uid,
                builder.builder_gid,
            )?;
        let prior_build = match purpose {
            HostedGateBDispositionFor::Build => None,
            HostedGateBDispositionFor::Run {
                build_settlement_sha256,
                build_intent_sha256,
                executable_sha256,
            } => {
                require_sha(build_intent_sha256, "Gate B prior build intent")?;
                Some(PriorBuild {
                    settlement_sha256: build_settlement_sha256.into(),
                    intent_sha256: build_intent_sha256.into(),
                    executable_sha256: executable_sha256.into(),
                })
            }
        };
        Ok(HostedGateBDisposition {
            phase: purpose.phase(),
            plan_sha256: raw_sha256(document.as_bytes()),
            export_sha256: export_fingerprint(export)?,
            builder_uid: builder.builder_uid,
            builder_gid: builder.builder_gid,
            record_sha256,
            closure_sha256,
            prior_build,
        })
    }

    /// Fixed pre-build handoff preparation must check the same independently
    /// observed principals before giving the inspection group any member.
    pub fn check_hosted_gate_b_preparation(&self, export: &CheckedControlledExport) -> Result<()> {
        let document = self.hosted_gate_b_document()?;
        let builder = self
            .read_hosted_confinement(export.attempt())?
            .ok_or_else(|| invalid("Gate B independent builder identity unestablished"))?;
        crate::publication::controlled_a11::check_selected_principals(
            document,
            builder.builder_uid,
            builder.builder_gid,
        )
    }

    /// Prepare the immutable projection from the current selected object
    /// store. This creates no launcher or phase intent.
    pub fn prepare_hosted_gate_b_stage(
        &self,
        expected: &CheckedControlledExport,
    ) -> Result<PathBuf> {
        let _administration = self
            .new_export_effect_lock()?
            .ok_or_else(|| invalid("no originating direct-runc Gate B fence"))?;
        let document = self.hosted_gate_b_document()?;
        let mut owner = self
            .inner
            .lock()
            .map_err(|_| invalid("Campaign owner gate poisoned"))?;
        let export = self
            .export_under_owner(ExportUse::HostedGateBEffect, &mut owner)?
            .ok_or_else(|| invalid("controlled export not current for Gate B staging"))?;
        if !same_checked_export(expected, &export) {
            return Err(invalid("Gate B staging crosses the current export"));
        }
        let source = self
            .export_source
            .as_ref()
            .ok_or_else(|| invalid("protected export source unselected"))?;
        let stage = Stage::checked(document, source, export.attempt())?;
        let (pins, _) = source.attempt(export.attempt())?;
        self.check_export_effect_current()?;
        stage.project(&pins.repository, &export)
    }

    /// Trusted root Host effect port, not a request or an authorization for an
    /// arbitrary command. Before calling, the adapter must verify its exact
    /// phase inputs and use the independently verified disposition for that
    /// phase: pre-build closure for Build, realized link closure for Run.
    /// The callback may start only that prepared launcher; it must not enter
    /// an owner lock or wait for the child while in this cut. Even if it
    /// fails, panics or loses acknowledgment, the phase is spent.
    #[allow(clippy::too_many_arguments)]
    pub fn start_hosted_gate_b_phase<T>(
        &self,
        phase: HostedGateBPhase,
        plan_sha256: &str,
        disposition: &HostedGateBDisposition,
        expected: &CheckedControlledExport,
        stage: &Path,
        spawn: impl FnOnce(&File) -> T,
    ) -> Result<(T, String)> {
        let administration = self
            .new_export_effect_lock()?
            .ok_or_else(|| invalid("no originating direct-runc Gate B fence"))?;
        let document = self.hosted_gate_b_document()?;
        if raw_sha256(document.as_bytes()) != plan_sha256 {
            return Err(invalid(
                "Gate B execution plan differs from protected selection",
            ));
        }
        if disposition.phase != phase
            || disposition.plan_sha256 != plan_sha256
            || disposition.export_sha256 != export_fingerprint(expected)?
        {
            return Err(invalid("Gate B phase disposition crosses protected inputs"));
        }
        let mut owner = self
            .inner
            .lock()
            .map_err(|_| invalid("Campaign owner gate poisoned"))?;
        let export = self
            .export_under_owner(ExportUse::HostedGateBEffect, &mut owner)?
            .ok_or_else(|| invalid("controlled export not current for Gate B"))?;
        if !same_checked_export(expected, &export) {
            return Err(invalid(
                "Gate B staged export is not the current checked export",
            ));
        }
        let source = self
            .export_source
            .as_ref()
            .ok_or_else(|| invalid("protected export source unselected"))?;
        let selected_stage = Stage::checked(document, source, export.attempt())?;
        let identity = selected_stage.identity()?;
        if identity.path.as_os_str() != stage.as_os_str() {
            return Err(invalid(
                "Gate B launcher did not select the protected stage path",
            ));
        }
        let (pins, artifacts) = source.attempt(export.attempt())?;
        crate::subject_binding::verify_checked_export_stage(&pins.repository, &export, stage)?;
        if identity != selected_stage.identity()? {
            return Err(invalid("Gate B stage directory changed during export join"));
        }
        let check = |purpose| {
            crate::publication::controlled_a11::check_independent_disposition(
                document,
                &export,
                purpose,
                disposition.builder_uid,
                disposition.builder_gid,
            )
        };
        let purpose = if let Some(prior) = &disposition.prior_build {
            selected_stage.check_linked(&prior.executable_sha256)?;
            let build = read_intent(
                &artifacts.dir,
                source.uid,
                HostedGateBPhase::Build,
                &prior.intent_sha256,
            )?;
            let (integrity, closure) = check(HostedGateBDispositionFor::Build)?;
            if build.schema != INTENT_SCHEMA
                || build.phase != HostedGateBPhase::Build
                || &build.attempt != export.attempt()
                || build.export != export_identity(&export)
                || build.gate_a_receipt_sha256 != export.gate_a_digest()
                || build.execution_policy_sha256 != plan_sha256
                || build.stage != identity
                || build.phase_integrity_sha256 != integrity
                || build.closure_sha256 != closure
                || build.prior_build.is_some()
            {
                return Err(invalid("Gate B Run crosses the original Build phase"));
            }
            HostedGateBDispositionFor::Run {
                executable_sha256: &prior.executable_sha256,
                build_settlement_sha256: &prior.settlement_sha256,
                build_intent_sha256: &prior.intent_sha256,
            }
        } else {
            HostedGateBDispositionFor::Build
        };
        let (integrity, closure) = check(purpose)?;
        if integrity != disposition.record_sha256 || closure != disposition.closure_sha256 {
            return Err(invalid("Gate B phase clearance changed before consumption"));
        }
        let prior_build = disposition
            .prior_build
            .as_ref()
            .map(|prior| BuildIntentRef {
                settlement_sha256: prior.settlement_sha256.clone(),
                intent_sha256: prior.intent_sha256.clone(),
            });
        // Verify all expensive inputs before intent. Retain the exact effect
        // association even if the subsequent launcher is never obtained.
        let bytes = serde_json::to_vec(&PhaseIntent {
            schema: INTENT_SCHEMA.into(),
            phase,
            attempt: export.attempt().clone(),
            export: export_identity(&export),
            gate_a_receipt_sha256: export.gate_a_digest().into(),
            execution_policy_sha256: plan_sha256.into(),
            phase_integrity_sha256: disposition.record_sha256().into(),
            closure_sha256: disposition.closure_sha256().into(),
            prior_build,
            stage: identity,
        })
        .map_err(invalid)?;
        self.check_export_effect_current()?;
        consume_intent(&artifacts.dir, phase, &bytes)?;
        self.check_export_effect_current()?;
        // Do not explicitly unlock: the forked child inherits a reference
        // to this flock's open description until successful CLOEXEC or exit.
        // This keeps the administration cut closed at exec even if the parent
        // dies before the standard spawn handshake settles.
        Ok((spawn(&administration), raw_sha256(&bytes)))
    }
}

fn export_identity(export: &CheckedControlledExport) -> ExportIdentity {
    ExportIdentity {
        commit: export.commit().into(),
        tree: export.tree().into(),
        task_patch_digest: export.task_patch_digest().into(),
    }
}

#[allow(clippy::too_many_arguments)]
fn check_intents(
    dir: &File,
    uid: u32,
    attempt: &ControlledAttemptKey,
    export: &ExportIdentity,
    gate_a: &str,
    policy: &str,
    stage: &StageIdentity,
    join: HostedGateBIntentJoin<'_>,
) -> Result<()> {
    let (build, run) = (
        read_intent(dir, uid, HostedGateBPhase::Build, join.build_intent_sha256)?,
        read_intent(dir, uid, HostedGateBPhase::Run, join.run_intent_sha256)?,
    );
    for (seen, phase, integrity, closure) in [
        (
            &build,
            HostedGateBPhase::Build,
            join.build_integrity_sha256,
            join.build_closure_sha256,
        ),
        (
            &run,
            HostedGateBPhase::Run,
            join.run_integrity_sha256,
            join.run_closure_sha256,
        ),
    ] {
        if seen.schema != INTENT_SCHEMA
            || seen.phase != phase
            || &seen.attempt != attempt
            || &seen.export != export
            || seen.gate_a_receipt_sha256 != gate_a
            || seen.execution_policy_sha256 != policy
            || seen.phase_integrity_sha256 != integrity
            || seen.closure_sha256 != closure
            || &seen.stage != stage
            || seen.stage.inode == 0
        {
            return Err(invalid(
                "Gate B consumed intent crosses its protected phase scope",
            ));
        }
    }
    if build.prior_build.is_some()
        || run.prior_build
            != Some(BuildIntentRef {
                settlement_sha256: join.build_settlement_sha256.into(),
                intent_sha256: join.build_intent_sha256.into(),
            })
        || build.stage != run.stage
    {
        return Err(invalid(
            "Gate B Run did not use the consumed Build and exact stage",
        ));
    }
    Ok(())
}

fn read_intent(
    dir: &File,
    uid: u32,
    phase: HostedGateBPhase,
    expected: &str,
) -> Result<PhaseIntent> {
    const CAP: u64 = 16 * 1024;
    require_sha(expected, "Gate B consumed phase intent")?;
    let file = File::from(openat(dir, phase.intent(), READ, Mode::empty()).map_err(invalid)?);
    let meta = file.metadata().map_err(invalid)?;
    let version = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime_nsec(),
            m.mtime(),
            m.ctime_nsec(),
            m.ctime(),
        )
    };
    if !meta.is_file()
        || meta.uid() != uid
        || meta.nlink() != 1
        || meta.dev() != dir.metadata().map_err(invalid)?.dev()
        || meta.mode() & 0o7777 != 0o600
        || !(1..=CAP).contains(&meta.len())
    {
        return Err(invalid("Gate B consumed phase intent custody differs"));
    }
    let mut bytes = Vec::new();
    (&file)
        .take(CAP + 1)
        .read_to_end(&mut bytes)
        .map_err(invalid)?;
    if bytes.len() as u64 != meta.len()
        || version(&meta) != version(&file.metadata().map_err(invalid)?)
        || raw_sha256(&bytes) != expected
    {
        return Err(invalid("Gate B consumed phase intent differs"));
    }
    serde_json::from_slice(&bytes).map_err(invalid)
}

fn same_checked_export(a: &CheckedControlledExport, b: &CheckedControlledExport) -> bool {
    a.attempt() == b.attempt()
        && a.parent() == b.parent()
        && a.commit() == b.commit()
        && a.tree() == b.tree()
        && a.task_patch_digest() == b.task_patch_digest()
        && a.gate_a_digest() == b.gate_a_digest()
}

fn consume_intent(dir: &File, phase: HostedGateBPhase, bytes: &[u8]) -> Result<()> {
    let mut file = File::from(
        openat(
            dir,
            phase.intent(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|e| invalid(format!("Gate B {} intent not created: {e}", phase.name())))?,
    );
    // On partial publication or sync failure leave the name occupied. A
    // corrupt or missing acknowledgment cannot authorize another launch.
    file.write_all(bytes).map_err(invalid)?;
    file.sync_all().map_err(invalid)?;
    dir.sync_all().map_err(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn historical_readback_cannot_establish_a_current_gate_b_effect() {
        assert!(ExportUse::HistoricalReadback.permits_revoked_read());
        assert!(!ExportUse::HostedGateBEffect.permits_revoked_read());
    }

    #[test]
    fn phase_intents_are_no_replace_and_independently_consumed() {
        let base = tempfile::tempdir().unwrap();
        let dir = File::open(base.path()).unwrap();
        let build = HostedGateBPhase::Build;
        let run = HostedGateBPhase::Run;
        consume_intent(&dir, build, b"build fingerprint").unwrap();
        assert!(consume_intent(&dir, build, b"same or another retry").is_err());
        assert_eq!(
            fs::read(base.path().join(build.intent())).unwrap(),
            b"build fingerprint"
        );
        consume_intent(&dir, run, b"run fingerprint").unwrap();
        assert!(consume_intent(&dir, run, b"retry").is_err());
        assert_eq!(
            fs::read(base.path().join(run.intent())).unwrap(),
            b"run fingerprint"
        );
    }

    #[test]
    fn ambiguous_partial_or_symlinked_intent_never_grants_a_new_effect() {
        let base = tempfile::tempdir().unwrap();
        let dir = File::open(base.path()).unwrap();
        let build = HostedGateBPhase::Build;
        let run = HostedGateBPhase::Run;
        fs::write(base.path().join(build.intent()), b"").unwrap();
        symlink("never-created", base.path().join(run.intent())).unwrap();
        assert!(consume_intent(&dir, build, b"retry").is_err());
        assert!(consume_intent(&dir, run, b"retry").is_err());
        assert_eq!(
            fs::metadata(base.path().join(build.intent()))
                .unwrap()
                .len(),
            0
        );
        assert!(!base.path().join("never-created").exists());
    }

    #[test]
    fn run_can_only_join_the_exact_retained_build_intent() {
        let base = tempfile::tempdir().unwrap();
        let dir = File::open(base.path()).unwrap();
        let uid = dir.metadata().unwrap().uid();
        let phase = HostedGateBPhase::Build;
        let fixture = intent_fixture(phase, fixture_key());
        let intent = serde_json::to_vec(&fixture).unwrap();
        assert!(read_intent(&dir, uid, phase, &raw_sha256(&intent)).is_err());
        consume_intent(&dir, phase, &intent).unwrap();
        read_intent(&dir, uid, phase, &raw_sha256(&intent)).unwrap();
        assert!(read_intent(&dir, uid, phase, &raw_sha256(b"crossed intent")).is_err());
        fs::hard_link(
            base.path().join(HostedGateBPhase::Build.intent()),
            base.path().join("other-name"),
        )
        .unwrap();
        assert!(read_intent(&dir, uid, phase, &raw_sha256(&intent)).is_err());
    }

    fn fixture_key() -> ControlledAttemptKey {
        crate::application::controlled_builder_admission::tests::direct_runc_fixture_key()
    }

    fn intent_fixture(phase: HostedGateBPhase, attempt: ControlledAttemptKey) -> PhaseIntent {
        PhaseIntent {
            schema: INTENT_SCHEMA.into(),
            phase,
            attempt,
            export: ExportIdentity {
                commit: "1".repeat(40),
                tree: "2".repeat(40),
                task_patch_digest: "3".repeat(64),
            },
            gate_a_receipt_sha256: "4".repeat(64),
            execution_policy_sha256: "5".repeat(64),
            phase_integrity_sha256: raw_sha256(phase.name().as_bytes()),
            closure_sha256: raw_sha256(phase.intent().as_bytes()),
            prior_build: None,
            stage: StageIdentity {
                path: "/selected/attempt/candidate".into(),
                device: 1,
                inode: 2,
            },
        }
    }

    #[test]
    fn matching_digests_do_not_substitute_for_exact_phase_scopes() {
        let attempt = fixture_key();
        for alteration in 0..9 {
            let base = tempfile::tempdir().unwrap();
            let dir = File::open(base.path()).unwrap();
            let mut build = intent_fixture(HostedGateBPhase::Build, attempt.clone());
            let mut run = intent_fixture(HostedGateBPhase::Run, attempt.clone());
            if alteration == 8 {
                build.closure_sha256 = "6".repeat(64);
            }
            let build_bytes = serde_json::to_vec(&build).unwrap();
            let build_sha = raw_sha256(&build_bytes);
            let settlement = "7".repeat(64);
            run.prior_build = Some(BuildIntentRef {
                settlement_sha256: settlement.clone(),
                intent_sha256: build_sha.clone(),
            });
            match alteration {
                1 => run.phase = HostedGateBPhase::Build,
                2 => run.stage.inode += 1,
                3 => run.stage.path = "/other/attempt/candidate".into(),
                4 => run.prior_build.as_mut().unwrap().settlement_sha256 = "0".repeat(64),
                5 => run.gate_a_receipt_sha256 = "0".repeat(64),
                6 => run.export.tree = "0".repeat(40),
                7 => run.execution_policy_sha256 = "0".repeat(64),
                _ => (),
            }
            let run_bytes = serde_json::to_vec(&run).unwrap();
            consume_intent(&dir, HostedGateBPhase::Build, &build_bytes).unwrap();
            consume_intent(&dir, HostedGateBPhase::Run, &run_bytes).unwrap();
            let result = check_intents(
                &dir,
                dir.metadata().unwrap().uid(),
                &build.attempt,
                &build.export,
                &build.gate_a_receipt_sha256,
                &build.execution_policy_sha256,
                &build.stage,
                HostedGateBIntentJoin {
                    executable_sha256: &"9".repeat(64),
                    run_intent_sha256: &raw_sha256(&run_bytes),
                    build_intent_sha256: &build_sha,
                    build_settlement_sha256: &settlement,
                    build_integrity_sha256: &build.phase_integrity_sha256,
                    build_closure_sha256: &raw_sha256(HostedGateBPhase::Build.intent().as_bytes()),
                    run_integrity_sha256: &run.phase_integrity_sha256,
                    run_closure_sha256: &run.closure_sha256,
                },
            );
            assert_eq!(
                result.is_ok(),
                alteration == 0,
                "unexpected result for alteration {alteration}: {result:?}"
            );
        }
    }
}
