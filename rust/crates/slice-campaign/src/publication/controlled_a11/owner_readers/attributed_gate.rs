//! Exact-export Gate B readback. The separate terminal endpoint is necessary
//! but insufficient: the selected link-integrity owner's disposition must also
//! cover the binary that actually held it. Neither shared stdout nor a link
//! manifest supplied by the feature process participates in this join.
use super::super::gate_b_cases::check_terminal_cases;
use super::*;

const GATE_SCHEMA: &str = "work-engine.controlled-a11.gate-b.v3";
const LINK_SCHEMA: &str = "work-engine.controlled-a11.gate-b-link-integrity.v1";
const HOSTED_LINK_SCHEMA: &str = "work-engine.controlled-a11.gate-b-link-integrity.v2";
const RUN_SCHEMA: &str = "work-engine.controlled-a11.gate-b-terminal-execution.v1";
#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
const HOSTED_RUN_SCHEMA: &str = "work-engine.controlled-a11.gate-b-terminal-execution.v2";
#[cfg(all(test, target_os = "linux", feature = "direct-runc-experiment"))]
mod hosted_publication_tests;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    schema: String,
    attempt: A11AttemptKey,
    producer: String,
    export: ExportIdentity,
    gate_a_receipt_sha256: String,
    harness: ObservedHarness,
    execution_policy_sha256: String,
    link_integrity_sha256: String,
    execution_sha256: String,
}

/// The owner checks reachable interference with the harness/observation
/// channel, not correctness of the feature. Scope includes the exact freeze,
/// export, executable, resolved link inputs, and execution policy. There is
/// no inferred approval from the presence or equality of a source digest.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LinkIntegrity {
    schema: String,
    disposition: IntegrityDisposition,
    attempt: A11AttemptKey,
    export: ExportIdentity,
    harness_freeze_sha256: String,
    execution_policy_sha256: String,
    linked_closure_sha256: String,
    executable_sha256: String,
    // Required for the hosted split build/run route; absent on legacy v1.
    build_settlement_sha256: Option<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum IntegrityDisposition {
    NoInterferenceInExactClosure,
    Unestablished,
    Refused,
}

/// This is the keeper's readback of its own bounded child and pipe custody,
/// not a message read from the evaluator. Artifact pins come from the
/// independently selected archive owners, not from an evaluator report.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Execution {
    schema: String,
    attempt: A11AttemptKey,
    export: ExportIdentity,
    gate_a_receipt_sha256: String,
    execution_policy_sha256: String,
    link_integrity_sha256: String,
    linked_closure_sha256: String,
    executable_sha256: String,
    terminal_sha256: String,
    exit_code: i32,
    exact_child_reaped: bool,
    terminal_eof: bool,
    writer_scope_settled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    hosted: Option<HostedRun>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HostedRun {
    run_intent_sha256: String,
    build_settlement_sha256: String,
}

/// Independently selected integrity evidence, never the feature evaluator
/// or candidate writer. The Host attaches this pin separately from the result.
pub(super) struct IntegrityOwner(OwnerArchive);

impl IntegrityOwner {
    pub(super) fn selected(archive: OwnerArchive, builder_uid: u32) -> Result<Self> {
        if archive.uid == builder_uid {
            return Err(invalid("Gate B link integrity owner is not independent"));
        }
        Ok(Self(archive))
    }
}

fn check_link(
    archive: &OwnerArchive,
    link: &LinkIntegrity,
    attempt: &A11AttemptKey,
    export: &ExportIdentity,
    policy: &str,
    freeze: &str,
) -> Result<()> {
    match (link.schema.as_str(), &link.build_settlement_sha256) {
        (LINK_SCHEMA, None) => {}
        (HOSTED_LINK_SCHEMA, Some(sha)) => require_sha(sha, "Gate B retained build settlement")?,
        _ => {
            return Err(invalid(
                "Gate B link decision schema or build binding differs",
            ));
        }
    }
    if link.disposition != IntegrityDisposition::NoInterferenceInExactClosure
        || &link.attempt != attempt
        || &link.export != export
        || link.execution_policy_sha256 != policy
        || link.harness_freeze_sha256 != freeze
    {
        return Err(invalid("Gate B exact linked-code integrity did not pass"));
    }
    archive.require_member("gate-b-link-closure", &link.linked_closure_sha256)?;
    require_sha(&link.executable_sha256, "verified evaluator executable")
}

#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
mod hosted_selection;
#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub(crate) use hosted_selection::{check_independent_disposition, check_selected_principals};
#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub(crate) mod hosted_publication;
#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
mod hosted_readback;
#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub(crate) use hosted_readback::IntentJoin as HostedGateBIntentJoin;
#[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
pub(super) use hosted_selection::read_selected_hosted;

pub(super) fn read(
    keeper: &OwnerArchive,
    integrity: Option<&IntegrityOwner>,
    case_ids: &[String],
    execution_policy: &str,
    attempt: &A11AttemptKey,
    export: &ExportIdentity,
) -> Result<Option<GateBObservation>> {
    read_attributed(
        keeper,
        integrity,
        case_ids,
        execution_policy,
        attempt,
        export,
        |_, execution, link| {
            if execution.schema != RUN_SCHEMA
                || execution.hosted.is_some()
                || link.schema != LINK_SCHEMA
            {
                return Err(invalid(
                    "Gate B legacy read cannot establish split phase execution",
                ));
            }
            Ok(())
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn read_attributed(
    keeper: &OwnerArchive,
    integrity: Option<&IntegrityOwner>,
    case_ids: &[String],
    execution_policy: &str,
    attempt: &A11AttemptKey,
    export: &ExportIdentity,
    check_run: impl FnOnce(&Record, &Execution, &LinkIntegrity) -> Result<()>,
) -> Result<Option<GateBObservation>> {
    let Some(bytes) = keeper.read("gate-b-result.json", RECORD_CAP, &keeper.record_sha256)? else {
        return Ok(None);
    };
    let integrity = integrity.ok_or_else(|| {
        invalid("Gate B keeper-attributed case observations lack selected link integrity")
    })?;
    let record: Record = serde_json::from_slice(&bytes)
        .map_err(|_| invalid("Gate B keeper-attributed terminal record unestablished"))?;
    if record.schema != GATE_SCHEMA
        || &record.attempt != attempt
        || &record.export != export
        || record.execution_policy_sha256 != execution_policy
        || record.link_integrity_sha256 != integrity.0.record_sha256
    {
        return Err(invalid(
            "Gate B record crosses the selected execution or integrity decision",
        ));
    }
    require_sha(
        &record.gate_a_receipt_sha256,
        "Gate B checked Gate A receipt",
    )?;
    let link: LinkIntegrity = integrity
        .0
        .record("gate-b-link-integrity.json")?
        .ok_or_else(|| invalid("Gate B link integrity decision missing"))?;
    check_link(
        &integrity.0,
        &link,
        attempt,
        export,
        execution_policy,
        &record.harness.freeze_manifest_sha256,
    )?;
    let execution: Execution = serde_json::from_slice(
        &keeper.member("gate-b-terminal-execution", &record.execution_sha256)?,
    )
    .map_err(|_| invalid("malformed Gate B terminal execution"))?;
    if &execution.attempt != attempt
        || &execution.export != export
        || execution.gate_a_receipt_sha256 != record.gate_a_receipt_sha256
        || execution.execution_policy_sha256 != execution_policy
        || execution.link_integrity_sha256 != record.link_integrity_sha256
        || execution.linked_closure_sha256 != link.linked_closure_sha256
        || execution.executable_sha256 != link.executable_sha256
        || execution.exit_code != 0
        || !execution.exact_child_reaped
        || !execution.terminal_eof
        || !execution.writer_scope_settled
    {
        return Err(invalid(
            "Gate B exact child exit or terminal writer settlement unestablished",
        ));
    }
    check_run(&record, &execution, &link)?;
    let oracle = keeper.member("gate-b-oracle", &record.harness.cases_sha256)?;
    let terminal = keeper.member("gate-b-terminal", &execution.terminal_sha256)?;
    let checked = check_terminal_cases(
        case_ids,
        &oracle,
        &record.harness.cases_sha256,
        &terminal,
        &record.execution_sha256,
    )?;
    let cases_executed =
        u32::try_from(checked.len()).map_err(|_| invalid("too many Gate B cases"))?;
    let cases_passed = checked.iter().filter(|case| case.passed()).count() as u32;
    Ok(Some(GateBObservation {
        attempt: record.attempt,
        producer: record.producer,
        export: record.export,
        gate_a_receipt_sha256: record.gate_a_receipt_sha256,
        harness: record.harness,
        cases_executed,
        cases_passed,
        verdict: if cases_executed == cases_passed {
            GateBVerdict::Passed
        } else {
            GateBVerdict::Failed
        },
        result_sha256: keeper.record_sha256.clone(),
    }))
}
