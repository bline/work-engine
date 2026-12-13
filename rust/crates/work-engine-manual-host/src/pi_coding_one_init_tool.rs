//! FD3 workspace effects for the direct one-init route. The Host owns the
//! request and reply journal; the installed attempt gate owns realization and
//! independent writer readback. Nothing here calls the Docker actuator.
use super::*;

const OUTPUT_BYTES: usize = 60_000;
const REPLY_BYTES: usize = 130_000;

/// Already observed and retired tool scope. A successful result is not a
/// claim that the shell exited zero or that the workspace passes Gate A.
pub struct OneInitToolResult {
    pub(crate) exit_code: u8,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) retirement_sha256: String,
    pub(crate) workspace: BTreeMap<String, Entry>,
}

fn reply(id: &str, result: &OneInitToolResult) -> Result<(Value, Vec<u8>)> {
    if !pin_is_hash(&result.retirement_sha256)
        || result.stdout.len().saturating_add(result.stderr.len()) > OUTPUT_BYTES
        || result.workspace.len() > DEFAULT_INVENTORY_ENTRIES
    {
        return refuse("one-init tool observation outside bounds");
    }
    let ok = result.exit_code == 0;
    let output = format!(
        "Host command success: {ok}\n{}\n[stderr]\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr),
    );
    let value = json!({"type":"tool_result","id":id,"ok":ok,"output":output});
    let bytes = serde_json::to_vec(&value)?;
    if bytes.len() > REPLY_BYTES {
        return refuse("one-init tool reply exceeds FD3 frame bound");
    }
    Ok((value, bytes))
}

fn now_ms() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| Error::Refused("one-init workspace clock unavailable".into()))?
        .as_millis()
        .try_into()
        .map_err(|_| Error::Refused("one-init workspace clock overflow".into()))?)
}

impl Host {
    pub(super) fn coding_one_init_tool(
        &mut self,
        frame: &Value,
        relay: &mut dyn CodingRelayRead,
    ) -> Result<Vec<u8>> {
        let task = self
            .one_init_task
            .as_ref()
            .ok_or_else(|| Error::Refused("workspace scope not selected for one-init".into()))?;
        let job = &self.journal.job;
        let profile = job
            .coding
            .as_ref()
            .ok_or_else(|| Error::Refused("one-init workspace profile missing".into()))?;
        let session = self
            .journal
            .session_id
            .as_deref()
            .filter(|session| frame["sessionId"].as_str() == Some(*session));
        if self.journal.schema != ONE_INIT_SCHEMA
            || !task.workspace_tools
            || profile.schema != HOSTED_BATTERY_PROFILE
            || profile
                .provider
                .as_ref()
                .is_none_or(|p| !p.allow_shell || p.allow_background)
            || self.expired()
            || self.cancelled()
            || self.coding_gate.is_none()
            || session.is_none()
        {
            return refuse("one-init workspace effect not admitted");
        }
        let id = frame["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() < 128)
            .ok_or_else(|| Error::Refused("one-init tool id absent/outside bounds".into()))?;
        let command = frame["command"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 8192 && !s.contains('\0'))
            .ok_or_else(|| Error::Refused("one-init tool command outside bounds".into()))?;
        let started = now_ms()?;
        let deadline = task
            .deadline_ms
            .min(job.deadline_unix_seconds.saturating_mul(1000))
            .min(started.saturating_add(job.command_timeout_seconds.saturating_mul(1000)));
        if started >= deadline {
            return refuse("one-init workspace deadline closed");
        }
        let state = self.journal.coding.as_mut().unwrap();
        if state.completed
            || !state.ready_observed
            || state.tool_create_intent
            || state.tool_removed
            || state.tool_id.is_some()
            || state.tool_requests.len() >= profile.max_tool_calls as usize
            || state.tool_requests.contains_key(id)
            || !state
                .tool_requests
                .keys()
                .eq(state.one_init_tool_settlements.keys())
            || state.tool_requests.values().any(Option::is_none)
        {
            return refuse("one-init tool intent conflicts with workspace custody");
        }
        let intent = CodingToolIntent {
            job_id: job.job_id.clone(),
            input_digest: self.journal.input_digest.clone(),
            session_id: session.unwrap().into(),
            call_id: id.into(),
            command_sha256: digest(command.as_bytes()),
        };
        let dir = job.state_dir.clone();
        // This record is in keeper-private volatile state, not a command log.
        // Both the digest-bound intent and the unresolved slot precede entry.
        atomic(
            &dir.join(format!("coding-tool-intent-{}.json", digest(id.as_bytes()))),
            &intent,
        )?;
        state.tool_requests.insert(id.into(), None);
        state.bridge_workspace_manifest = None;
        self.save()?;
        let settled = relay.one_init_workspace_exec(&intent, command, deadline)?;
        if now_ms()? >= deadline || self.cancelled() {
            return refuse("one-init tool reply expired/cancelled");
        }
        let (value, bytes) = reply(id, &settled)?;
        let result_path = dir.join(format!("coding-result-{}.json", digest(id.as_bytes())));
        let manifest_path = dir.join("coding-bridge-workspace.json");
        atomic(&result_path, &value)?;
        atomic(&manifest_path, &settled.workspace)?;
        let state = self.journal.coding.as_mut().unwrap();
        state
            .one_init_tool_settlements
            .insert(id.to_owned(), settled.retirement_sha256);
        state.tool_requests.insert(
            id.to_owned(),
            Some(Artifact {
                sha256: file_digest(&result_path, None)?,
                path: result_path,
            }),
        );
        state.bridge_workspace_manifest = Some(Artifact {
            sha256: file_digest(&manifest_path, None)?,
            path: manifest_path,
        });
        self.save()?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_journal_has_no_docker_actuator_or_reopen_path() {
        let (dir, mut host) = super::super::tests::fixture();
        host.journal.schema = ONE_INIT_SCHEMA.into();
        host.save().unwrap();
        assert!(
            matches!(host.command("coding-tool-create", Vec::new(), false),
            Err(Error::Refused(message)) if message.contains("outside one-init custody"))
        );
        assert!(host.journal.processes.is_empty());
        drop(host);
        assert!(
            matches!(Host::open(dir.path()), Err(Error::Refused(message))
            if message.contains("cannot be reopened as a Docker job"))
        );
    }

    #[test]
    fn direct_reply_keeps_the_protocol_and_distinguishes_exit_from_settlement() {
        let mut result = OneInitToolResult {
            exit_code: 7,
            stdout: b"out".to_vec(),
            stderr: b"err".to_vec(),
            retirement_sha256: "a".repeat(64),
            workspace: BTreeMap::new(),
        };
        let (value, _) = reply("call", &result).unwrap();
        assert_eq!(
            value,
            json!({"type":"tool_result","id":"call","ok":false,
            "output":"Host command success: false\nout\n[stderr]\nerr"})
        );
        result.retirement_sha256.clear();
        assert!(reply("call", &result).is_err());
        result.retirement_sha256 = "a".repeat(64);
        result.stdout = vec![0; 30_000];
        assert!(
            reply("call", &result).is_err(),
            "escaped output must also be bounded"
        );
    }
}
