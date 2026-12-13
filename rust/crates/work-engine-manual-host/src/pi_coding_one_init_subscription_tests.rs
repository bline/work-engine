//! Opt-in composition against an already built, local Pi distribution.
use super::*;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::mpsc::{RecvTimeoutError, sync_channel},
};

struct Receiver(Child);
impl Drop for Receiver {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn sse() -> Vec<u8> {
    let item = json!({"id":"msg_fixture","type":"message","role":"assistant",
        "status":"completed","content":[{"type":"output_text",
            "text":"synthetic subscription reply","annotations":[]}]});
    let mut added = item.clone();
    added["content"] = json!([]);
    let events = [
        json!({"type":"response.created","response":{"id":"rsp_fixture"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":added}),
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,
            "delta":"synthetic subscription reply"}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"id":"rsp_fixture",
            "status":"completed","model":"gpt-6-luna","output":[item],
            "usage":{"input_tokens":3,"input_tokens_details":{"cached_tokens":1,"cache_write_tokens":1},
                "output_tokens":2,"total_tokens":5}}}),
    ];
    events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>()
        .into_bytes()
}

fn serve(lis: TcpListener, server: Arc<rustls::ServerConfig>) -> Vec<u8> {
    let socket =
        rustls::StreamOwned::new(rustls::ServerConnection::new(server).unwrap(), accept(&lis));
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
    let len: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("Content-Length: "))
        .unwrap()
        .parse()
        .unwrap();
    assert!(len <= 131072);
    let mut body = vec![0; len];
    stream.read_exact(&mut body).unwrap();
    let doc: Value = serde_json::from_slice(&body).unwrap();
    assert!(doc["input"].is_array());
    assert!(doc["input"].to_string().contains(TASK));
    assert_eq!(
        (
            doc["model"].clone(),
            doc["stream"].clone(),
            doc["store"].clone()
        ),
        (json!("gpt-6-luna"), json!(true), json!(false))
    );
    let sse = sse();
    let stream = stream.get_mut();
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", sse.len()).unwrap();
    stream.write_all(&sse).unwrap();
    stream.conn.send_close_notify();
    stream.flush().unwrap();
    body
}

#[test]
#[ignore = "requires pinned offline Pi 1.5.2 distribution and Node 22 with zstd; loopback only"]
fn codex_subscription_one_init_composes_core_adapter_and_host() {
    let pi = PathBuf::from(std::env::var_os("WORK_ENGINE_OFFLINE_PI_ROOT").expect("local Pi root"))
        .canonicalize()
        .unwrap();
    for (file, expected) in [
        (
            "packages/agent/dist/agent-loop.js",
            "22ee81f9977e211044c1ad41a763876c793ca7fc1c5b39b9fa7f76f3cb281129",
        ),
        (
            "packages/ai/dist/api/openai-codex-responses.js",
            "4a756bd6c87a6357a811ee512f47d5c3991026bcd213e00a4330be7b0fb4a80d",
        ),
    ] {
        assert_eq!(
            digest(&fs::read(pi.join(file)).unwrap()),
            expected,
            "{file}"
        );
    }
    let lis = listener();
    let (client, server) = configs();
    let (dir, mut host, mut relay) =
        fixture_host(lis.local_addr().unwrap(), client, Revoke::Manual, false);
    let peer = thread::spawn(move || serve(lis, server));
    let krate = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = krate.join("testdata/one-init-codex-receiver.mjs");
    let adapter = krate.join("receiver/pi-native-tools.mjs");
    let spool = dir.path().join("coding-spool");
    let mut child = Receiver(
        Command::new("/usr/bin/python3")
            .arg(krate.join("testdata/one-init-codex-no-sockets.py"))
            .args(["/usr/bin/node", "--permission"])
            .args(
                [&pi, &script, &adapter].map(|path| format!("--allow-fs-read={}", path.display())),
            )
            .arg(format!("--allow-fs-write={}", spool.display()))
            .args([&script, &pi, &adapter, &spool])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = child.0.stdin.take().unwrap();
    let output = BufReader::new(child.0.stdout.take().unwrap());
    let mut errors = child.0.stderr.take().unwrap();
    let errors = thread::spawn(move || {
        let mut bytes = String::new();
        errors.read_to_string(&mut bytes).unwrap();
        bytes
    });
    let (tx, rx) = sync_channel(8);
    let reader = thread::spawn(move || {
        for line in output.lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let selected = host.hosted_plan().unwrap().0.selected().unwrap();
    writeln!(
        input,
        "{}",
        json!({"task":TASK,"schema":super::super::super::HOSTED_BATTERY_PROFILE,
        "sessionId":SESSION,"invocationId":"synthetic-operation",
        "turnCorrelation":turn_correlation(&host),"selected":selected})
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(7);
    let mut types = vec![];
    let mut result = None;
    loop {
        assert!(
            Instant::now() < until,
            "Pi/Host composition exceeded test bound; {types:?}"
        );
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(line) => {
                assert!(!line.contains(ACCESS) && !line.contains("synthetic-account"));
                assert!(result.is_none(), "unexpected Pi frame after completion");
                let frame: Value = serde_json::from_str(&line).unwrap();
                let kind = frame["type"].as_str().unwrap();
                types.push(kind.to_owned());
                if kind == "fixture_result" {
                    result = Some(frame);
                } else {
                    relay.receiver_out.extend_from_slice(line.as_bytes());
                    relay.receiver_out.push(b'\n');
                }
            }
            Err(RecvTimeoutError::Timeout) => (),
            Err(RecvTimeoutError::Disconnected) => break,
        }
        host.coding_io_tick_read(&mut relay, &mut |bytes| {
            assert!(!String::from_utf8_lossy(bytes).contains(ACCESS));
            assert!(!String::from_utf8_lossy(bytes).contains("synthetic-account"));
            input.write_all(bytes)?;
            Ok(())
        })
        .unwrap();
    }
    let status = child.0.wait().unwrap();
    let errors = errors.join().unwrap();
    assert!(
        status.success(),
        "receiver failed: {status}; {types:?}; {errors}"
    );
    reader.join().unwrap();
    let result = result.unwrap();
    assert_eq!(result["socketDenial"], "EPERM");
    assert_eq!(result["calls"], 1);
    assert_eq!(result["usage"]["totalTokens"], 5);
    // The pinned Codex parser returns at response.completed and cancels its
    // reader. The Host confirms release and drains to independently prove EOF.
    for kind in [
        "coding_provider_request",
        "provider_fetch",
        "cancel",
        "provider_complete",
    ] {
        assert_eq!(
            types.iter().filter(|t| t.as_str() == kind).count(),
            1,
            "{kind}"
        );
    }
    let peer_body = peer.join().unwrap();
    assert_eq!(
        fs::read(dir.path().join("coding-hosted-1.body.json")).unwrap(),
        peer_body
    );
    assert!(host.coding_hosted_finish_one_init(Instant::now() + Duration::from_secs(1)).unwrap());
    let r = &host.journal.coding.as_ref().unwrap().provider_requests[&1];
    assert_eq!(r.attempts.len(), 1);
    assert!(r.attempts[0].gate_entered);
    assert_eq!(r.attempts[0].disposition, AttemptDisposition::Completed);
    let raw = r.raw_terminal.as_ref().unwrap();
    assert_eq!(raw["usage"]["total_tokens"], 5);
    let usage = hosted::CodexUsage::pi(&result["usage"]).unwrap();
    assert_eq!((usage.input, usage.cache_read, usage.cache_write, usage.output), (1, 1, 1, 2));
    assert_eq!(raw["codexUsage"], json!(usage));
    // Fixture catalog max rates: ceil(3 * 0.25 + 2 * 0.75) + 1.
    assert_eq!(r.settled_microusd, Some(4));
    assert_eq!(r.charged_microusd(), 4);
    assert!(!r.unsettled());
    let retained = dir.path().join("coding-hosted-1-1.stream.sse");
    assert_eq!(fs::read(&retained).unwrap(), sse());
    host.journal
        .artifacts
        .iter()
        .find(|a| a.path == retained)
        .unwrap()
        .verify()
        .unwrap();
}
