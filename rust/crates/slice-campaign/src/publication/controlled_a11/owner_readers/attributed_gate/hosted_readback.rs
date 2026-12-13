//! Split-phase readback. The independent link archive and a Campaign-owned
//! intent join are mandatory, even when the keeper's captured rows compare.
use super::*;

const BUILD_RECORD: &str = "gate-b-build-settlement.json";
const LINKED_BINARY: &str = "gate-b-build-executable";
const BUILD_SCHEMA: &str = "work-engine.controlled-a11.gate-b-build-settlement.v1";
const BUILD_RECORD_CAP: u64 = 16 * 1024;
const EXECUTABLE_CAP: u64 = 64 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BuildSubject {
    attempt: A11AttemptKey,
    parent: String,
    commit: String,
    tree: String,
    task_patch_digest: String,
    gate_a_receipt_sha256: String,
    execution_policy_sha256: String,
}

#[derive(Deserialize)]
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

pub(crate) struct IntentJoin<'a> {
    pub executable_sha256: &'a str,
    pub run_intent_sha256: &'a str,
    pub build_intent_sha256: &'a str,
    pub build_settlement_sha256: &'a str,
    pub build_integrity_sha256: &'a str,
    pub build_closure_sha256: &'a str,
    pub run_integrity_sha256: &'a str,
    pub run_closure_sha256: &'a str,
}

pub(in super::super) fn read(
    keeper: &OwnerArchive,
    integrity: &IntegrityOwner,
    case_ids: &[String],
    policy: &str,
    export: &CheckedControlledExport,
    check_intents: impl FnOnce(IntentJoin<'_>) -> Result<()>,
) -> Result<Option<GateBObservation>> {
    read_scope(
        keeper,
        integrity,
        case_ids,
        policy,
        export.attempt(),
        &ExportIdentity {
            commit: export.commit().into(),
            tree: export.tree().into(),
            task_patch_digest: export.task_patch_digest().into(),
        },
        export.parent(),
        export.gate_a_digest(),
        check_intents,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn read_scope(
    keeper: &OwnerArchive,
    integrity: &IntegrityOwner,
    case_ids: &[String],
    policy: &str,
    attempt: &A11AttemptKey,
    export: &ExportIdentity,
    parent: &str,
    gate_a: &str,
    check_intents: impl FnOnce(IntentJoin<'_>) -> Result<()>,
) -> Result<Option<GateBObservation>> {
    read_attributed(
        keeper,
        Some(integrity),
        case_ids,
        policy,
        attempt,
        export,
        |record, execution, link| {
            let (hosted, build) =
                check_retained_run(keeper, record, execution, link, parent, gate_a)?;
            check_intents(IntentJoin {
                executable_sha256: &build.executable_sha256,
                run_intent_sha256: &hosted.run_intent_sha256,
                build_intent_sha256: &build.build_intent_sha256,
                build_settlement_sha256: &hosted.build_settlement_sha256,
                build_integrity_sha256: &build.build_integrity_sha256,
                build_closure_sha256: &build.build_closure_sha256,
                run_integrity_sha256: &record.link_integrity_sha256,
                run_closure_sha256: &execution.linked_closure_sha256,
            })
        },
    )
}

fn check_retained_run<'a>(
    keeper: &OwnerArchive,
    record: &Record,
    execution: &'a Execution,
    link: &LinkIntegrity,
    parent: &str,
    gate_a: &str,
) -> Result<(&'a HostedRun, BuildSettlement)> {
    let Some(hosted) = &execution.hosted else {
        return Err(invalid("hosted Gate B requires split execution custody"));
    };
    if execution.schema != HOSTED_RUN_SCHEMA
        || link.schema != HOSTED_LINK_SCHEMA
        || link.build_settlement_sha256.as_deref() != Some(&hosted.build_settlement_sha256)
        || record.gate_a_receipt_sha256 != gate_a
    {
        return Err(invalid(
            "hosted Gate B crossed prior build, Gate A or route",
        ));
    }
    require_sha(&hosted.run_intent_sha256, "Gate B consumed Run intent")?;
    let bytes = keeper
        .read(
            BUILD_RECORD,
            BUILD_RECORD_CAP,
            &hosted.build_settlement_sha256,
        )?
        .ok_or_else(|| invalid("hosted Gate B retained Build settlement absent"))?;
    let build: BuildSettlement = serde_json::from_slice(&bytes)
        .map_err(|_| invalid("malformed hosted Gate B Build settlement"))?;
    let subject = &build.subject;
    if build.schema != BUILD_SCHEMA
        || subject.attempt != record.attempt
        || subject.parent != parent
        || subject.commit != record.export.commit
        || subject.tree != record.export.tree
        || subject.task_patch_digest != record.export.task_patch_digest
        || subject.gate_a_receipt_sha256 != gate_a
        || subject.execution_policy_sha256 != record.execution_policy_sha256
        || build.executable_sha256 != execution.executable_sha256
    {
        return Err(invalid(
            "hosted Gate B retained Build settlement crosses Run",
        ));
    }
    for pin in [
        &build.build_intent_sha256,
        &build.build_integrity_sha256,
        &build.build_closure_sha256,
        &build.stderr_sha256,
    ] {
        require_sha(pin, "hosted Gate B retained Build evidence")?;
    }
    keeper.require_executable(LINKED_BINARY, EXECUTABLE_CAP, &build.executable_sha256)?;
    Ok((hosted, build))
}
