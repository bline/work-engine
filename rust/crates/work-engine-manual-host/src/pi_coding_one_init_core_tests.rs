//! The production receiver protocol, real Host and pinned Core/Codex across
//! separate inherited pipes and loopback TLS. The effect fence and workspace
//! actuator are fixture owners, not a claim about the privileged live path.
use super::*;
use crate::pi_docker::coding::{
    CodingToolIntent, HOSTED_BATTERY_PROFILE, ONE_INIT_CORE_HISTORY, OneInitTask,
    one_init_tool::OneInitToolResult, provider::ledger_tests,
};
use std::{
    io::{BufRead, BufReader, PipeWriter, pipe},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Child, Command, Stdio},
    sync::mpsc::{RecvTimeoutError, sync_channel},
};

const COMMAND: &str = "printf synthetic-workspace";
const OUTPUT: &str = "synthetic fd3 tool output";

struct CoreRelay {
    journal: PathBuf,
    stdout: Vec<u8>,
    tools: usize,
    workspace_seals: usize,
}
impl OneInitNetworkFence for CoreRelay {
    fn edge(&self, until_ms: i64, effect: &mut dyn FnMut() -> io::Result<()>) -> Result<()> {
        self.check(until_ms)?;
        let journal = disk(&self.journal);
        let requests = journal["coding"]["provider_requests"].as_object().unwrap();
        let pending = &requests[&requests.len().to_string()]["attempts"][0];
        assert_eq!(pending["disposition"], "pending");
        assert!(pending["reserved_microusd"].as_u64().unwrap() > 0);
        let witness = disk(&fixture_reservation_path(&self.journal, requests.len() as u64, 1));
        assert_eq!(witness["reservedMicrousd"], pending["reserved_microusd"]);
        effect()?;
        Ok(())
    }
    fn check(&self, until_ms: i64) -> Result<()> {
        if now_ms()? >= until_ms {
            return refuse("synthetic scope expired");
        }
        Ok(())
    }
}
impl CodingRelayRead for CoreRelay {
    fn read(&mut self, offset: u64) -> Result<Vec<u8>> {
        Ok(self.stdout[offset as usize..].to_vec())
    }
    fn checkpoint_one_init_provider(&mut self, reservation: &OneInitReservation) -> Result<()> {
        super::fixture_one_init_reservation(&self.journal, reservation)
    }

    fn one_init_provider_fence(&self) -> Option<&dyn OneInitNetworkFence> {
        Some(self)
    }
    fn one_init_workspace_exec(
        &mut self,
        intent: &CodingToolIntent,
        command: &str,
        _: u64,
    ) -> Result<OneInitToolResult> {
        assert_eq!(self.tools, 0);
        assert_eq!(command, COMMAND);
        assert_eq!(intent.call_id, "call_fixture|fc_fixture");
        assert_eq!(intent.command_sha256, digest(COMMAND.as_bytes()));
        let disk = disk(&self.journal);
        assert!(
            disk["coding"]["tool_requests"]
                .get(&intent.call_id)
                .unwrap()
                .is_null()
        );
        self.tools += 1;
        Ok(OneInitToolResult {
            exit_code: 0,
            stdout: OUTPUT.as_bytes().to_vec(),
            stderr: vec![],
            retirement_sha256: "b".repeat(64),
            workspace: Default::default(),
        })
    }
    fn check_one_init_workspace(
        &mut self,
        settlements: &std::collections::BTreeMap<String, String>,
        manifest_sha256: &str,
    ) -> Result<()> {
        assert_eq!(self.tools, 1);
        assert_eq!(self.workspace_seals, 0);
        assert_eq!(settlements.len(), 1);
        assert_eq!(settlements["call_fixture|fc_fixture"], "b".repeat(64));
        assert_eq!(manifest_sha256, digest(b"{}\n"));
        self.workspace_seals += 1;
        Ok(())
    }
}

struct Receiver(Child);
impl Drop for Receiver {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(pi: &Path, profile: &Path, spool: &Path) -> (Receiver, PipeWriter, PipeWriter) {
    let krate = Path::new(env!("CARGO_MANIFEST_DIR"));
    let receiver = krate.join("receiver");
    let script = krate.join("testdata/one-init-core-receiver.mjs");
    let (task_read, task_write) = pipe().unwrap();
    let (relay_read, relay_write) = pipe().unwrap();
    let fd = relay_read.as_raw_fd();
    let mut command = Command::new("/usr/bin/python3");
    command
        .arg(krate.join("testdata/one-init-codex-no-sockets.py"))
        .args(["--keep-fd3", "/usr/bin/node", "--permission"])
        .args([pi, &script, &receiver, profile].map(|p| format!("--allow-fs-read={}", p.display())))
        .arg(format!("--allow-fs-write={}", spool.display()))
        .args([&script, pi, &receiver, profile, spool])
        .env_clear()
        .stdin(task_read)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Pre-exec only touches the private child's descriptor table. Pipe ends
    // behind other descriptors are CLOEXEC; FD0 and FD3 are distinct readers.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(fd, 3) == -1 || libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    (Receiver(command.spawn().unwrap()), task_write, relay_write)
}

fn serve(listener: &TcpListener, server: &Arc<rustls::ServerConfig>, tool_turn: bool) -> Value {
    let socket = rustls::StreamOwned::new(
        rustls::ServerConnection::new(server.clone()).unwrap(),
        accept(listener),
    );
    let mut stream = BufReader::new(socket);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert_ne!(stream.read_line(&mut head).unwrap(), 0);
        assert!(head.len() < 8192);
    }
    assert!(
        head.starts_with("POST /backend-api/codex/responses HTTP/1.1\r\nHost: chatgpt.com\r\n")
    );
    assert!(head.contains(&format!("Authorization: Bearer {ACCESS}\r\n")));
    assert!(head.contains("chatgpt-account-id: synthetic-account\r\n"));
    assert!(!head.contains("nonsecret-marker") && !head.contains("syntactic."));
    let len = head
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "))
        .unwrap()
        .parse::<usize>()
        .unwrap();
    assert!((1..131072).contains(&len));
    let mut body = vec![0; len];
    stream.read_exact(&mut body).unwrap();
    let doc: Value = serde_json::from_slice(&body).unwrap();
    let item = if tool_turn {
        json!({"id":"fc_fixture","type":"function_call","call_id":"call_fixture","name":"workspace_exec",
            "arguments":json!({"command":COMMAND}).to_string(),"status":"completed"})
    } else {
        json!({"id":"msg_fixture","type":"message","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"synthetic final reply","annotations":[]}]})
    };
    let mut added = item.clone();
    if tool_turn {
        added["arguments"] = json!("");
    } else {
        added["content"] = json!([]);
    }
    let id = if tool_turn { "rsp_first" } else { "rsp_second" };
    let mut events = vec![
        json!({"type":"response.created","response":{"id":id}}),
        json!({"type":"response.output_item.added","output_index":0,"item":added}),
    ];
    if tool_turn {
        events.push(json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":item["arguments"]}));
    } else {
        events.push(json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"synthetic final reply"}));
    }
    events.extend([
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"id":id,"status":"completed","model":"gpt-6-luna",
            "output":[item],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}}),
    ]);
    let sse = events
        .iter()
        .map(|v| format!("data: {v}\n\n"))
        .collect::<String>();
    let stream = stream.get_mut();
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len()).unwrap();
    stream.conn.send_close_notify();
    stream.flush().unwrap();
    doc
}

#[test]
#[ignore = "requires pinned offline Pi 1.5.2, Node 22 with zstd; loopback and synthetic task only"]
fn actual_one_init_core_receiver_composes_fd0_fd3_tools_and_terminal_history() {
    let pi = PathBuf::from(std::env::var_os("WORK_ENGINE_OFFLINE_PI_ROOT").unwrap())
        .canonicalize()
        .unwrap();
    for (path, sha) in [
        (
            "packages/agent/dist/agent-loop.js",
            "22ee81f9977e211044c1ad41a763876c793ca7fc1c5b39b9fa7f76f3cb281129",
        ),
        (
            "packages/ai/dist/api/openai-codex-responses.js",
            "4a756bd6c87a6357a811ee512f47d5c3991026bcd213e00a4330be7b0fb4a80d",
        ),
    ] {
        assert_eq!(digest(&fs::read(pi.join(path)).unwrap()), sha);
    }
    let lis = listener();
    let (client, server) = configs();
    let (dir, mut h) = ledger_tests::fixture();
    h.journal.schema = ONE_INIT_SCHEMA.into();
    // This is a synthetic job; there is no protected Campaign task source.
    h.journal.job.job_id = "a".repeat(64);
    let task = OneInitTask {
        attempt_id: h.journal.job.job_id.clone(),
        operation_id: "c".repeat(64),
        sha256: digest(TASK.as_bytes()),
        byte_bound: TASK.len() as u64,
        deadline_ms: h.journal.job.deadline_unix_seconds * 1000,
        workspace_tools: true,
    };
    let profile = h.journal.job.coding.as_mut().unwrap();
    profile.schema = HOSTED_BATTERY_PROFILE.into();
    let plan = profile.provider.as_mut().unwrap();
    plan.allow_background = false;
    plan.hosted = HostedRoutes {
        routes: vec![route()],
        max_attempts_per_request: 1,
    };
    let public = dir.path().join("task-free-public.json");
    fs::write(
        &public,
        serde_json::to_vec(&json!({"schema":HOSTED_BATTERY_PROFILE,
        "provider":plan.provider,"model":plan.model,"selected":plan.selected().unwrap(),
        "maxRequests":plan.max_requests,"maxContextBytes":plan.max_context_bytes,
        "deadline":h.journal.job.deadline_unix_seconds,"allowShell":true,"allowBackground":false,
        "maxResets":0,"authorizedTask":task}))
        .unwrap(),
    )
    .unwrap();
    h.one_init_task = Some(task.clone());
    h.bind_hosted_transport(Box::new(
        crate::pi_docker::coding::https::HttpsTransport::synthetic_one_init(
            lis.local_addr().unwrap(),
            client,
            ACCESS,
        ),
    ))
    .unwrap();
    let spool = dir.path().join("coding-spool");
    fs::create_dir(&spool).unwrap();
    let mut relay = CoreRelay {
        journal: dir.path().join("pi-one-init-state.json"),
        stdout: vec![],
        tools: 0,
        workspace_seals: 0,
    };
    let peer = thread::spawn(move || (serve(&lis, &server, true), serve(&lis, &server, false)));
    let (mut child, mut task_pipe, mut reply_pipe) = spawn(&pi, &public, &spool);
    let output = BufReader::new(child.0.stdout.take().unwrap());
    let mut stderr = child.0.stderr.take().unwrap();
    let errors = thread::spawn(move || {
        let mut s = String::new();
        stderr.read_to_string(&mut s).unwrap();
        s
    });
    let (tx, rx) = sync_channel(8);
    let reader = thread::spawn(move || {
        for line in output.lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let ready_line = rx.recv_timeout(TEST_BOUND).unwrap();
    let ready: Value = serde_json::from_str(&ready_line).unwrap();
    let sid = ready["sessionId"].as_str().unwrap();
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["tools"], json!([]));
    assert_eq!(ready["historyFormat"], ONE_INIT_CORE_HISTORY);
    assert_eq!(ready["snapshot"]["idle"], true);
    assert_eq!(ready["directStdin"]["denied"][0], "EPERM");
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(25)),
        Err(RecvTimeoutError::Timeout)
    ));
    let correlation = digest(
        &serde_json::to_vec(&json!([
            "work-engine.direct-runc.turn.v1",
            task.attempt_id,
            task.operation_id,
            sid
        ]))
        .unwrap(),
    );
    let frame = format!(
        "{}\n",
        json!({"type":"bridge_prompt","sessionId":sid,"invocationId":task.operation_id,
        "turnCorrelation":correlation,"prompt":TASK,"workspaceTools":true,"consumptionDeadlineMs":task.deadline_ms})
    );
    let frame_sha = digest(frame.as_bytes());
    h.bind_one_init_release(sid, task.deadline_ms, &frame_sha, frame.len())
        .unwrap();
    relay
        .stdout
        .extend_from_slice(format!("{ready_line}\n").as_bytes());
    task_pipe.write_all(frame.as_bytes()).unwrap();
    drop(task_pipe); // EOF on FD0 precedes all logical or tool effects.
    let until = Instant::now() + Duration::from_secs(7);
    let mut types = vec![];
    let journal = relay.journal.clone();
    loop {
        assert!(
            Instant::now() < until,
            "one-init loop exceeded bound: {types:?}"
        );
        match rx.recv_timeout(Duration::from_millis(8)) {
            Ok(line) => {
                assert!(!line.contains(ACCESS) && !line.contains("synthetic-account"));
                let frame: Value = serde_json::from_str(&line).unwrap();
                types.push(frame["type"].as_str().unwrap().to_owned());
                if frame["type"] == "error" {
                    // Production fails closed; let the fixture report its local cause.
                    break;
                }
                relay
                    .stdout
                    .extend_from_slice(format!("{line}\n").as_bytes());
            }
            Err(RecvTimeoutError::Timeout) => (),
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let outcome = h.coding_io_tick_read(&mut relay, &mut |bytes| {
            assert_eq!(bytes.iter().position(|&b| b == b'\n'), Some(bytes.len() - 1));
            assert!(!String::from_utf8_lossy(bytes).contains(ACCESS));
            assert!(!String::from_utf8_lossy(bytes).contains("synthetic-account"));
            let reply: Value = serde_json::from_slice(bytes).unwrap();
            if reply["type"] == "bridge_terminal" {
                assert_eq!(reply["id"], task.operation_id);
                assert_eq!(reply["sessionId"], sid);
                assert_eq!(types.last().map(String::as_str), Some("complete"));
                assert!(child.0.try_wait()?.is_none());
                assert_eq!(disk(&journal)["coding"]["completed"], true);
            }
            reply_pipe.write_all(bytes)?;
            Ok(())
        });
        if let Err(e) = outcome {
            let _ = child.0.kill();
            let _ = child.0.wait();
            panic!("{types:?}: {e}: {}", errors.join().unwrap());
        }
    }
    assert!(
        child.0.wait().unwrap().success(),
        "{types:?}: {}",
        errors.join().unwrap()
    );
    reader.join().unwrap();
    drop(reply_pipe);
    let (first, second) = peer.join().unwrap();
    for doc in [&first, &second] {
        assert_eq!(doc["store"], false);
        assert!(doc.get("prompt_cache_key").is_none());
        assert_eq!(doc["tools"].as_array().unwrap().len(), 1);
        assert_eq!(doc["tools"][0]["name"], "workspace_exec");
    }
    assert!(first["input"].to_string().contains(TASK));
    assert!(second["input"].as_array().unwrap().iter().any(|v| {
        v["type"] == "function_call_output"
            && v["call_id"] == "call_fixture"
            && v.to_string().contains(OUTPUT)
    }));
    assert_eq!(relay.tools, 1);
    assert_eq!(relay.workspace_seals, 1);
    let state = h.journal.coding.as_ref().unwrap();
    assert!(state.completed);
    assert_eq!(state.native_tool_ends, 1);
    assert_eq!(
        state.one_init_tool_settlements["call_fixture|fc_fixture"],
        "b".repeat(64)
    );
    assert_eq!(state.provider_requests.len(), 2);
    assert!(
        state
            .provider_requests
            .values()
            .all(|r| !r.unsettled() && r.settled_microusd == Some(4))
    );
    assert!(h.one_init_accounting().is_err());
    assert!(h.coding_hosted_finish_one_init(Instant::now() + Duration::from_secs(1)).unwrap());
    let accounting = h.one_init_accounting().unwrap();
    assert_eq!(accounting.request_count, 2);
    assert_eq!(accounting.session_id, sid);
    assert_eq!(accounting.charged_microusd, 8);
    assert_eq!(accounting.charges.len(), 2);
    let redacted = serde_json::to_string(&accounting).unwrap();
    for private in [TASK, OUTPUT, ACCESS, "synthetic-account", "call_fixture"] {
        assert!(!redacted.contains(private));
    }
    let history = disk(&spool.join(format!("coding-history-{}.json", task.operation_id)));
    let final_doc = disk(&spool.join("coding-native-history.json"));
    assert_eq!(history["oneInitInput"]["frameSha256"], frame_sha);
    assert_eq!(history["oneInitInput"]["turnCorrelation"], correlation);
    assert_eq!(history["messages"], final_doc["messages"]);
    let messages = history["messages"].as_array().unwrap();
    assert_eq!(
        messages
            .iter()
            .map(|v| v["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["system", "user", "assistant", "toolResult", "assistant"]
    );
    assert_eq!(messages[3]["toolCallId"], "call_fixture|fc_fixture");
    assert_eq!(messages[4]["content"][0]["text"], "synthetic final reply");
}
