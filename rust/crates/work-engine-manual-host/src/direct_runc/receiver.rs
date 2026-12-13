//! Checks the fixed receiver's exclusive inherited stdout and direct read
//! channel, then joins its exact task transcript with the retired output.
use super::resources::{fd_path, is_sha, open, read_limit};
use super::{InitGeneration, InputIdentity, ReceiverPrincipal, invalid};
use crate::pi_docker::coding::{
    HOSTED_BATTERY_PROFILE, ONE_INIT_CORE_HISTORY, core_task_messages,
    hosted::{CodexUsage, OneInitRequestUsage}, turn_correlation as cohort_correlation,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use slice_campaign_identity::ControlledAttemptKey;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;

pub(super) const PROMPT: &str = "Work Engine governed receiver transport fixture.";
const SCHEMA: &str = "work-engine.pi-coding-lifecycle-fixture.v1";
const MARKER: &str = "work-engine.governed-synthetic.v1";

fn parse_frames(bytes: &[u8]) -> io::Result<Vec<Value>> {
    if bytes.is_empty() || bytes.last() != Some(&b'\n') {
        return Err(invalid("receiver frame stream not complete"));
    }
    bytes[..bytes.len() - 1]
        .split(|b| *b == b'\n')
        .map(|b| serde_json::from_slice(b).map_err(io::Error::from))
        .collect()
}

fn session(s: &Value) -> Option<&str> {
    let s = s.as_str()?;
    if s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                matches!(b, b'a'..=b'f' | b'0'..=b'9')
            }
        })
    {
        Some(s)
    } else {
        None
    }
}

/// Direct realization uses an independently observed *single* init for both
/// the task-free Held cut and release. This is not a pair of RuntimeTasks and
/// cannot be substituted for the original/successor ReleasePins contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum HeldBinding {
    OneInit {
        init: InitGeneration,
        session_id: String,
        stdin: InputIdentity,
        ready_sha256: String,
    },
}

impl HeldBinding {
    /// Both the supervisor and observer derive the same binding from the
    /// applied cut each independently owns or has verified. A runtime ID or
    /// a Ready frame alone cannot create the binding.
    pub(super) fn from_checked_ready(
        attempt: &ControlledAttemptKey,
        init: &InitGeneration,
        session_id: &str,
        stdin: InputIdentity,
        ready_sha256: &str,
        applied_ready: &Value,
    ) -> io::Result<Self> {
        if init.runtime_id != attempt.attempt_id
            || init.pid <= 1
            || init.start_ticks == 0
            || stdin.inode == 0
            || session(&json!(session_id)).is_none()
            || !is_sha(ready_sha256)
            || applied_ready["attempt"] != json!(attempt)
            || applied_ready["applied"]["init"] != json!(init)
            || applied_ready["applied"]["running"] != true
            || applied_ready["sessionId"] != session_id
            || applied_ready["applied"]["stdio"]["input"] != json!(stdin)
        {
            return Err(invalid("one-init binding differs from checked Held"));
        }
        Ok(Self::OneInit {
            init: init.clone(),
            session_id: session_id.into(),
            stdin,
            ready_sha256: ready_sha256.into(),
        })
    }

    pub(super) fn check_live(
        &self,
        init_now: &InitGeneration,
        stdin_now: InputIdentity,
    ) -> io::Result<()> {
        match self {
            Self::OneInit { init, stdin, .. } if init == init_now && *stdin == stdin_now => Ok(()),
            _ => Err(invalid(
                "one-init generation or input changed before release",
            )),
        }
    }
}

fn idle(v: &Value, id: &str) -> bool {
    v["sessionId"] == id && v["idle"] == true && v["observedMs"].as_u64().is_some()
}

pub(super) fn ready(stdout: &[u8], pipe: InputIdentity) -> io::Result<String> {
    checked_ready(stdout, pipe, SCHEMA)
}

pub(super) fn hosted_ready(stdout: &[u8], pipe: InputIdentity) -> io::Result<String> {
    checked_ready(stdout, pipe, HOSTED_BATTERY_PROFILE)
}

fn checked_ready(stdout: &[u8], pipe: InputIdentity, schema: &str) -> io::Result<String> {
    let frames = parse_frames(stdout)?;
    let [v] = frames.as_slice() else {
        return Err(invalid("receiver did not emit exactly one Held frame"));
    };
    let id =
        session(&v["sessionId"]).ok_or_else(|| invalid("receiver session identity unavailable"))?;
    let c = &v["directStdin"];
    let denied = c["denied"]
        .as_array()
        .ok_or_else(|| invalid("receiver did not measure pipe reopen denial"))?;
    let denied_write = |v: &Value| matches!(v.as_str(), Some("EACCES" | "EPERM"));
    if v["schema"] != schema
        || v["type"] != "ready"
        || (schema == HOSTED_BATTERY_PROFILE && v["historyFormat"] != ONE_INIT_CORE_HISTORY)
        || v["tools"] != json!([])
        || !idle(&v["snapshot"], id)
        || c["device"] != pipe.device.to_string()
        || c["inode"] != pipe.inode.to_string()
        || !matches!(denied.as_slice(), [proc, alias] if denied_write(proc) && (denied_write(alias) || alias == "ENOENT"))
    {
        return Err(invalid("receiver Held is crossed, unsealed, or not idle"));
    }
    Ok(id.into())
}

// Contains task bytes. Do not derive Debug or serialize into an archive.
#[derive(Serialize)]
pub(super) struct Frame {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "invocationId")]
    pub invocation_id: String,
    #[serde(rename = "turnCorrelation")]
    pub correlation: String,
    prompt: String,
    #[serde(rename = "workspaceTools")]
    workspace_tools: bool,
    #[serde(rename = "consumptionDeadlineMs")]
    pub deadline_ms: u64,
}

// Operator-selected compact task. Approval of these input coordinates is
// not the protected source or a grant to deliver it. The wire bound is
// verified on the separate approved artifact by the real encoder below.
pub(super) const HOSTED_TASK_SHA256: &str =
    "90303c97192b9827a4be3942653f3aac5fce173d3d3963728bf2d50219e92de6";
pub(super) const HOSTED_TASK_BYTES: u64 = 1814;
pub(super) const HOSTED_TASK_TOOLS_WIRE_BOUND: usize = 2137;
const _: () = assert!(HOSTED_TASK_TOOLS_WIRE_BOUND <= super::pipe::ATOMIC_INPUT_BYTES);

impl Frame {
    pub(super) fn check_hosted_task(key: &ControlledAttemptKey) -> io::Result<()> {
        if !is_sha(&key.operation_id)
            || key.task_sha256 != HOSTED_TASK_SHA256
            || key.task_byte_bound != HOSTED_TASK_BYTES
        {
            return Err(invalid("Campaign key does not select the compact hosted task"));
        }
        Ok(())
    }

    pub(super) fn check_task(key: &ControlledAttemptKey) -> io::Result<()> {
        if !is_sha(&key.operation_id)
            || key.task_sha256 != crate::digest(PROMPT.as_bytes())
            || key.task_byte_bound < PROMPT.len() as u64
        {
            return Err(invalid("Campaign key does not select the fixed inert task"));
        }
        Ok(())
    }

    pub(super) fn new(
        key: &ControlledAttemptKey,
        sid: String,
        deadline_ms: u64,
    ) -> io::Result<Self> {
        Self::check_task(key)?;
        Self::from_authorized_task(key, sid, deadline_ms, PROMPT.as_bytes().to_vec(), false)
    }

    /// Offline selector calculation on the owner-approved input, never a
    /// read from the protected runtime source. UUID/operation/correlation
    /// fields have a fixed safe alphabet and width. Use the longest valid
    /// deadline and tool flag to bound every real same-profile frame.
    pub(super) fn selection_wire_bound(
        key: &ControlledAttemptKey,
        approved: Vec<u8>,
        workspace_tools: bool,
    ) -> io::Result<usize> {
        Ok(Self::from_authorized_task(
            key,
            "00000000-0000-0000-0000-000000000000".into(),
            (1 << 53) - 1,
            approved,
            workspace_tools,
        )?
        .bytes()?
        .len())
    }

    /// The launcher obtains `task` within the one-use release callback, not
    /// during Held preparation. The Campaign key, not receiver config or the
    /// caller's assertion, identifies the exact bytes.
    pub(super) fn from_authorized_task(
        key: &ControlledAttemptKey,
        sid: String,
        deadline_ms: u64,
        task: Vec<u8>,
        workspace_tools: bool,
    ) -> io::Result<Self> {
        if task.is_empty()
            || task.len() as u64 > key.task_byte_bound
            || task.len() >= super::pipe::ATOMIC_INPUT_BYTES
            || crate::digest(&task) != key.task_sha256
            || !is_sha(&key.operation_id)
        {
            return Err(invalid("released bytes are not the bounded approved task"));
        }
        let prompt = String::from_utf8(task).map_err(|_| invalid("task is not UTF-8"))?;
        if deadline_ms == 0 || deadline_ms >= (1 << 53) || session(&json!(sid)).is_none() {
            return Err(invalid("receiver session or consumption deadline differs"));
        }
        Ok(Self {
            kind: "bridge_prompt".into(),
            session_id: sid.clone(),
            invocation_id: key.operation_id.clone(),
            correlation: turn_correlation(key, &sid)?,
            prompt,
            workspace_tools,
            deadline_ms,
        })
    }

    pub(super) fn bytes(&self) -> io::Result<Vec<u8>> {
        let mut raw = serde_json::to_vec(self)?;
        raw.push(b'\n');
        if raw.len() > super::pipe::ATOMIC_INPUT_BYTES {
            return Err(invalid(
                "task frame cannot be delivered as one atomic write",
            ));
        }
        Ok(raw)
    }

    fn details(&self) -> Value {
        json!({"invocationId":self.invocation_id,"turnCorrelation":self.correlation,"prompt_sha256":crate::digest(self.prompt.as_bytes())})
    }
}

fn turn_correlation(key: &ControlledAttemptKey, sid: &str) -> io::Result<String> {
    Ok(cohort_correlation(&key.attempt_id, &key.operation_id, sid)?)
}

fn history_usage(messages: &Value, requests: u64) -> io::Result<Vec<OneInitRequestUsage>> {
    let crossed = || invalid("hosted Codex history usage is missing, ambiguous or crossed");
    if !(1..=u64::from(super::hosted::MAX_PROVIDER_REQUESTS)).contains(&requests) {
        return Err(crossed());
    }
    let mut observed = Vec::new();
    for message in messages.as_array().ok_or_else(crossed)?.iter().filter(|m| m["role"] == "assistant") {
        let request = observed.len() as u64 + 1;
        if request > requests
            || message["provider"] != "openai-codex"
            || message["model"] != "gpt-6-luna"
            || message["stopReason"] != if request == requests { "stop" } else { "toolUse" }
        {
            return Err(crossed());
        }
        let usage = CodexUsage::pi(&message["usage"]).ok_or_else(crossed)?;
        // The protected hosted selection and its reservation set allow one
        // attempt per request. Its receiver has no fallback-attempt channel.
        observed.push(OneInitRequestUsage { request, attempt: 1, usage });
    }
    if observed.len() as u64 != requests {
        return Err(crossed());
    }
    Ok(observed)
}

fn check_usage_frames(frames: &[Value], proof: &Value, task_hash: &str) -> io::Result<()> {
    let crossed = || invalid("hosted Codex completion did not match request and terminal history");
    let requests: Vec<OneInitRequestUsage> = serde_json::from_value(proof["requestUsage"].clone())?;
    let mut responses = requests.iter().peekable();
    let mut pending = false;
    let mut history = false;
    for frame in frames {
        match frame["type"].as_str() {
            Some("coding_provider_request") => {
                let wanted = responses.peek().ok_or_else(crossed)?;
                if pending || history || frame["id"] != wanted.request
                    || frame["invocationId"] != proof["invocationId"]
                    || frame["turnCorrelation"] != proof["turnCorrelation"]
                    || frame["prompt_sha256"] != task_hash
                    || frame["producer"] != crate::pi_docker::ONE_INIT_PI_PRODUCER
                    || frame["requestModel"]["provider"] != "openai-codex"
                    || frame["requestModel"]["id"] != "gpt-6-luna"
                {
                    return Err(crossed());
                }
                pending = true;
            }
            Some("provider_complete") => {
                let wanted = responses.next().ok_or_else(crossed)?;
                if !pending || history || frame["id"] != wanted.request
                    || frame["stopReason"] != if responses.peek().is_some() { "toolUse" } else { "stop" }
                    || CodexUsage::pi(&frame["usage"]) != Some(wanted.usage)
                {
                    return Err(crossed());
                }
                pending = false;
            }
            Some("coding_history") => {
                if pending || responses.peek().is_some() || history {
                    return Err(crossed());
                }
                history = true;
            }
            _ => {}
        }
    }
    if !history || pending || responses.peek().is_some() {
        return Err(crossed());
    }
    Ok(())
}

/// Terminal readback for the hosted one-init receiver. The attributed history
/// and completion come from the observer's pipe (spooled frames are expanded
/// only after digest readback); the two records come from the independently
/// retained output directory. No path to the raw task is accepted here.
pub(super) fn checked_hosted_consumption(
    key: &ControlledAttemptKey,
    binding: &HeldBinding,
    release: &Value,
    deadline_ms: u64,
    attributed_history: &Value,
    attributed_complete: &Value,
    history_file: &[u8],
    final_file: &[u8],
) -> io::Result<Value> {
    let HeldBinding::OneInit {
        init, session_id: sid, ..
    } = binding;
    let schema = HOSTED_BATTERY_PROFILE;
    let history: Value = serde_json::from_slice(history_file)?;
    let final_doc: Value = serde_json::from_slice(final_file)?;
    let frame_sha = release["frameSha256"].as_str().filter(|s| is_sha(s));
    let frame_bytes = release["bytes"].as_u64().filter(|len|
        (1..=super::pipe::ATOMIC_INPUT_BYTES as u64).contains(len));
    if init.runtime_id != key.attempt_id
        || session(&json!(sid)).is_none()
        || frame_sha.is_none() || frame_bytes.is_none()
        || !release["stepSha256"].as_str().is_some_and(is_sha)
        || attributed_history["schema"] != schema
        || attributed_complete["schema"] != schema
        || attributed_complete["type"] != "complete"
        || attributed_complete["historyFormat"] != ONE_INIT_CORE_HISTORY
        || attributed_complete["sessionId"] != *sid
        || attributed_complete["id"] != key.operation_id
        || history["type"] != "coding_history"
        || history["historyFormat"] != ONE_INIT_CORE_HISTORY
        || history["producer"] != crate::pi_docker::ONE_INIT_PI_PRODUCER
        || history["sessionId"] != *sid
        || history["invocationId"] != key.operation_id
        || history["oneInitInput"] != json!({
            "frameSha256": frame_sha, "frameBytes": frame_bytes,
            "turnCorrelation": turn_correlation(key, sid)?,
            "consumptionDeadlineMs": deadline_ms,
        })
        || !idle(&history["snapshot"], sid)
        || history["snapshot"]["observedMs"].as_u64().is_none_or(|ms| ms >= deadline_ms)
        || final_doc["schema"] != schema
        || final_doc["historyFormat"] != ONE_INIT_CORE_HISTORY
        || final_doc["producer"] != history["producer"]
        || final_doc["sessionId"] != *sid
        || final_doc["messages"] != history["messages"]
        || final_doc["provider"] != "openai-codex"
        || final_doc["model"] != "gpt-6-luna"
        || final_doc["provider"] != history["snapshot"]["model"]["provider"]
        || final_doc["model"] != history["snapshot"]["model"]["id"]
        || final_doc["provider"] != attributed_complete["provider"]
        || final_doc["counts"] != attributed_complete["counts"]
        || final_doc["counts"]["resets"] != 0
        || final_doc["counts"]["providerRequests"].as_u64().is_none_or(|n| n == 0)
    {
        return Err(invalid("hosted one-init terminal evidence crossed or incomplete"));
    }
    let mut from_pipe = attributed_history.clone();
    from_pipe.as_object_mut().ok_or_else(|| invalid("hosted history is not an object"))?
        .remove("schema");
    if from_pipe != history {
        return Err(invalid("hosted history pipe and retired output differ"));
    }
    let messages = &history["messages"];
    if !core_task_messages(messages, &key.task_sha256, key.task_byte_bound, None)
        || messages.as_array().and_then(|m| m.last()).is_none_or(|last| {
            last["role"] != "assistant" || last["stopReason"] != "stop"
        })
    {
        return Err(invalid("Pi Core transcript does not show one completed same-session task"));
    }
    let requests = final_doc["counts"]["providerRequests"].as_u64()
        .ok_or_else(|| invalid("hosted Codex request count absent"))?;
    let usage = history_usage(messages, requests)?;
    Ok(json!({
        "sessionId":sid, "invocationId":key.operation_id, "taskSha256":key.task_sha256,
        "turnCorrelation":history["oneInitInput"]["turnCorrelation"],
        "deadlineMs":deadline_ms, "frameSha256":frame_sha, "frameBytes":frame_bytes,
        "providerRequests":requests, "requestUsage":usage,
        "branchSha256":crate::digest(history_file), "finalSha256":crate::digest(final_file),
    }))
}

const MAX_HOSTED_OBSERVATION: u64 = 1024 * 1024;

/// Check the two retired volatile copies and the already attributed pipe.
/// The resulting archive contains only this proof, never the raw stream.
pub(super) fn hosted_consumed(
    stdout: &[u8],
    key: &ControlledAttemptKey,
    binding: &HeldBinding,
    release: &Value,
    deadline_ms: u64,
    spool: &File,
    principal: ReceiverPrincipal,
) -> io::Result<Value> {
    let frames = parse_frames(stdout)?;
    let HeldBinding::OneInit { session_id, .. } = binding;
    let schema = crate::pi_docker::coding::HOSTED_BATTERY_PROFILE;
    let Some(complete) = frames.last() else {
        return Err(invalid("no attributed hosted completion"));
    };
    let mut history = frames.iter().filter(|f| f["type"] == "coding_history");
    let Some(wrapper) = history.next() else {
        return Err(invalid("no attributed hosted history"));
    };
    if history.next().is_some()
        || frames.iter().filter(|f| f["type"] == "complete").count() != 1
        || complete["counts"]["providerRequests"] !=
            frames.iter().filter(|f| f["type"] == "coding_provider_request").count()
        || frames.iter().any(|f| f["schema"] != schema || f["sessionId"] != *session_id || f["type"] == "error")
    {
        return Err(invalid("crossed or duplicated hosted terminal stream"));
    }
    let expanded = if let Some(reference) = wrapper.get("observationSpool") {
        let Some(n) = wrapper["observationSequence"].as_u64().filter(|&n| n != 0) else {
            return Err(invalid("hosted history spool sequence absent"));
        };
        let leaf = format!("observation-{n}.json");
        let raw = read_output(spool, &leaf, principal, MAX_HOSTED_OBSERVATION)?;
        if reference["path"] != leaf || reference["bytes"] != raw.len()
            || reference["sha256"] != crate::digest(&raw)
        {
            return Err(invalid("hosted history spool reference crossed"));
        }
        Some(serde_json::from_slice(&raw)?)
    } else {
        None
    };
    let branch = read_output(spool, &format!("coding-history-{}.json", key.operation_id), principal, MAX_HOSTED_OBSERVATION)?;
    let final_doc = read_output(spool, "coding-native-history.json", principal, MAX_HOSTED_OBSERVATION)?;
    let proof = checked_hosted_consumption(
        key, binding, release, deadline_ms, expanded.as_ref().unwrap_or(wrapper), complete,
        &branch, &final_doc,
    )?;
    check_usage_frames(&frames, &proof, &key.task_sha256)?;
    Ok(proof)
}

fn output(file: &File, name: &str, principal: ReceiverPrincipal) -> io::Result<Vec<u8>> {
    read_output(file, name, principal, 65536)
}

fn read_output(file: &File, name: &str, principal: ReceiverPrincipal, limit: u64) -> io::Result<Vec<u8>> {
    let out = open(&fd_path(file).join(name), false)?;
    let m = out.metadata()?;
    if !m.is_file()
        || m.uid() != principal.uid
        || m.gid() != principal.gid
        || m.nlink() != 1
        || m.mode() & 0o7777 != 0o600
        || m.dev() != file.metadata()?.dev()
        || !(1..=limit).contains(&m.len())
    {
        return Err(invalid("receiver output artifact is not exact and private"));
    }
    out.sync_all()?;
    let raw = read_limit(out, limit)?;
    if raw.len() as u64 != m.len() {
        return Err(invalid("receiver output changed during retirement"));
    }
    Ok(raw)
}

pub(super) struct Consumed {
    pub evidence: Value,
    pub branch: Vec<u8>,
    pub final_doc: Vec<u8>,
}

pub(super) fn consumed(
    stdout: &[u8],
    pipe: InputIdentity,
    frame: &Frame,
    file: &File,
    principal: ReceiverPrincipal,
) -> io::Result<Consumed> {
    let frames = parse_frames(stdout)?;
    let [opened, history, complete] = frames.as_slice() else {
        return Err(invalid("not the single-transaction receiver stream"));
    };
    let sid = ready(
        &[serde_json::to_vec(opened)?, b"\n".to_vec()].concat(),
        pipe,
    )?;
    let proof = format!("coding-history-{}.json", frame.invocation_id);
    let mut names = fs::read_dir(fd_path(file))?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    if names
        != [
            std::ffi::OsString::from(&proof),
            std::ffi::OsString::from("coding-native-history.json"),
        ]
    {
        return Err(invalid("receiver output inventory differs"));
    }
    let proof_bytes = output(file, &proof, principal)?;
    let final_bytes = output(file, "coding-native-history.json", principal)?;
    let proof: Value = serde_json::from_slice(&proof_bytes)?;
    let final_doc: Value = serde_json::from_slice(&final_bytes)?;
    let branch = proof["branch"]
        .as_array()
        .ok_or_else(|| invalid("Pi branch missing"))?;
    let marker_entries = branch
        .iter()
        .filter(|e| {
            !matches!(
                e["type"].as_str(),
                Some("model_change" | "thinking_level_change")
            )
        })
        .collect::<Vec<_>>();
    let zero = json!({"providerRequests":0,"resets":0});
    if sid != frame.session_id
        || history["schema"] != SCHEMA
        || complete["schema"] != SCHEMA
        || history["sessionId"] != sid
        || complete["sessionId"] != sid
        || history["type"] != "coding_history"
        || complete["type"] != "complete"
        || complete["provider"] != "disabled_fixture"
        || complete["counts"] != zero
        || proof["type"] != "coding_history"
        || proof["sessionId"] != sid
        || proof["invocationId"] != frame.invocation_id
        || !idle(&proof["snapshot"], &sid)
        || proof["snapshot"]["observedMs"]
            .as_u64()
            .is_none_or(|t| t >= frame.deadline_ms)
        || proof["header"]["id"] != sid
        || proof["header"]["cwd"] != "/workspace"
        || !matches!(marker_entries.as_slice(), [e] if e["type"] == "custom_message" && e["customType"] == MARKER
            && e["display"] == false && e["content"] == PROMPT && e["details"] == frame.details()
            && e["id"].as_str().is_some_and(|s| !s.is_empty()) && e["id"] == proof["leafId"])
        || ["invocationId", "branch", "snapshot", "header", "leafId"]
            .into_iter()
            .any(|key| history[key] != proof[key])
        || final_doc["schema"] != SCHEMA
        || final_doc["sessionId"] != sid
        || final_doc["header"] != proof["header"]
        || final_doc["provider"] != "disabled_fixture"
        || final_doc["counts"] != zero
        || !final_doc["messages"].as_array().is_some_and(|messages| {
            matches!(messages.as_slice(), [e]
            if e["role"] == "custom" && e["customType"] == MARKER && e["display"] == false
                && e["content"] == PROMPT && e["details"] == frame.details())
        })
        || final_doc["entries"] != proof["branch"]
    {
        return Err(invalid(
            "independent Pi branch readback does not prove exact frame consumption",
        ));
    }
    file.sync_all()?;
    let frame_bytes = frame.bytes()?;
    Ok(Consumed {
        evidence: json!({"sessionId":sid,"invocationId":frame.invocation_id,
            "taskSha256":crate::digest(frame.prompt.as_bytes()),"deadlineMs":frame.deadline_ms,
            "frameSha256":crate::digest(&frame_bytes),"frameBytes":frame_bytes.len(),
            "outputSha256":crate::digest(stdout),"branchSha256":crate::digest(&proof_bytes),
            "finalSha256":crate::digest(&final_bytes)}),
        branch: proof_bytes,
        final_doc: final_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use slice_campaign_identity::{Baseline, CampaignIdentity, CampaignRevision};

    fn fixture_key() -> ControlledAttemptKey {
        ControlledAttemptKey {
            root_id: "fixture-root".into(),
            identity: CampaignIdentity {
                run_id: "fixture".into(),
                slice_number: 1,
                attempt_id: "fixture".into(),
                plan_version: "v1".into(),
            },
            revision: CampaignRevision::new("1".repeat(64)).unwrap(),
            baseline: Baseline {
                accepted_commit: "a".repeat(40),
                accepted_tree: "b".repeat(40),
                inter_slice_commit: "a".repeat(40),
            },
            objective_sha256: "2".repeat(64),
            approval_id: "not-authority".into(),
            approval_sha256: "3".repeat(64),
            attempt_id: "4".repeat(64),
            operation_id: "5".repeat(64),
            server_job_sha256: "6".repeat(64),
            host_selection_sha256: "7".repeat(64),
            task_sha256: "8".repeat(64),
            task_byte_bound: 500,
            expires_at_unix_ms: 100,
        }
    }

    #[test]
    fn actual_task_checks_digest_utf8_and_wire_length() {
        let mut key = fixture_key();
        let sid = "00000000-0000-0000-0000-000000000000";
        let task = "task\ný".as_bytes();
        key.task_sha256 = crate::digest(task);
        let encode = |key: &ControlledAttemptKey, task: &[u8]| {
            Frame::from_authorized_task(key, sid.into(), 20, task.to_vec(), true)?.bytes()
        };
        let raw = encode(&key, task).unwrap();
        assert_eq!(raw.last(), Some(&b'\n'));
        let frame: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(frame["prompt"], "task\ný");
        assert_eq!(frame["workspaceTools"], true);
        assert!(encode(&key, b"wrong").is_err());
        key.task_byte_bound = 1;
        assert!(encode(&key, task).is_err());
        key.task_sha256 = crate::digest(&[255]);
        assert!(encode(&key, &[255]).is_err());
        let escaped = vec![0; 1000];
        key.task_byte_bound = escaped.len() as u64;
        key.task_sha256 = crate::digest(&escaped);
        assert!(encode(&key, &escaped).is_err());
    }

    #[test]
    #[ignore = "requires the external, owner-approved offline selection artifact"]
    fn compact_a11_selection_uses_actual_atomic_encoder() {
        let path = std::env::var_os("WORK_ENGINE_A11_SELECTED_TASK").expect("offline selection path");
        let approved = std::fs::read(path).unwrap();
        let mut key = fixture_key();
        key.task_sha256 = "90303c97192b9827a4be3942653f3aac5fce173d3d3963728bf2d50219e92de6".into();
        key.task_byte_bound = 1814;
        assert_eq!(approved.len() as u64, key.task_byte_bound);
        assert_eq!(Frame::selection_wire_bound(&key, approved.clone(), true).unwrap(), 2137);
        assert_eq!(Frame::selection_wire_bound(&key, approved.clone(), false).unwrap(), 2138);
        let mut changed = approved;
        changed[0] ^= 1;
        assert!(Frame::selection_wire_bound(&key, changed, true).is_err());
        assert!(2138 <= super::super::pipe::ATOMIC_INPUT_BYTES);
    }

    #[test]
    fn hosted_consumption_requires_both_exact_fd0_frame_and_real_user_message() {
        let mut key = fixture_key();
        let sid = "00000000-0000-0000-0000-000000000001";
        let prompt = "exact authorized task";
        key.task_sha256 = crate::digest(prompt.as_bytes());
        let raw = Frame::from_authorized_task(&key, sid.into(), 20, prompt.as_bytes().to_vec(), true)
            .unwrap().bytes().unwrap();
        let binding = HeldBinding::OneInit {
            init: InitGeneration { runtime_id: key.attempt_id.clone(), boot_id: "boot".into(), pid: 41, start_ticks: 50 },
            session_id: sid.into(),
            stdin: InputIdentity { device: 1, inode: 2 },
            ready_sha256: "a".repeat(64),
        };
        let schema = crate::pi_docker::coding::HOSTED_BATTERY_PROFILE;
        let release = json!({"stepSha256":"b".repeat(64),"frameSha256":crate::digest(&raw),"bytes":raw.len()});
        let complete = json!({"type":"complete","schema":schema,"sessionId":sid,
            "id":key.operation_id,"historyFormat":ONE_INIT_CORE_HISTORY,"provider":"openai-codex","counts":{"providerRequests":1,"resets":0}});
        let check = |release: &Value, history: &Value, pipe_edit: Option<(&str, Value)>| {
            let mut piped = history.clone();
            piped["schema"] = json!(schema);
            if let Some((key, value)) = pipe_edit { piped[key] = value; }
            let final_doc = json!({"schema":schema,"sessionId":sid,"historyFormat":ONE_INIT_CORE_HISTORY,
                "producer":history["producer"],"messages":history["messages"],"model":"gpt-6-luna",
                "provider":complete["provider"],"counts":complete["counts"]});
            checked_hosted_consumption(&key, &binding, release, 20, &piped, &complete,
                &serde_json::to_vec(history).unwrap(), &serde_json::to_vec(&final_doc).unwrap())
        };
        let messages = json!([
            {"role":"system","content":"You are a Work Engine coding builder. Follow the released task within the admitted workspace capabilities."},
            {"role":"user","content":[{"type":"text","text":prompt}]},
            {"role":"assistant","provider":"openai-codex","model":"gpt-6-luna","stopReason":"stop",
             "content":[{"type":"text","text":"done"}],
             "usage":{"input":60,"cacheRead":30,"cacheWrite":10,"output":20,"totalTokens":120}}]);
        let history = json!({"type":"coding_history","historyFormat":ONE_INIT_CORE_HISTORY,
            "producer":crate::pi_docker::ONE_INIT_PI_PRODUCER,"sessionId":sid,"invocationId":key.operation_id,
            "snapshot":{"sessionId":sid,"idle":true,"observedMs":19,"model":{"id":"gpt-6-luna","provider":"openai-codex"}},"messages":messages,
            "oneInitInput":{"frameSha256":release["frameSha256"],"frameBytes":release["bytes"],
                "turnCorrelation":turn_correlation(&key,sid).unwrap(),"consumptionDeadlineMs":20}});
        let proof = check(&release, &history, None).unwrap();
        assert_eq!(proof["taskSha256"], key.task_sha256);
        let mut frames = vec![json!({"type":"coding_provider_request","id":1,
            "invocationId":key.operation_id,"turnCorrelation":proof["turnCorrelation"],
            "prompt_sha256":key.task_sha256,"producer":crate::pi_docker::ONE_INIT_PI_PRODUCER,
            "requestModel":{"id":"gpt-6-luna","provider":"openai-codex"}}),
            json!({"type":"provider_complete","id":1,"stopReason":"stop","usage":messages[2]["usage"]}),
            json!({"type":"coding_history"})];
        assert!(check_usage_frames(&frames, &proof, &key.task_sha256).is_ok());
        frames[1]["usage"]["input"] = json!(59);
        frames[1]["usage"]["cacheRead"] = json!(31);
        assert!(check_usage_frames(&frames, &proof, &key.task_sha256).is_err());
        for (field, wrong) in [("frameSha256", json!("e".repeat(64))), ("bytes", json!(raw.len()+1))] {
            let mut crossed = release.clone();
            crossed[field] = wrong;
            assert!(check(&crossed, &history, None).is_err());
        }
        assert!(check(&release, &history, Some(("sessionId", json!("crossed")))).is_err());
        let mut wrong = history.clone();
        wrong["messages"][1]["content"] = json!("wrong task");
        assert!(check(&release, &wrong, None).is_err());
        let mut duplicate = history.clone();
        duplicate["messages"][2] = messages[1].clone();
        assert!(check(&release, &duplicate, None).is_err());
        let mut expired = history.clone();
        expired["snapshot"]["observedMs"] = json!(20);
        assert!(check(&release, &expired, None).is_err());
    }

    #[test]
    fn one_init_binding_rejects_crossed_ready_and_generation_reuse() {
        let key = fixture_key();
        let init = InitGeneration {
            runtime_id: key.attempt_id.clone(),
            boot_id: "boot".into(),
            pid: 42,
            start_ticks: 50,
        };
        let stdin = InputIdentity {
            device: 1,
            inode: 2,
        };
        let sid = "00000000-0000-0000-0000-000000000000";
        let digest = "a".repeat(64);
        let ready = json!({"attempt":key,"sessionId":sid,"applied":{"init":init,"running":true,"stdio":{"input":stdin}}});
        let bind = |readback: &Value| {
            HeldBinding::from_checked_ready(&key, &init, sid, stdin, &digest, readback)
        };
        let binding = bind(&ready).unwrap();
        assert_eq!(json!(binding)["kind"], "one_init");
        binding.check_live(&init, stdin).unwrap();
        for (field, value) in [
            ("attempt", Value::Null),
            ("sessionId", json!("00000000-0000-0000-0000-000000000001")),
            ("applied", Value::Null),
        ] {
            let mut crossed = ready.clone();
            crossed[field] = value;
            assert!(bind(&crossed).is_err());
        }
        let mut reused_pid = init.clone();
        reused_pid.start_ticks += 1;
        assert!(binding.check_live(&reused_pid, stdin).is_err());
        assert!(
            binding
                .check_live(&init, InputIdentity { inode: 3, ..stdin })
                .is_err()
        );
    }
}
