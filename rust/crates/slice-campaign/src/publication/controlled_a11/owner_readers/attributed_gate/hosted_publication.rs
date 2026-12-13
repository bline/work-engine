//! Encode the trusted keeper's settled Run capture using Campaign's exact
//! case oracle. This codec creates no authority or independent observation.
use super::*;

pub struct HostedGateBRunCapture<'a> {
    pub producer: &'a str,
    pub harness: ObservedHarness,
    pub case_ids: &'a [String],
    pub oracle: &'a [u8],
    pub terminal: &'a [u8],
    pub run_intent_sha256: &'a str,
}

/// The keeper persists terminal and oracle bytes before these two members;
/// the result is the no-replace marker, written last.
pub struct HostedGateBRunMembers {
    pub execution: Vec<u8>,
    pub result: Vec<u8>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn encode(
    export: &CheckedControlledExport,
    policy: &str,
    link_integrity: &str,
    linked_closure: &str,
    executable: &str,
    build_settlement: &str,
    capture: HostedGateBRunCapture<'_>,
) -> Result<HostedGateBRunMembers> {
    encode_scope(
        export.attempt(),
        ExportIdentity {
            commit: export.commit().into(),
            tree: export.tree().into(),
            task_patch_digest: export.task_patch_digest().into(),
        },
        export.gate_a_digest(),
        policy,
        link_integrity,
        linked_closure,
        executable,
        build_settlement,
        capture,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn encode_scope(
    attempt: &A11AttemptKey,
    identity: ExportIdentity,
    gate_a: &str,
    policy: &str,
    link_integrity: &str,
    linked_closure: &str,
    executable: &str,
    build_settlement: &str,
    capture: HostedGateBRunCapture<'_>,
) -> Result<HostedGateBRunMembers> {
    let case_count = u32::try_from(capture.case_ids.len())
        .map_err(|_| invalid("too many hosted Gate B cases"))?;
    A11HarnessPin {
        freeze_manifest_sha256: capture.harness.freeze_manifest_sha256.clone(),
        freeze_entries_sha256: capture.harness.freeze_entries_sha256.clone(),
        freeze_entry_count: capture.harness.freeze_entry_count,
        harness_version: capture.harness.harness_version.clone(),
        cases_sha256: capture.harness.cases_sha256.clone(),
        case_count,
    }
    .validate()?;
    require_text(capture.producer, "hosted Gate B producer")?;
    for pin in [
        gate_a,
        policy,
        link_integrity,
        linked_closure,
        executable,
        build_settlement,
        capture.run_intent_sha256,
    ] {
        require_sha(pin, "hosted Gate B evidence")?;
    }
    let execution = bytes(&Execution {
        schema: HOSTED_RUN_SCHEMA.into(),
        attempt: attempt.clone(),
        export: identity.clone(),
        gate_a_receipt_sha256: gate_a.into(),
        execution_policy_sha256: policy.into(),
        link_integrity_sha256: link_integrity.into(),
        linked_closure_sha256: linked_closure.into(),
        executable_sha256: executable.into(),
        terminal_sha256: raw_sha256(capture.terminal),
        exit_code: 0,
        exact_child_reaped: true,
        terminal_eof: true,
        writer_scope_settled: true,
        hosted: Some(HostedRun {
            run_intent_sha256: capture.run_intent_sha256.into(),
            build_settlement_sha256: build_settlement.into(),
        }),
    })?;
    let execution_sha256 = raw_sha256(&execution);
    // A checked comparison mismatch is a readable failure; missing or
    // crossed rows are unestablished and do not get a result marker.
    check_terminal_cases(
        capture.case_ids,
        capture.oracle,
        &capture.harness.cases_sha256,
        capture.terminal,
        &execution_sha256,
    )?;
    let result = bytes(&Record {
        schema: GATE_SCHEMA.into(),
        attempt: attempt.clone(),
        producer: capture.producer.into(),
        export: identity,
        gate_a_receipt_sha256: gate_a.into(),
        harness: capture.harness,
        execution_policy_sha256: policy.into(),
        link_integrity_sha256: link_integrity.into(),
        execution_sha256,
    })?;
    Ok(HostedGateBRunMembers { execution, result })
}

fn bytes<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let bytes =
        serde_json::to_vec(value).map_err(|_| invalid("cannot encode hosted Gate B record"))?;
    if bytes.len() as u64 > RECORD_CAP {
        return Err(invalid("oversized hosted Gate B record"));
    }
    Ok(bytes)
}
