//! Local synthetic peer for the actual one-init Host admission/transport path.
//! Only the release/campaign authority sample and FD3 endpoints are fixtures;
//! the logical Gate, socket syscalls, TLS, proxy and accounting are real.
use super::*;
use std::{
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    sync::{Arc, Mutex},
    thread,
};

const ACCESS: &str = "synthetic-never-real-bearer";
const TASK: &str = "Synthetic transport task";
const SESSION: &str = "synthetic-session";
const TEST_BOUND: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Revoke {
    ConnectStarted,
    PeerReceivedHello,
    PartialBody,
    Manual,
}

#[derive(Default)]
struct Authority {
    stale: bool,
    edges: usize,
    request_edges: usize,
}
struct Relay {
    at: Revoke,
    authority: Arc<Mutex<Authority>>,
    journal: PathBuf,
    receiver_out: Vec<u8>,
}
impl OneInitNetworkFence for Relay {
    fn edge(&self, until_ms: i64, effect: &mut dyn FnMut() -> io::Result<()>) -> Result<()> {
        // Read back reservation/admission on disk before entering the cut;
        // nothing from the Host's in-memory state tells the peer when to stop.
        let journal = disk(&self.journal);
        let a = &journal["coding"]["provider_requests"]["1"]["attempts"][0];
        assert_eq!(a["disposition"], "pending");
        assert!(a["reserved_microusd"].as_u64().unwrap() > 0);
        let witness = disk(&fixture_reservation_path(&self.journal, 1, 1));
        assert_eq!(witness["reservedMicrousd"], a["reserved_microusd"]);
        let mut auth = self.authority.lock().unwrap();
        if auth.stale || now_ms()? >= until_ms {
            return refuse("synthetic release revoked");
        }
        effect()?;
        auth.edges += 1;
        if a["gate_entered"] == true {
            auth.request_edges += 1;
        }
        if (self.at == Revoke::ConnectStarted && auth.edges == 1)
            || (self.at == Revoke::PartialBody && auth.request_edges == 2)
        {
            auth.stale = true;
        }
        Ok(())
    }
    fn check(&self, until_ms: i64) -> Result<()> {
        if self.authority.lock().unwrap().stale || now_ms()? >= until_ms {
            refuse("synthetic release revoked")
        } else {
            Ok(())
        }
    }
}
impl CodingRelayRead for Relay {
    fn read(&mut self, offset: u64) -> Result<Vec<u8>> {
        Ok(self.receiver_out[offset as usize..].to_vec())
    }
    fn checkpoint_one_init_provider(&mut self, reservation: &OneInitReservation) -> Result<()> {
        super::fixture_one_init_reservation(&self.journal, reservation)
    }

    fn one_init_provider_fence(&self) -> Option<&dyn OneInitNetworkFence> {
        Some(self)
    }
}

fn disk(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn configs() -> (Arc<rustls::ClientConfig>, Arc<rustls::ServerConfig>) {
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(
            include_bytes!("../testdata/one-init-tls/fixture-ca.der").to_vec(),
        ))
        .unwrap();
    let mut client =
        rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .with_root_certificates(roots)
            .with_no_client_auth();
    client.resumption = rustls::client::Resumption::disabled();
    let server = rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(
                include_bytes!("../testdata/one-init-tls/fixture-server.der").to_vec(),
            )],
            PrivatePkcs8KeyDer::from(
                include_bytes!("../testdata/one-init-tls/fixture-server-public-test-key.der")
                    .to_vec(),
            )
            .into(),
        )
        .unwrap();
    (Arc::new(client), Arc::new(server))
}
fn listener() -> TcpListener {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}
fn accept(listener: &TcpListener) -> TcpStream {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut fds = [PollFd::new(listener, PollFlags::IN)];
    assert_eq!(
        poll(&mut fds, Some(&Timespec::try_from(TEST_BOUND).unwrap())).unwrap(),
        1
    );
    let (tcp, source) = listener.accept().unwrap();
    assert!(source.ip().is_loopback());
    tcp.set_nonblocking(false).unwrap();
    tcp.set_read_timeout(Some(TEST_BOUND)).unwrap();
    tcp.set_write_timeout(Some(TEST_BOUND)).unwrap();
    tcp
}

fn route() -> HostedRoute {
    HostedRoute {
        id: "primary".into(),
        payer: "synthetic".into(),
        endpoint: "https:chatgpt-codex".into(),
    }
}
fn fixture_host(
    address: SocketAddr,
    client: Arc<rustls::ClientConfig>,
    at: Revoke,
    workspace_tools: bool,
) -> (tempfile::TempDir, Host, Relay) {
    use super::super::{HOSTED_BATTERY_PROFILE, OneInitTask, provider::ledger_tests};
    let (dir, mut h) = ledger_tests::fixture();
    let deadline_ms = h.journal.job.deadline_unix_seconds * 1000;
    h.journal.schema = ONE_INIT_SCHEMA.into();
    h.one_init_task = Some(OneInitTask {
        attempt_id: h.journal.job.job_id.clone(),
        operation_id: "synthetic-operation".into(),
        sha256: digest(TASK.as_bytes()),
        byte_bound: TASK.len() as u64,
        deadline_ms,
        workspace_tools,
    });
    let profile = h.journal.job.coding.as_mut().unwrap();
    profile.schema = HOSTED_BATTERY_PROFILE.into();
    profile.provider.as_mut().unwrap().hosted = HostedRoutes {
        routes: vec![route()],
        max_attempts_per_request: 1,
    };
    h.bind_hosted_transport(Box::new(
        super::super::https::HttpsTransport::synthetic_one_init(address, client, ACCESS),
    ))
    .unwrap();
    h.bind_one_init_release(SESSION, deadline_ms, &digest(b"synthetic-FD0"), 100)
        .unwrap();
    fs::create_dir(dir.path().join("coding-spool")).unwrap();
    let relay = Relay {
        at,
        authority: Arc::default(),
        journal: dir.path().join("pi-one-init-state.json"),
        receiver_out: vec![],
    };
    (dir, h, relay)
}

fn host(
    address: SocketAddr,
    client: Arc<rustls::ClientConfig>,
    at: Revoke,
    body: &[u8],
) -> (tempfile::TempDir, Host, Relay) {
    let (dir, mut h, relay) = fixture_host(address, client, at, true);
    h.journal.session_id = Some(SESSION.into());
    let correlation = turn_correlation(&h);
    let messages = json!([{"role":"system","content":super::super::one_init_gate::CORE_INSTRUCTIONS,
        "toolsAdded":[{"name":"workspace_exec"}]},{"role":"user","content":TASK}]);
    let request = json!({"type":"coding_provider_request","id":1,"sessionId":SESSION,
        "invocationId":"synthetic-operation","turnCorrelation":correlation,
        "prompt_sha256":digest(TASK.as_bytes()),"producer":crate::pi_docker::ONE_INIT_PI_PRODUCER,
        "requestModel":{"id":"gpt-6-luna","provider":"openai-codex","contextWindow":272000},
        "contextBytes":64,"messages":messages,"agentMessages":messages});
    let gate = h.coding_gate.as_mut().unwrap();
    gate.frame(&json!({"type":"ready","sessionId":SESSION}))
        .unwrap();
    let command = gate.frame(&request).unwrap().pop().unwrap();
    h.coding_provider_frame(&json!({"type":"provider_request","id":1,"provider":"openai-codex","model":"gpt-6-luna","contextBytes":64})).unwrap();
    let mut grant = Value::Null;
    h.coding_bridge_dispatch(&serde_json::to_vec(&command).unwrap(), &mut |bytes| {
        grant = serde_json::from_slice(bytes)?;
        Ok(())
    })
    .unwrap();
    let stream = &grant["stream"];
    fs::write(dir.path().join("coding-spool/body-1.bin"), body).unwrap();
    h.coding_hosted_frame(&json!({"type":"provider_fetch","id":1,
        "binding":stream["binding"],"sequence":1,"stream":stream["stream"],
        "url":"https://chatgpt.com/backend-api/codex/responses","method":"POST",
        "headers":{"Authorization":"Bearer receiver-placeholder","chatgpt-account-id":"receiver-placeholder","content-type":"application/json","originator":"pi"},
        "bodySpool":{"path":"body-1.bin","bytes":body.len(),"sha256":digest(body)}
    })).unwrap();
    (dir, h, relay)
}

fn turn_correlation(h: &Host) -> String {
    digest(
        &serde_json::to_vec(&json!([
            "work-engine.direct-runc.turn.v1",
            h.journal.job.job_id,
            "synthetic-operation",
            SESSION,
        ]))
        .unwrap(),
    )
}

#[path = "pi_coding_one_init_subscription_tests.rs"]
mod subscription;

#[cfg(feature = "direct-runc-experiment")]
#[path = "pi_coding_one_init_core_tests.rs"]
mod core_receiver;

fn request_body(padding: usize) -> Vec<u8> {
    serde_json::to_vec(&json!({"model":"gpt-6-luna","stream":true,"store":false,
        "input":[{"role":"user","content":TASK}], "instructions":"x".repeat(padding)}))
    .unwrap()
}
fn assert_unresolved(h: &mut Host, relay: &mut Relay, dispatched: bool) {
    let r = &h.journal.coding.as_ref().unwrap().provider_requests[&1];
    assert_eq!(r.attempts.len(), 1);
    let a = &r.attempts[0];
    assert_eq!(a.gate_entered, dispatched);
    assert_eq!(a.disposition, AttemptDisposition::Uncertain);
    assert!(r.unsettled());
    assert_eq!(r.charged_microusd(), a.reserved_microusd);
    let path = relay.journal.clone();
    let before = disk(&path);
    assert_eq!(
        before["coding"]["provider_requests"]["1"]["attempts"][0]["disposition"],
        "uncertain"
    );
    assert!(h.coding_provider_frame(&json!({"type":"provider_request","id":2,"provider":"openai-codex","model":"gpt-6-luna","contextBytes":64})).is_err());
    let edges = relay.authority.lock().unwrap().edges;
    assert!(h.coding_hosted_tick_read(relay).unwrap().is_empty());
    h.coding_hosted_reconcile_unsettled().unwrap();
    assert_eq!(relay.authority.lock().unwrap().edges, edges);
    assert_eq!(disk(&path), before);
    let head =
        fs::read_to_string(path.with_file_name("coding-hosted-1-1.request-head.json")).unwrap();
    assert!(head.contains(REDACTED));
    assert!(!head.contains(ACCESS) && !head.contains("synthetic-account"));
}

fn recv_to_close(mut tcp: impl Read, data: &mut Vec<u8>) {
    match tcp.read_to_end(data) {
        Ok(_) => (),
        Err(e) if e.kind() == io::ErrorKind::ConnectionReset => (),
        Err(e) => panic!("socket did not retire within the observation bound: {e}"),
    }
}

#[test]
fn revocation_at_connection_establishment_leaves_peer_without_tls_bytes() {
    let lis = listener();
    let (client, _) = configs();
    let (_dir, mut host, mut relay) = host(
        lis.local_addr().unwrap(),
        client,
        Revoke::ConnectStarted,
        &request_body(0),
    );
    let peer = thread::spawn(move || {
        let mut bytes = vec![];
        recv_to_close(accept(&lis), &mut bytes);
        bytes
    });
    let start = Instant::now();
    let error = host.coding_hosted_tick_read(&mut relay).unwrap_err();
    assert!(error.to_string().contains("synthetic release revoked"));
    assert!(start.elapsed() < TEST_BOUND);
    assert!(peer.join().unwrap().is_empty());
    assert_eq!(relay.authority.lock().unwrap().edges, 1);
    assert_unresolved(&mut host, &mut relay, false);
}

#[test]
fn revocation_while_waiting_for_tls_peer_aborts_at_client_hello() {
    let lis = listener();
    let (client, _) = configs();
    let (_dir, mut host, mut relay) = host(
        lis.local_addr().unwrap(),
        client,
        Revoke::PeerReceivedHello,
        &request_body(0),
    );
    let authority = relay.authority.clone();
    let peer = thread::spawn(move || {
        let mut tcp = accept(&lis);
        let mut head = [0; 5];
        tcp.read_exact(&mut head).unwrap();
        assert_eq!(head[0], 22); // record type: handshake
        let mut hello = vec![0; usize::from(u16::from_be_bytes([head[3], head[4]]))];
        tcp.read_exact(&mut hello).unwrap();
        assert_eq!(hello[0], 1); // ClientHello. Deliberately withhold ServerHello.
        authority.lock().unwrap().stale = true;
        let mut after = vec![];
        recv_to_close(tcp, &mut after);
        after
    });
    let start = Instant::now();
    let error = host.coding_hosted_tick_read(&mut relay).unwrap_err();
    assert!(error.to_string().contains("synthetic release revoked"));
    assert!(start.elapsed() < TEST_BOUND);
    assert!(peer.join().unwrap().is_empty());
    assert_eq!(relay.authority.lock().unwrap().edges, 2);
    assert_unresolved(&mut host, &mut relay, false);
}

struct Recording {
    tcp: TcpStream,
    wire: Vec<u8>,
}
impl Read for Recording {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let n = self.tcp.read(dst)?;
        self.wire.extend_from_slice(&dst[..n]);
        Ok(n)
    }
}
impl Write for Recording {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        self.tcp.write(src)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}
fn incomplete_record(mut raw: &[u8]) -> &[u8] {
    while raw.len() >= 5 {
        let n = 5 + usize::from(u16::from_be_bytes([raw[3], raw[4]]));
        if raw.len() < n {
            break;
        }
        raw = &raw[n..];
    }
    raw
}

#[test]
fn revocation_during_partial_ciphertext_retires_writer_and_keeps_reservation() {
    let lis = listener();
    let (client, server) = configs();
    let (_dir, mut host, mut relay) = host(
        lis.local_addr().unwrap(),
        client,
        Revoke::PartialBody,
        &request_body(64 * 1024),
    );
    let peer = thread::spawn(move || {
        let tcp = Recording {
            tcp: accept(&lis),
            wire: vec![],
        };
        let mut peer =
            rustls::StreamOwned::new(rustls::ServerConnection::new(server).unwrap(), tcp);
        let mut plain = vec![];
        match peer.read_to_end(&mut plain) {
            Ok(_) => (),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                ) =>
            {
                ()
            }
            Err(e) => panic!("partial writer did not retire within the observation bound: {e}"),
        }
        (plain, peer.sock.wire)
    });
    let start = Instant::now();
    let error = host.coding_hosted_tick_read(&mut relay).unwrap_err();
    assert!(error.to_string().contains("synthetic release revoked"));
    assert!(start.elapsed() < TEST_BOUND);
    let (plain, wire) = peer.join().unwrap();
    let head = String::from_utf8(plain).unwrap();
    assert!(
        head.starts_with("POST /backend-api/codex/responses HTTP/1.1\r\nHost: chatgpt.com\r\n")
    );
    assert!(head.contains(&format!("Authorization: Bearer {ACCESS}\r\n")));
    assert!(!head.contains("receiver-placeholder"));
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");
    let partial = incomplete_record(&wire);
    assert_eq!(
        partial.len(),
        4096,
        "peer must see one partial TLS application record"
    );
    assert_eq!(partial[0], 23);
    assert_eq!(relay.authority.lock().unwrap().request_edges, 2);
    assert_unresolved(&mut host, &mut relay, true);
}

#[test]
fn retired_writer_emits_no_tls_reply_and_host_can_settle_after_revocation() {
    let lis = listener();
    let (client, server) = configs();
    let body = request_body(0);
    let (dir, mut host, mut relay) = host(lis.local_addr().unwrap(), client, Revoke::Manual, &body);
    let authority = relay.authority.clone();
    let peer = thread::spawn(move || {
        let mut stream =
            rustls::StreamOwned::new(rustls::ServerConnection::new(server).unwrap(), accept(&lis));
        // First read exactly the HTTP request (no read-ahead once it completes).
        let mut head = vec![];
        while !head.ends_with(b"\r\n\r\n") {
            let mut b = [0];
            stream.read_exact(&mut b).unwrap();
            head.push(b[0]);
            assert!(head.len() < 4096);
        }
        let mut seen = vec![0; body.len()];
        stream.read_exact(&mut seen).unwrap();
        assert_eq!(seen, body);
        authority.lock().unwrap().stale = true;
        // TLS 1.3 asks for a KeyUpdate reply: a read API with hidden writes
        // would give the peer more bytes. Leave the HTTP body outstanding.
        stream.conn.refresh_traffic_keys().unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n")
            .unwrap();
        stream.flush().unwrap();
        let mut extra = vec![];
        recv_to_close(stream.sock, &mut extra);
        extra
    });
    assert!(host.coding_hosted_tick_read(&mut relay).unwrap().is_empty());
    // Inject no FD3 reply writes. Retain head evidence independently of the
    // now-revoked effect grant, then abort the incomplete response.
    let start = Instant::now();
    let head_path = dir.path().join("coding-hosted-1-1.head.json");
    while !head_path.exists() && start.elapsed() < TEST_BOUND {
        host.coding_hosted_tick_read(&mut relay).unwrap();
        thread::yield_now();
    }
    assert_eq!(disk(&head_path)["status"], 200);
    assert!(relay.authority.lock().unwrap().stale);
    assert!(!host.coding_hosted_finish_one_init(Instant::now() + Duration::from_secs(1)).unwrap());
    assert!(peer.join().unwrap().is_empty());
    assert!(start.elapsed() < TEST_BOUND);
    host.journal
        .artifacts
        .iter()
        .find(|a| a.path == head_path)
        .unwrap()
        .verify()
        .unwrap();
    assert_unresolved(&mut host, &mut relay, true);
}
