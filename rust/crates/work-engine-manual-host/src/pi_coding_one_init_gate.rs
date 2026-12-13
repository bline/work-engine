//! The exact released one-init turn's logical request and attempt gate. It
//! cannot release a task or implement transport effects. Actual FD3 and network
//! edges require the separate live direct/Campaign fence.
use super::{hosted::HostedRoutes, provider::ProviderPlan, *};

pub(super) const CORE_INSTRUCTIONS: &str = "You are a Work Engine coding builder. Follow the released task within the admitted workspace capabilities.";

pub(crate) fn turn_correlation(attempt: &str, operation: &str, session: &str) -> serde_json::Result<String> {
    Ok(digest(&serde_json::to_vec(&json!([
        "work-engine.direct-runc.turn.v1", attempt, operation, session,
    ]))?))
}

/// Core records the tool loadout in the leading system message. It is not a
/// task; no later system message, user turn, or tool loadout is admitted.
pub(crate) fn core_task_messages(
    messages: &Value,
    task_sha256: &str,
    byte_bound: u64,
    workspace_tools: Option<bool>,
) -> bool {
    let Some([system, user, rest @ ..]) = messages.as_array().map(Vec::as_slice) else {
        return false;
    };
    let tools = match system.get("toolsAdded") {
        None => false,
        Some(value)
            if matches!(value.as_array().map(Vec::as_slice),
            Some([tool]) if tool["name"] == "workspace_exec") =>
        {
            true
        }
        _ => return false,
    };
    if system["role"] != "system"
        || system["content"] != CORE_INSTRUCTIONS
        || system.get("toolsRemoved").is_some()
        || system.get("sections").is_some()
        || workspace_tools.is_some_and(|enabled| enabled != tools)
        || user["role"] != "user"
        || rest
            .iter()
            .any(|m| !matches!(m["role"].as_str(), Some("assistant" | "toolResult")))
    {
        return false;
    }
    let content = &user["content"];
    content
        .as_str()
        .or_else(|| match content.as_array()?.as_slice() {
            [part] if part["type"] == "text" => part["text"].as_str(),
            _ => None,
        })
        .is_some_and(|text| {
            !text.is_empty()
                && text.len() as u64 <= byte_bound
                && digest(text.as_bytes()) == task_sha256
        })
}

pub(super) struct Gate {
    session: String,
    task: OneInitTask,
    deadline: i64,
    correlation: String,
    frame_sha256: String,
    frame_bytes: usize,
    provider: String,
    model: String,
    context_window: u64,
    context_bound: u64,
    request_bound: u64,
    routes: HostedRoutes,
    request: u64,
    attempt: u64,
    pending: Option<Value>,
    granted: bool,
    ready: bool,
    history: bool,
}

impl Gate {
    fn current(&self) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| Error::Refused("one-init provider clock unavailable".into()))?
            .as_millis();
        if now >= self.deadline as u128 {
            return refuse("one-init provider deadline passed");
        }
        Ok(())
    }

    fn task_messages(&self, messages: &Value) -> bool {
        core_task_messages(
            messages,
            &self.task.sha256,
            self.task.byte_bound,
            Some(self.task.workspace_tools),
        )
    }

    fn request(&mut self, frame: &Value) -> Result<Vec<Value>> {
        let id = self.request + 1;
        if self.pending.is_some()
            || (self.request != 0 && (!self.granted || self.attempt == 0))
            || id > self.request_bound
            || frame["id"] != id
            || frame["invocationId"] != self.task.operation_id
            || frame["turnCorrelation"] != self.correlation
            || frame["prompt_sha256"] != self.task.sha256
            || frame["producer"] != ONE_INIT_PI_PRODUCER
            || frame["requestModel"]
                != json!({"id":self.model,"provider":self.provider,
                "contextWindow":self.context_window})
            || frame["contextBytes"]
                .as_u64()
                .is_none_or(|n| n == 0 || n > self.context_bound)
            || !self.task_messages(&frame["messages"])
            || !self.task_messages(&frame["agentMessages"])
            || serde_json::to_vec(&frame["messages"])?.len() as u64 > self.context_bound
            || serde_json::to_vec(&frame["agentMessages"])?.len() as u64 > self.context_bound
        {
            return refuse("one-init provider request crossed the released turn or admitted order");
        }
        let command =
            json!({"type":"bridge_provider","sessionId":self.session,"id":id,"mode":"live"});
        self.request = id;
        self.attempt = 0;
        self.granted = false;
        self.pending = Some(command.clone());
        Ok(vec![command])
    }

    fn history(&mut self, frame: &Value) -> Result<Vec<Value>> {
        if self.pending.is_some()
            || !self.granted
            || self.attempt == 0
            || frame["invocationId"] != self.task.operation_id
            || frame["producer"] != ONE_INIT_PI_PRODUCER
            || frame["historyFormat"] != ONE_INIT_CORE_HISTORY
            || frame["oneInitInput"]
                != json!({"frameSha256":self.frame_sha256,
                "frameBytes":self.frame_bytes,"turnCorrelation":self.correlation,
                "consumptionDeadlineMs":self.deadline})
            || frame["snapshot"]["sessionId"] != self.session
            || frame["snapshot"]["idle"] != true
            || frame["snapshot"]["observedMs"]
                .as_i64()
                .is_none_or(|n| n <= 0 || n >= self.deadline)
            || !self.task_messages(&frame["messages"])
        {
            return refuse("one-init history crossed release, input, or request state");
        }
        self.history = true;
        Ok(vec![])
    }
}

impl CodingEffectGate for Gate {
    fn frame(&mut self, frame: &Value) -> Result<Vec<Value>> {
        self.current()?;
        if self.history || frame["sessionId"] != self.session {
            return refuse("one-init frame outside its active turn");
        }
        match frame["type"].as_str() {
            Some("ready") if !self.ready && self.request == 0 => {
                self.ready = true;
                Ok(vec![])
            }
            Some("coding_provider_request") if self.ready => self.request(frame),
            Some("native_event") if self.ready => Ok(vec![]), // attribution, no effect
            Some("coding_history") if self.ready => self.history(frame),
            _ => refuse("unrecognized one-init lifecycle frame"),
        }
    }

    fn dispatch(&mut self, command: &Value, send: &mut dyn FnMut(i64) -> Result<()>) -> Result<()> {
        self.current()?;
        if self.history || self.granted || self.pending.take().as_ref() != Some(command) {
            return refuse("one-init provider grant absent, consumed or changed");
        }
        send(self.deadline)?;
        self.granted = true;
        Ok(())
    }

    fn provider_attempt(
        &mut self,
        intent: &ProviderAttemptIntent,
        dispatch: &mut dyn FnMut(i64) -> Result<()>,
    ) -> Result<()> {
        self.current()?;
        if self.history
            || !self.granted
            || self.pending.is_some()
            || intent.request == 0
            || intent.request != self.request
            || intent.attempt != self.attempt + 1
            || intent.attempt > u64::from(self.routes.max_attempts_per_request)
            || !self
                .routes
                .routes
                .iter()
                .any(|r| r.id == intent.route && r.payer == intent.payer)
        {
            return refuse("one-init provider attempt crossed its grant, order, route or payer");
        }
        self.attempt = intent.attempt;
        dispatch(self.deadline)
    }

    fn one_init_history_observed(&self) -> bool {
        self.history
    }

    fn execute(
        &mut self,
        _: &CodingToolIntent,
        _: &mut dyn FnMut(i64) -> Result<(bool, Vec<u8>)>,
    ) -> Result<(bool, Vec<u8>)> {
        refuse("one-init tools use only the separately observed actuator")
    }

    fn observed(
        &mut self,
        _: &CodingToolIntent,
        _: &Artifact,
        _: &ProcessRecord,
        _: &str,
    ) -> Result<()> {
        refuse("one-init tools use only the separately observed actuator")
    }
}

impl Host {
    /// Bind fresh trusted release nondurably. A legacy gate or reopened journal
    /// cannot provide a substitute. The direct owner calls only after FD0's
    /// checked, durable write, while its live relay fence is current.
    pub(crate) fn bind_one_init_release(
        &mut self,
        session: &str,
        deadline_ms: u64,
        frame_sha256: &str,
        frame_bytes: usize,
    ) -> Result<()> {
        let task = self
            .one_init_task
            .as_ref()
            .ok_or_else(|| Error::Refused("one-init task not selected".into()))?;
        let plan: &ProviderPlan = self
            .journal
            .job
            .coding
            .as_ref()
            .and_then(|p| p.provider.as_ref())
            .ok_or_else(|| Error::Refused("one-init provider plan absent".into()))?;
        if self.journal.schema != ONE_INIT_SCHEMA
            || self.journal.phase != Phase::Admitted
            || self.coding_gate.is_some()
            || !self.one_init_transport_bound()
            || self.coding_out_offset != 0
            || self.journal.session_id.is_some()
            || task.attempt_id != self.journal.job.job_id
            || !pin_is_hash(frame_sha256)
            || !(1..=4096).contains(&frame_bytes)
            || deadline_ms == 0
            || deadline_ms > task.deadline_ms
            || session.is_empty()
            || session.len() > 128
        {
            return refuse("one-init release was not freshly selected");
        }
        let gate = Gate {
            session: session.into(),
            task: task.clone(),
            deadline: deadline_ms
                .try_into()
                .map_err(|_| Error::Refused("one-init release deadline".into()))?,
            correlation: turn_correlation(&task.attempt_id, &task.operation_id, session)?,
            frame_sha256: frame_sha256.into(),
            frame_bytes,
            provider: plan.provider.clone(),
            model: plan.model.clone(),
            context_window: plan.selected()?["contextWindow"]
                .as_u64()
                .ok_or_else(|| Error::Refused("one-init catalog context window absent".into()))?,
            context_bound: plan.max_context_bytes,
            request_bound: plan.max_requests.into(),
            routes: plan.hosted.clone(),
            request: 0,
            attempt: 0,
            pending: None,
            granted: false,
            ready: false,
            history: false,
        };
        gate.current()?;
        self.coding_gate = Some(Box::new(gate));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::hosted::HostedRoute;
    use super::*;

    fn gate() -> Gate {
        let deadline = 1 << 50;
        Gate {
            session: "selected-session".into(),
            task: OneInitTask {
                attempt_id: "a".repeat(64),
                operation_id: "b".repeat(64),
                sha256: digest(b"selected task"),
                byte_bound: 50,
                deadline_ms: deadline,
                workspace_tools: true,
            },
            deadline: deadline as i64,
            correlation: "c".repeat(64),
            frame_sha256: "d".repeat(64),
            frame_bytes: 200,
            provider: "openai-codex".into(),
            model: "selected-model".into(),
            context_window: 1000,
            context_bound: 1000,
            request_bound: 2,
            routes: HostedRoutes {
                routes: vec![HostedRoute {
                    id: "primary".into(),
                    payer: "selected-owner".into(),
                    endpoint: "https:chatgpt-codex".into(),
                }],
                max_attempts_per_request: 2,
            },
            request: 0,
            attempt: 0,
            pending: None,
            granted: false,
            ready: false,
            history: false,
        }
    }

    fn request(g: &Gate, id: u64) -> Value {
        let messages = json!([{"role":"system","content":CORE_INSTRUCTIONS,"toolsAdded":[{"name":"workspace_exec"}]},
            {"role":"user","content":[{"type":"text","text":"selected task"}]}]);
        json!({"type":"coding_provider_request","id":id,"producer":ONE_INIT_PI_PRODUCER,
            "sessionId":g.session,"invocationId":g.task.operation_id,"turnCorrelation":g.correlation,
            "prompt_sha256":g.task.sha256,"requestModel":{"id":g.model,"provider":g.provider,"contextWindow":g.context_window},
            "contextBytes":100,"messages":messages,"agentMessages":messages})
    }

    fn ready(g: &mut Gate) {
        assert!(
            g.frame(&json!({"type":"ready","sessionId":g.session}))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn crossed_ready_task_context_and_model_cannot_create_a_grant() {
        let mut g = gate();
        let exact = request(&g, 1);
        assert!(g.frame(&exact).is_err());
        assert!(
            g.frame(&json!({"type":"ready","sessionId":"crossed"}))
                .is_err()
        );
        ready(&mut g);
        let mut legacy_producer = exact.clone();
        legacy_producer["producer"] = json!("pi-1.5.0");
        assert!(g.frame(&legacy_producer).is_err());
        for field in [
            "sessionId",
            "invocationId",
            "turnCorrelation",
            "prompt_sha256",
            "requestModel",
        ] {
            let mut crossed = exact.clone();
            crossed[field] = json!("crossed");
            assert!(g.frame(&crossed).is_err(), "{field}");
        }
        let mut crossed = exact.clone();
        crossed["messages"][1]["content"][0]["text"] = json!("substitute");
        assert!(g.frame(&crossed).is_err());
        let mut crossed = exact.clone();
        crossed["agentMessages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"assistant","content":"x".repeat(1001)}));
        assert!(g.frame(&crossed).is_err());
        assert_eq!(g.frame(&exact).unwrap().len(), 1);
        assert!(g.frame(&exact).is_err());
    }

    #[test]
    fn attempts_require_exact_written_grant_and_consume_the_index_before_entry() {
        let mut g = gate();
        let mut i = ProviderAttemptIntent {
            request: 1,
            attempt: 1,
            route: "primary".into(),
            payer: "selected-owner".into(),
        };
        ready(&mut g);
        let grant = g.frame(&request(&g, 1)).unwrap().remove(0);
        let forbidden = &mut |_| panic!("invalid attempt reached dispatch");
        assert!(g.provider_attempt(&i, forbidden).is_err());
        g.dispatch(&grant, &mut |_| Ok(())).unwrap();
        assert!(g.dispatch(&grant, forbidden).is_err());
        i.payer = "different-owner".into();
        assert!(g.provider_attempt(&i, forbidden).is_err());
        i.payer = "selected-owner".into();
        let mut called = false;
        assert!(
            g.provider_attempt(&i, &mut |_| {
                called = true;
                refuse("edge closed")
            })
            .is_err()
        );
        assert!(called);
        assert!(g.provider_attempt(&i, forbidden).is_err());
        i.attempt = 2;
        g.provider_attempt(&i, &mut |_| Ok(())).unwrap();
        i.attempt = 3;
        assert!(g.provider_attempt(&i, forbidden).is_err());

        let mut history = json!({"type":"coding_history","sessionId":g.session,"invocationId":g.task.operation_id,
            "producer":ONE_INIT_PI_PRODUCER,"historyFormat":ONE_INIT_CORE_HISTORY,
            "oneInitInput":{"frameSha256":g.frame_sha256,"frameBytes":g.frame_bytes+1,
                "consumptionDeadlineMs":g.deadline,"turnCorrelation":g.correlation},
            "snapshot":{"sessionId":g.session,"idle":true,"observedMs":1},"messages":request(&g,1)["messages"]});
        assert!(g.frame(&history).is_err());
        history["oneInitInput"]["frameBytes"] = json!(g.frame_bytes);
        history["producer"] = json!("pi-1.5.0");
        assert!(g.frame(&history).is_err());
        history["producer"] = json!(ONE_INIT_PI_PRODUCER);
        assert!(g.frame(&history).unwrap().is_empty());
        assert!(g.one_init_history_observed());
        assert!(g.frame(&request(&g, 2)).is_err());
    }
}
