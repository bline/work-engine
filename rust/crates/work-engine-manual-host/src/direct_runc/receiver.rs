//! Checks the fixed receiver's exclusive inherited stdout and direct read
//! channel, then reads its actual Pi branch from the isolated output mount.
use super::resources::{fd_path, is_sha, open, read_limit};
use super::{InputIdentity, ReceiverPrincipal, invalid};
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

fn idle(v: &Value, id: &str) -> bool {
    v["sessionId"] == id && v["idle"] == true && v["observedMs"].as_u64().is_some()
}

pub(super) fn ready(stdout: &[u8], pipe: InputIdentity) -> io::Result<String> {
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
    if v["schema"] != SCHEMA
        || v["type"] != "ready"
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

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

impl Frame {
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
        if deadline_ms == 0 || deadline_ms >= (1 << 53) || session(&json!(sid)).is_none() {
            return Err(invalid("receiver session or consumption deadline differs"));
        }
        Ok(Self {
            kind: "bridge_prompt".into(),
            session_id: sid.clone(),
            invocation_id: key.operation_id.clone(),
            correlation: crate::digest(&serde_json::to_vec(&json!([
                "work-engine.direct-runc.turn.v1",
                key.attempt_id,
                key.operation_id,
                sid
            ]))?),
            prompt: PROMPT.into(),
            workspace_tools: false,
            deadline_ms,
        })
    }

    pub(super) fn bytes(&self) -> io::Result<Vec<u8>> {
        let mut raw = serde_json::to_vec(self)?;
        raw.push(b'\n');
        Ok(raw)
    }

    fn details(&self) -> Value {
        json!({"invocationId":self.invocation_id,"turnCorrelation":self.correlation,"prompt_sha256":crate::digest(PROMPT.as_bytes())})
    }
}

fn output(file: &File, name: &str, principal: ReceiverPrincipal) -> io::Result<Vec<u8>> {
    let out = open(&fd_path(file).join(name), false)?;
    let m = out.metadata()?;
    if !m.is_file()
        || m.uid() != principal.uid
        || m.gid() != principal.gid
        || m.nlink() != 1
        || m.mode() & 0o7777 != 0o600
        || m.dev() != file.metadata()?.dev()
        || !(1..=65536).contains(&m.len())
    {
        return Err(invalid("receiver output artifact is not exact and private"));
    }
    out.sync_all()?;
    let raw = read_limit(out, 65536)?;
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
    Ok(Consumed {
        evidence: json!({"sessionId":sid,"frameSha256":crate::digest(&frame.bytes()?),"outputSha256":crate::digest(stdout),
        "branchSha256":crate::digest(&proof_bytes),"finalSha256":crate::digest(&final_bytes)}),
        branch: proof_bytes,
        final_doc: final_bytes,
    })
}
