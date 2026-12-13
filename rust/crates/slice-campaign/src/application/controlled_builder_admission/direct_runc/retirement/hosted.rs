//! Campaign's join to the fixed hosted observer, not a second kernel
//! observer or an independent billing verdict. Only redacted evidence is
//! read here; the protected candidate is consumed separately by Gate A.
use super::{
    Common, CommonProof, ControlledAttemptKey, Result, Step, check_common, crossed, decode, is_sha,
    pinned,
};
use super::super::{DeploymentScope, PreparedLoop};
use crate::codec::raw_sha256;
use serde::Deserialize;
use serde_json::{Value, json};

pub(in super::super) const ARCHIVE: &str = "hosted-retirement.json";
const SCHEMA: &str = "work-engine.direct-runc.hosted-retirement.v2";
const TERMINAL: &str = "work-engine.direct-runc.hosted-terminal-join.v1";
const CORE_ARGV: &str = "/usr/bin/node\0/receiver/pi-one-init-core.mjs\0";

mod confinement;
#[cfg(test)]
pub(super) use confinement::test_fixture;
pub(crate) use confinement::HostedConfinement;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Proof {
    schema: String,
    attempt: ControlledAttemptKey,
    observer: Value,
    release_step_sha256: String,
    hosted_job_sha256: String,
    terminal_join_sha256: String,
    receiver_sha256: String,
    exit_sha256: String,
    containment_sha256: String,
    cleanup_sha256: String,
    frozen_workspace_sha256: String,
    released_volumes: Volumes,
    writer_boundary: Value,
    released_tool_root: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Volumes {
    workspace: Directory,
    state: Directory,
    spool: Directory,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Directory {
    device: u64,
    inode: u64,
    mount_id: u64,
}

impl Directory {
    fn matches(&self, raw: &Value) -> bool {
        serde_json::from_value::<Self>(raw.clone()).is_ok_and(|got| got == *self)
    }
}

fn hash(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| is_sha(s)).ok_or_else(crossed)
}

pub(in super::super) enum Selection {
    Hosted(HostedSelection),
    Inert(Value),
}

/// Scope-checked hosted document pinned to the attempt. Retirement and D7
/// consume this same selection rather than independently interpreting schema.
pub(in super::super) struct HostedSelection {
    document: Value,
    sha256: String,
}

fn prepared_loops_match(scope: DeploymentScope, selected: &Value) -> bool {
    let tool = &selected["workspace_tool_root"];
    scope.exact_prepared_loop(PreparedLoop::Receiver)
        .is_none_or(|(_, rdev)| selected["resources"]["root"]["device"].as_u64() == Some(rdev))
        && scope.exact_prepared_loop(PreparedLoop::WorkspaceTool)
            .is_none_or(|(number, rdev)| {
                tool["loop_number"].as_u64() == Some(u64::from(number))
                    && tool["loop_rdev"].as_u64() == Some(rdev)
                    && tool["root"]["device"].as_u64() == Some(rdev)
            })
}

/// Select solely from the exact pinned Host document and originating scope.
pub(in super::super) fn selection(
    scope: DeploymentScope,
    key: &ControlledAttemptKey,
    raw: &[u8],
) -> Result<Selection> {
    let sha256 = raw_sha256(raw);
    if sha256 != key.host_selection_sha256 {
        return Err(crossed());
    }
    let v = decode(raw)?;
    let schema = v["schema"].as_u64().ok_or_else(crossed)?;
    if !scope.matches_host_schema(schema) {
        return Err(crossed());
    }
    match schema {
        5 | 6
            if (scope != DeploymentScope::A11h || hash(&v["hosted_provider_binding_sha256"]).is_ok())
                && hash(&v["hosted_job_sha256"]).is_ok()
                && hash(&v["observer_executable_sha256"]).is_ok()
                && v["workspace_tool_root"].is_object()
                && prepared_loops_match(scope, &v)
                && v["continuation"].is_null()
                && v["successor_hold_sha256"].is_null() =>
        {
            Ok(Selection::Hosted(HostedSelection { document: v, sha256 }))
        }
        2..=4
            if v["hosted_job_sha256"].is_null()
                && v["observer_executable_sha256"].is_null()
                && v["workspace_tool_root"].is_null() =>
        {
            Ok(Selection::Inert(v))
        }
        _ => Err(crossed()),
    }
}

/// Observed source identity from the same retirement that the Campaign journals.
pub(in super::super) struct CheckedRetirement {
    pub(in super::super) digest: String,
    pub(in super::super) candidate_projection: String,
    pub(in super::super) confinement: Result<HostedConfinement>,
}

pub(in super::super) fn check(
    key: &ControlledAttemptKey,
    release: &str,
    history: &[Step],
    selection: &HostedSelection,
    mut read: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<CheckedRetirement> {
    if selection.sha256 != key.host_selection_sha256 {
        return Err(crossed());
    }
    let selected = &selection.document;
    let raw = read(ARCHIVE)?;
    let proof: Proof = serde_json::from_slice(&raw).map_err(|_| crossed())?;
    let volumes = &proof.released_volumes;
    let dirs = [&volumes.workspace, &volumes.state, &volumes.spool];
    if proof.schema != SCHEMA
        || hash(&selected["hosted_job_sha256"])? != proof.hosted_job_sha256
        || proof.released_tool_root != selected["workspace_tool_root"]
        || dirs.iter().enumerate().any(|(i, a)| {
            a.inode == 0
                || a.mount_id == 0
                || dirs[..i]
                    .iter()
                    .any(|b| a.device == b.device || a.mount_id == b.mount_id)
        })
    {
        return Err(crossed());
    }
    let common = check_common(
        key,
        release,
        history,
        &selected["unmounted_root"],
        CommonProof {
            one_init: true,
            attempt: &proof.attempt,
            release: &proof.release_step_sha256,
            receiver: &proof.receiver_sha256,
            exit: &proof.exit_sha256,
            containment: &proof.containment_sha256,
            cleanup: &proof.cleanup_sha256,
        },
        &mut read,
    )?;
    check_cuts(selected, volumes, &common)?;
    let ready = &common.ready;
    let receiver = &common.receipt["proof"];
    let attempt = json!(key);
    let init = &ready["applied"]["init"];
    let sid = &ready["sessionId"];
    let correlation = raw_sha256(
        &serde_json::to_vec(&json!([
            "work-engine.direct-runc.turn.v1",
            key.attempt_id,
            key.operation_id,
            sid
        ]))
        .map_err(|_| crossed())?,
    );
    if proof.observer != ready["observer"] || receiver["turnCorrelation"] != correlation {
        return Err(crossed());
    }
    // History/final files were checked by the observer while their spool was
    // live. Their digests are references, not authority to reopen ciphertext,
    // transcript, task frame, or any raw receiver byte in Campaign.
    hash(&receiver["branchSha256"])?;
    hash(&receiver["finalSha256"])?;

    let join = decode(&pinned(
        &mut read,
        "hosted-terminal-join.json",
        &proof.terminal_join_sha256,
    )?)?;
    if join["schema"] != TERMINAL
        || join["attempt"] != attempt
        || join["observer"] != proof.observer
        || join["releaseStepSha256"] != release
        || join["receiverSha256"] != proof.receiver_sha256
        || join["containmentSha256"] != proof.containment_sha256
        || join["frozenWorkspaceSha256"] != proof.frozen_workspace_sha256
    {
        return Err(crossed());
    }
    let frozen = decode(&pinned(
        &mut read,
        "workspace-frozen.json",
        &proof.frozen_workspace_sha256,
    )?)?;
    let seal = decode(&pinned(
        &mut read,
        "workspace-sealed.json",
        hash(&frozen["workspaceSealSha256"])?,
    )?)?;
    let placement = &selected["placement"];
    let keeper = &placement["mount_keeper"];
    let namespace = &placement["mount_namespace"];
    // Read back the same independently observed pre-entry holder boundary
    // at seal, freeze, and after ordinary unmount. Historical same-namespace
    // absence and idle-slot booleans are not substitutes for the new cut.
    let boundary = json!({"method":"keeper-private-tmpfs-superblock-ro.v1",
        "keeperNamespace":namespace, "keeper":keeper, "supervisor":common.supervisor});
    if frozen["schema"] != "work-engine.direct-runc.workspace-frozen.v2"
        || seal["schema"] != "work-engine.direct-runc.workspace-sealed.v2"
        || !namespace.is_object() || !namespace["device"].is_u64()
        || !namespace["inode"].as_u64().is_some_and(|n| n > 0)
        || keeper["runtime_id"] != key.attempt_id || keeper["boot_id"] != init["boot_id"]
        || !keeper["start_ticks"].as_u64().is_some_and(|n| n > 0)
        || !keeper["pid"].as_u64().is_some_and(|n| (2..=i32::MAX as u64).contains(&n))
        || [init, &proof.observer, &common.supervisor].iter().any(|g| g["pid"] == keeper["pid"])
        || proof.writer_boundary != boundary
        || [&frozen, &seal].iter().any(|doc| {
            doc["attempt"] != attempt
                || doc["observer"] != proof.observer
                || doc["writerBoundary"] != boundary
                || doc["workspaceSuperblockReadOnly"] != true
                || !volumes.workspace.matches(&doc["workspace"])
        })
        || &seal["receiver"] != init
        || frozen["sourceMember"] != "workspace-frozen-source"
        || frozen["receiverExited"] != true
        || frozen["independentManifestReadback"] != true
        || frozen["manifestSha256"] != hash(&seal["manifestSha256"])?
        || frozen["candidateProjectionSha256"] != hash(&seal["candidateProjectionSha256"])?
        || !seal["settledCalls"].as_u64().is_some_and(|n| n > 0)
        || ["toolSlotIdle", "cliEmpty", "soleReceiverLeaf"]
            .iter()
            .any(|k| seal[*k] != true)
    {
        return Err(crossed());
    }

    let account = decode(&pinned(
        &mut read,
        "hosted-accounting.json",
        hash(&join["hostAccountingSha256"])?,
    )?)?;
    let ledger = &account["ledger"];
    if account["schema"] != "work-engine.direct-runc.hosted-accounting.v2"
        || account["releaseSha256"] != release
        || account["frameSha256"] != receiver["frameSha256"]
        || account["frameBytes"] != receiver["frameBytes"]
        || ledger["attemptId"] != key.attempt_id
        || ledger["operationId"] != key.operation_id
        || &ledger["sessionId"] != sid
        || ledger["turnCorrelation"] != correlation
        || ledger["requestCount"] != receiver["providerRequests"]
        || !checked_usage(ledger, receiver)
        || ledger["manifestSha256"] != seal["manifestSha256"]
        || ledger["settlementsSha256"] != hash(&seal["settlementsSha256"])?
    {
        return Err(crossed());
    }
    hash(&ledger["routesSha256"])?;
    Ok(CheckedRetirement {
        digest: raw_sha256(&raw),
        candidate_projection: hash(&frozen["candidateProjectionSha256"])?.into(),
        confinement: confinement::read(
            selection,
            &common,
            &history[4].witness_sha256, // Running's applied Ready witness, checked by check_common.
        ),
    })
}

/// The observer compared the two independently attributed sources before
/// retirement. Rejoin the redacted per-attempt fields from the exact archives;
/// neither the spend sum nor the count can replace them.
fn checked_usage(ledger: &Value, receiver: &Value) -> bool {
    let (Some(n), Some(charges), Some(observed)) = (
        ledger["requestCount"].as_u64(), ledger["charges"].as_array(),
        receiver["requestUsage"].as_array(),
    ) else { return false; };
    // This route selects the 12-request Codex subscription attachment.
    if !(1..=12).contains(&n) || charges.len() as u64 != n || observed.len() as u64 != n {
        return false;
    }
    charges.iter().zip(observed).enumerate().all(|(i, (charge, seen))| {
        let usage = &charge["usage"];
        let parts = ["input", "cacheRead", "cacheWrite", "output"];
        let sum = parts.iter().try_fold(0_u32, |acc, field| {
            acc.checked_add(u32::try_from(usage[field].as_u64()?).ok()?)
        });
        charge["request"] == i as u64 + 1 && charge["attempt"] == 1
            && charge["disposition"] == "completed"
            && seen["request"] == charge["request"] && seen["attempt"] == charge["attempt"]
            && seen["usage"] == *usage && usage.as_object().is_some_and(|obj| obj.len() == 5)
            && sum.is_some() && sum.map(u64::from) == usage["totalTokens"].as_u64()
    })
}

fn check_cuts(selected: &Value, volumes: &Volumes, common: &Common) -> Result<()> {
    let (held, running) = common.raw_cuts.as_ref().ok_or_else(crossed)?;
    let stdio = &common.ready["applied"]["stdio"];
    let same = &common.first["applied"]["stdio"] == stdio;
    let mut ids = Vec::new();
    for field in ["input", "stdout", "stderr", "relay"] {
        let id = &stdio[field];
        if !id["device"].is_u64()
            || !id["inode"].as_u64().is_some_and(|n| n > 0)
            || ids.contains(&id)
        {
            return Err(crossed());
        }
        ids.push(id);
    }
    let fd3 = json!({"identity":stdio["relay"], "kind":"fifo", "access":0}); // Linux O_RDONLY
    let stream = &running["control"]["entry.running.stream"];
    let argv = &running["sources"]["cmdline"];
    let cut_shape = |raw: &Value, applied: &Value| {
        let sources = &raw["sources"];
        raw["control"].get("stdio.relaySelection") == Some(&Value::Null)
            && sources["stdio.3.expected"] == fd3
            && sources["stdio.3.metadata"].as_array().is_some_and(|m| {
                m.len() == 5
                    && m[0] == stdio["relay"]["device"]
                    && m[1] == stdio["relay"]["inode"]
                    && m[2] == 0o010000
                    && m[3] == 0
                    && m[4] == 0 // sealed FIFO
            })
            && volumes.spool.matches(&sources["directory.spool.expected"])
            && ["directory.profile.expected", "directory.config.expected"]
                .iter()
                .all(|n| {
                    sources[*n]["device"] == volumes.state.device
                        && sources[*n]["mount_id"] == volumes.state.mount_id
                })
            && applied["applied"]["seccompConversionSha256"]
                == selected["policy"]["seccomp_conversion_sha256"]
    };
    let held_control = &held["control"];
    let running_control = &running["control"];
    if !same
        || !cut_shape(held, &common.first)
        || !cut_shape(running, &common.ready)
        || hash(&selected["policy"]["seccomp_conversion_sha256"]).is_err()
        || held_control["entry.held.pipeEndpoints"]["requested"] != *stdio
        || held_control["entry.held.pipeEndpoints"]["retained"]
            != json!({"stdout":stdio["stdout"], "stderr":stdio["stderr"]})
        || [
            "entry.held.pipes",
            "entry.held.seal",
            "entry.held.preparation",
        ]
        .iter()
        .any(|k| held_control.get(k) != Some(&Value::Null))
        || running_control["entry.running.marker"] != common.ready["sessionId"]
        || running_control.get("entry.running.poll") != Some(&Value::Null)
        || stream["sha256"] != hash(&common.ready["stdoutHeldSha256"])?
        || stream["count"] != false
        || stream["eof"] != false
        || !stream["length"].as_u64().is_some_and(|n| n > 0)
        || argv["text"] != CORE_ARGV
        || argv["sha256"] != raw_sha256(CORE_ARGV.as_bytes())
        || running["sources"].get("cmdline.check") != Some(&Value::Null)
        || running["sources"].get("environ.check") != Some(&Value::Null)
    {
        return Err(crossed());
    }
    Ok(())
}
