//! Inert identity, endpoint, session and ordering checks. Both ports are
//! in-test fakes; no Host, runtime, task source or receiver is touched.
use super::*;
use std::{cell::RefCell, collections::BTreeSet, rc::Rc, time::Duration};

const TASK: &str = "INERT fixture task, not protected material.\nSecond line.";
const OWNER_SLACK_MS: u64 = 30_000;

type Shared<T> = Rc<RefCell<T>>;
type Tamper = Box<dyn FnMut(usize, &mut ReceiverObservation) -> bool>;

fn attempt() -> AttemptRef {
    AttemptRef {
        root_id: "a11-root".into(),
        identity: slice_campaign_identity::CampaignIdentity {
            run_id: "a11-run".into(),
            slice_number: 1,
            attempt_id: "campaign-attempt".into(),
            plan_version: "plan".into(),
        },
        revision: slice_campaign_identity::CampaignRevision::new("1".repeat(64)).unwrap(),
        objective_sha256: "2".repeat(64),
        baseline: slice_campaign_identity::Baseline {
            accepted_commit: "3".repeat(40),
            accepted_tree: "4".repeat(40),
            inter_slice_commit: "3".repeat(40),
        },
        approval_id: "approval".into(),
        approval_sha256: "5".repeat(64),
        attempt_id: "6".repeat(64),
        operation_id: "7".repeat(64),
        server_job_sha256: "8".repeat(64),
        host_selection_sha256: "a".repeat(64),
        task_sha256: crate::digest(TASK.as_bytes()),
        task_byte_bound: 4096,
        expires_at_unix_ms: 2_000_000_000_000,
    }
}

fn original() -> RuntimeTask {
    RuntimeTask {
        container_id: "b".repeat(64),
        pid: 4100,
        start_ticks: "9000".into(),
        boot_id: "c".repeat(32),
    }
}

fn successor() -> RuntimeTask {
    RuntimeTask {
        pid: 4101,
        start_ticks: "9100".into(),
        ..original()
    }
}

fn pins() -> ReleasePins {
    ReleasePins {
        attempt: attempt(),
        original: original(),
        successor: successor(),
        receiver_source_sha256: "e".repeat(64),
        invocation_id: "a11-coding".into(),
        turn_correlation: "turn:a11-coding".into(),
        workspace_tools: true,
        consumption_deadline_ms: now_ms() + 2 * OWNER_SLACK_MS,
        until: Instant::now() + Duration::from_secs(60),
    }
}

/// What the custody owner itself observed; it does not echo the request.
fn observation() -> ReceiverObservation {
    let endpoint = PipeEndpoint {
        device: 14,
        inode: 7001,
    };
    ReceiverObservation {
        attempt: attempt(),
        original: original(),
        receiver: successor(),
        receiver_input: endpoint,
        host_writer: endpoint,
        relay: InputRelay::ExclusiveDirectPipe,
        receiver_source_sha256: "e".repeat(64),
        session_id: "pi-session-1".into(),
        evidence_sha256: "f".repeat(64),
        observed_at: Instant::now(),
    }
}

struct Custody {
    log: Shared<Vec<String>>,
    frames: Shared<Vec<Vec<u8>>>,
    observations: usize,
    tamper: Tamper,
    write: WriteOutcome,
}

impl sealed::Sealed for Custody {}

impl HeldReceiverCustody for Custody {
    fn observe(&mut self, _: &AttemptRef, _: Instant) -> Option<ReceiverObservation> {
        self.log.borrow_mut().push("observe".into());
        self.observations += 1;
        let mut observation = observation();
        (self.tamper)(self.observations, &mut observation).then_some(observation)
    }

    fn write_frame(
        &mut self,
        _: &BoundReceiver,
        frame: &[u8],
        fence: &mut dyn FnMut() -> bool,
    ) -> WriteOutcome {
        if !fence() {
            self.log.borrow_mut().push("write:fenced".into());
            return WriteOutcome::NotStarted;
        }
        let written = match self.write {
            WriteOutcome::NotStarted => {
                // The custody owner's own live re-verification failed.
                self.log.borrow_mut().push("write:unverified".into());
                return WriteOutcome::NotStarted;
            }
            WriteOutcome::Complete => frame,
            WriteOutcome::Incomplete => &frame[..frame.len() / 2],
        };
        self.log.borrow_mut().push("write".into());
        self.frames.borrow_mut().push(written.to_vec());
        self.write
    }

    fn retire(&mut self, possible_send: bool) {
        self.log
            .borrow_mut()
            .push(format!("retire:{possible_send}"));
    }
}

struct Owner {
    log: Shared<Vec<String>>,
    ledger: Shared<BTreeSet<String>>,
    checks: usize,
    current: Box<dyn FnMut(usize) -> Option<u64>>,
    spend_unknown: bool,
    task: Option<Vec<u8>>,
}

impl sealed::Sealed for Owner {}

impl HeldReleaseOwner for Owner {
    fn current(&mut self, _: &AttemptRef) -> Option<u64> {
        self.log.borrow_mut().push("current".into());
        self.checks += 1;
        (self.current)(self.checks)
    }

    fn spend_release(&mut self, attempt: &AttemptRef) -> SpendOutcome {
        self.log.borrow_mut().push("spend".into());
        let key = format!("{}/{}", attempt.attempt_id, attempt.operation_id);
        if !self.ledger.borrow_mut().insert(key) {
            return SpendOutcome::AlreadySpent;
        }
        // An unknown outcome may still have committed durably.
        if self.spend_unknown {
            SpendOutcome::Unknown
        } else {
            SpendOutcome::Spent
        }
    }

    fn acquire_task(&mut self, _: &AttemptRef, limit: usize) -> Option<Vec<u8>> {
        self.log.borrow_mut().push(format!("acquire:{limit}"));
        self.task.clone()
    }
}

#[derive(Default)]
struct Fixture {
    log: Shared<Vec<String>>,
    frames: Shared<Vec<Vec<u8>>>,
    ledger: Shared<BTreeSet<String>>,
}

impl Fixture {
    fn custody(
        &self,
        tamper: impl FnMut(usize, &mut ReceiverObservation) -> bool + 'static,
        write: WriteOutcome,
    ) -> Custody {
        Custody {
            log: self.log.clone(),
            frames: self.frames.clone(),
            observations: 0,
            tamper: Box::new(tamper),
            write,
        }
    }

    fn owner(&self, current: impl FnMut(usize) -> Option<u64> + 'static, task: &[u8]) -> Owner {
        Owner {
            log: self.log.clone(),
            ledger: self.ledger.clone(),
            checks: 0,
            current: Box::new(current),
            spend_unknown: false,
            task: Some(task.to_vec()),
        }
    }

    fn bind(&self, custody: Custody, owner: Owner) -> HeldReleaseGuard<Custody, Owner> {
        HeldReleaseGuard::bind(pins(), custody, owner).expect("inert binding")
    }

    fn events(&self) -> Vec<String> {
        self.log.borrow().clone()
    }

    fn count(&self, event: &str) -> usize {
        self.log
            .borrow()
            .iter()
            .filter(|e| e.as_str() == event)
            .count()
    }

    fn acquired(&self) -> bool {
        self.log.borrow().iter().any(|e| e.starts_with("acquire"))
    }
}

fn live(_: usize) -> Option<u64> {
    Some(now_ms() + OWNER_SLACK_MS)
}

fn untouched(_: usize, _: &mut ReceiverObservation) -> bool {
    true
}

#[test]
fn inert_positive_release_checks_before_spend_then_acquires_and_frames_once() {
    let fixture = Fixture::default();
    let owner_bound = now_ms() + OWNER_SLACK_MS;
    let mut guard = fixture.bind(
        fixture.custody(untouched, WriteOutcome::Complete),
        fixture.owner(move |_| Some(owner_bound), TASK.as_bytes()),
    );
    assert_eq!(guard.observe().unwrap().session_id(), "pi-session-1");
    let receipt = guard.release();
    let frames = fixture.frames.borrow();
    let [frame] = frames.as_slice() else {
        panic!("exactly one frame")
    };
    assert_eq!(
        receipt,
        ReleaseReceipt {
            attempt: attempt(),
            custody_evidence_sha256: "f".repeat(64),
            disposition: Disposition::Sent {
                frame_bytes: frame.len()
            },
        }
    );
    assert_eq!(
        fixture.events().join(" "),
        concat!(
            "current observe ",              // bind
            "current observe ",              // observe
            "current observe spend ",        // release: check, then spend
            "current observe acquire:4097 ", // recheck, then acquire
            "current write retire:false",    // fence, one write, retire
        )
    );
    assert_eq!(frame.iter().filter(|b| **b == b'\n').count(), 1);
    assert_eq!(frame.last(), Some(&b'\n'));
    let line: serde_json::Value = serde_json::from_slice(&frame[..frame.len() - 1]).unwrap();
    assert_eq!(
        line,
        json!({
            "type": "bridge_prompt",
            "sessionId": "pi-session-1",
            "invocationId": "a11-coding",
            "turnCorrelation": "turn:a11-coding",
            "prompt": TASK,
            "workspaceTools": true,
            "consumptionDeadlineMs": owner_bound,
        })
    );
    assert!(!serde_json::to_string(&receipt).unwrap().contains("INERT"));
}

#[test]
fn bind_refuses_invalid_pins_and_pid_only_identity_before_any_check() {
    for fault in 0..6 {
        let fixture = Fixture::default();
        let mut pins = pins();
        match fault {
            0 => pins.original.start_ticks.clear(),
            1 => pins.original.boot_id.clear(),
            2 => pins.attempt.task_sha256 = pins.attempt.task_sha256.to_uppercase(),
            3 => pins.attempt.task_byte_bound = RECEIVER_LINE_BYTES as u64,
            4 => pins.attempt.operation_id.clear(),
            _ => pins.receiver_source_sha256.truncate(10),
        }
        let bound = HeldReleaseGuard::bind(
            pins,
            fixture.custody(untouched, WriteOutcome::Complete),
            fixture.owner(live, TASK.as_bytes()),
        );
        assert_eq!(bound.err(), Some(CustodyRefusal::Pins), "fault {fault}");
        assert_eq!(fixture.events(), ["retire:false"], "fault {fault}");
    }
}

type Fault = (
    &'static str,
    fn(&mut ReceiverObservation) -> bool,
    CustodyRefusal,
);

fn observation_faults() -> Vec<Fault> {
    use CustodyRefusal::*;
    let faults: [Fault; 15] = [
        ("absent", |_| false, ObservationAbsent),
        (
            "historical",
            |o| {
                o.observed_at = Instant::now() - Duration::from_millis(500);
                true
            },
            Stale,
        ),
        (
            "after deadline",
            |o| {
                o.observed_at = Instant::now() + Duration::from_secs(120);
                true
            },
            Stale,
        ),
        (
            "no evidence",
            |o| {
                o.evidence_sha256.clear();
                true
            },
            ObservationAbsent,
        ),
        (
            "crossed operation",
            |o| {
                o.attempt.operation_id = "operation-2".into();
                true
            },
            CrossedAttempt,
        ),
        (
            "crossed job",
            |o| {
                o.attempt.server_job_sha256 = "other-job".into();
                true
            },
            CrossedAttempt,
        ),
        (
            "crossed selection",
            |o| {
                o.attempt.host_selection_sha256 = "9".repeat(64);
                true
            },
            CrossedAttempt,
        ),
        (
            "replaced original",
            |o| {
                o.original.start_ticks = "9001".into();
                true
            },
            CrossedRuntime,
        ),
        (
            "pid-only receiver",
            |o| {
                o.receiver.start_ticks.clear();
                o.receiver.boot_id.clear();
                true
            },
            CrossedRuntime,
        ),
        (
            "receiver in another container",
            |o| {
                o.receiver.container_id = "9".repeat(64);
                true
            },
            CrossedRuntime,
        ),
        (
            "writer is not receiver FD0",
            |o| {
                o.host_writer.inode = 7002;
                true
            },
            EndpointUnbound,
        ),
        (
            "shared writer",
            |o| {
                o.relay = InputRelay::SharedPipe;
                true
            },
            EndpointUnbound,
        ),
        (
            "intermediary relay",
            |o| {
                o.relay = InputRelay::Intermediary;
                true
            },
            EndpointUnbound,
        ),
        (
            "other receiver source",
            |o| {
                o.receiver_source_sha256 = "9".repeat(64);
                true
            },
            SessionUnbound,
        ),
        (
            "no session",
            |o| {
                o.session_id.clear();
                true
            },
            SessionUnbound,
        ),
    ];
    Vec::from(faults)
}

#[test]
fn crossed_stale_or_unbound_observation_refuses_at_bind() {
    for (name, fault, refusal) in observation_faults() {
        let fixture = Fixture::default();
        let bound = HeldReleaseGuard::bind(
            pins(),
            fixture.custody(move |_, o| fault(o), WriteOutcome::Complete),
            fixture.owner(live, TASK.as_bytes()),
        );
        assert_eq!(bound.err(), Some(refusal), "{name}");
        assert_eq!(
            fixture.events(),
            ["current", "observe", "retire:false"],
            "{name}"
        );
    }
}

#[test]
fn crossed_or_discontinuous_observation_at_release_refuses_before_spend() {
    let mut faults = observation_faults();
    faults.extend::<[Fault; 3]>([
        (
            "receiver replaced",
            |o| {
                o.receiver.pid = 4102;
                o.receiver.start_ticks = "9200".into();
                true
            },
            CustodyRefusal::CrossedRuntime,
        ),
        (
            "endpoint replaced",
            |o| {
                o.receiver_input.inode = 7003;
                o.host_writer.inode = 7003;
                true
            },
            CustodyRefusal::ContinuityLost,
        ),
        (
            "session replaced",
            |o| {
                o.session_id = "pi-session-2".into();
                true
            },
            CustodyRefusal::ContinuityLost,
        ),
    ]);
    for (name, fault, refusal) in faults {
        let fixture = Fixture::default();
        let guard = fixture.bind(
            fixture.custody(move |call, o| call == 1 || fault(o), WriteOutcome::Complete),
            fixture.owner(live, TASK.as_bytes()),
        );
        let receipt = guard.release();
        assert_eq!(
            receipt.disposition,
            Disposition::Refused { refusal },
            "{name}"
        );
        assert_eq!(
            fixture.events(),
            ["current", "observe", "current", "observe", "retire:false"],
            "{name}"
        );
        assert!(fixture.ledger.borrow().is_empty(), "{name}");
    }
}

#[test]
fn observing_never_spends_and_an_observation_refusal_closes_the_guard() {
    let fixture = Fixture::default();
    let mut guard = fixture.bind(
        fixture.custody(
            |call, o| {
                if call == 4 {
                    o.session_id = "pi-session-2".into();
                }
                true
            },
            WriteOutcome::Complete,
        ),
        fixture.owner(live, TASK.as_bytes()),
    );
    guard.observe().unwrap();
    guard.observe().unwrap();
    assert_eq!(guard.observe().err(), Some(CustodyRefusal::ContinuityLost));
    assert_eq!(guard.observe().err(), Some(CustodyRefusal::Closed));
    assert_eq!(
        guard.release().disposition,
        Disposition::Refused {
            refusal: CustodyRefusal::Closed
        }
    );
    assert_eq!(fixture.count("spend"), 0);
    assert!(!fixture.acquired());
    assert_eq!(fixture.count("retire:false"), 1);
    assert!(fixture.ledger.borrow().is_empty());
}

#[test]
fn owner_revocation_before_spend_refuses_and_after_spend_never_acquires() {
    let fixture = Fixture::default();
    let expired = HeldReleaseGuard::bind(
        pins(),
        fixture.custody(untouched, WriteOutcome::Complete),
        fixture.owner(|_| Some(now_ms().saturating_sub(1)), TASK.as_bytes()),
    );
    assert_eq!(expired.err(), Some(CustodyRefusal::NotCurrent));
    assert_eq!(fixture.events(), ["current", "retire:false"]);

    let fixture = Fixture::default();
    let guard = fixture.bind(
        fixture.custody(untouched, WriteOutcome::Complete),
        fixture.owner(
            |check| (check != 2).then(|| now_ms() + OWNER_SLACK_MS),
            TASK.as_bytes(),
        ),
    );
    assert_eq!(
        guard.release().disposition,
        Disposition::Refused {
            refusal: CustodyRefusal::NotCurrent
        }
    );
    assert_eq!(fixture.count("spend"), 0);

    let fixture = Fixture::default();
    let guard = fixture.bind(
        fixture.custody(untouched, WriteOutcome::Complete),
        fixture.owner(
            |check| (check != 3).then(|| now_ms() + OWNER_SLACK_MS),
            TASK.as_bytes(),
        ),
    );
    assert_eq!(
        guard.release().disposition,
        Disposition::SpentNoSend {
            refusal: CustodyRefusal::NotCurrent
        }
    );
    assert!(!fixture.acquired());
    assert!(fixture.frames.borrow().is_empty());
    // Spent stays spent: there is no rollback.
    assert_eq!(fixture.ledger.borrow().len(), 1);
}

#[test]
fn duplicate_or_unknown_spend_never_acquires_and_is_not_rearmed() {
    let fixture = Fixture::default();
    let mut owner = fixture.owner(live, TASK.as_bytes());
    owner.spend_unknown = true;
    let guard = fixture.bind(fixture.custody(untouched, WriteOutcome::Complete), owner);
    assert_eq!(
        guard.release().disposition,
        Disposition::SpentNoSend {
            refusal: CustodyRefusal::SpendUnknown
        }
    );
    assert!(!fixture.acquired());

    // A fresh binding over the same owner ledger cannot reuse the release.
    let again = fixture.bind(
        fixture.custody(untouched, WriteOutcome::Complete),
        fixture.owner(live, TASK.as_bytes()),
    );
    assert_eq!(
        again.release().disposition,
        Disposition::Refused {
            refusal: CustodyRefusal::AlreadySpent
        }
    );
    assert!(!fixture.acquired());
    assert!(fixture.frames.borrow().is_empty());
    assert_eq!(fixture.count("spend"), 2);
    assert_eq!(fixture.count("retire:false"), 2);
}

#[test]
fn unavailable_mismatched_or_unframeable_task_after_spend_is_discarded_without_send() {
    let non_utf8 = [0xff_u8, 0xfe, b'x'];
    let escapes = vec![1_u8; 30_000];
    for fault in 0..5 {
        let fixture = Fixture::default();
        let mut pins = pins();
        let mut owner = fixture.owner(live, TASK.as_bytes());
        let refusal = match fault {
            0 => {
                owner.task = None;
                CustodyRefusal::TaskUnavailable
            }
            1 => {
                owner.task = Some(b"different inert bytes".to_vec());
                CustodyRefusal::TaskMismatch
            }
            2 => {
                pins.attempt.task_byte_bound = TASK.len() as u64 - 1;
                CustodyRefusal::TaskMismatch
            }
            3 => {
                pins.attempt.task_sha256 = crate::digest(&non_utf8);
                owner.task = Some(non_utf8.to_vec());
                CustodyRefusal::TaskMismatch
            }
            _ => {
                pins.attempt.task_sha256 = crate::digest(&escapes);
                pins.attempt.task_byte_bound = escapes.len() as u64;
                owner.task = Some(escapes.clone());
                CustodyRefusal::FrameBound
            }
        };
        let bound_attempt = pins.attempt.clone();
        let guard = HeldReleaseGuard::bind(
            pins,
            fixture.custody(
                move |_, observation| {
                    observation.attempt = bound_attempt.clone();
                    true
                },
                WriteOutcome::Complete,
            ),
            owner,
        )
        .unwrap();
        assert_eq!(
            guard.release().disposition,
            Disposition::SpentNoSend { refusal },
            "fault {fault}"
        );
        assert!(fixture.acquired(), "fault {fault}");
        assert!(fixture.frames.borrow().is_empty(), "fault {fault}");
        assert_eq!(fixture.count("current"), 3, "no fence: fault {fault}");
        assert_eq!(fixture.count("retire:false"), 1, "fault {fault}");
    }
}

/// Owner currentness by check number, custody write result, expected
/// disposition and the one write event it must log.
type WriteCase = (
    fn(usize) -> Option<u64>,
    WriteOutcome,
    Disposition,
    &'static str,
);

#[test]
fn fenced_write_is_no_send_and_incomplete_write_is_possible_send_without_retry() {
    let tightened = |check| match check {
        4 => Some(now_ms() + 1_000),
        _ => Some(now_ms() + OWNER_SLACK_MS),
    };
    let cases: [WriteCase; 4] = [
        (
            |check| (check != 4).then(|| now_ms() + OWNER_SLACK_MS),
            WriteOutcome::Complete,
            Disposition::SpentNoSend {
                refusal: CustodyRefusal::Fenced,
            },
            "write:fenced",
        ),
        (
            tightened,
            WriteOutcome::Complete,
            Disposition::SpentNoSend {
                refusal: CustodyRefusal::Fenced,
            },
            "write:fenced",
        ),
        (
            live,
            WriteOutcome::NotStarted,
            Disposition::SpentNoSend {
                refusal: CustodyRefusal::Fenced,
            },
            "write:unverified",
        ),
        (
            live,
            WriteOutcome::Incomplete,
            Disposition::PossibleSend {
                refusal: CustodyRefusal::WriteIncomplete,
            },
            "write",
        ),
    ];
    for (current, write, disposition, event) in cases {
        let fixture = Fixture::default();
        let guard = fixture.bind(
            fixture.custody(untouched, write),
            fixture.owner(current, TASK.as_bytes()),
        );
        assert_eq!(guard.release().disposition, disposition, "{event}");
        assert_eq!(fixture.count(event), 1, "{event}");
        let possible_send = write == WriteOutcome::Incomplete;
        assert_eq!(fixture.frames.borrow().len(), usize::from(possible_send));
        assert_eq!(
            fixture.events().last().map(String::as_str),
            Some(if possible_send {
                "retire:true"
            } else {
                "retire:false"
            }),
            "{event}"
        );
        assert_eq!(fixture.count("spend"), 1, "{event}");
    }
}

#[test]
fn dropping_a_held_guard_retires_custody_once_without_spending() {
    let fixture = Fixture::default();
    drop(fixture.bind(
        fixture.custody(untouched, WriteOutcome::Complete),
        fixture.owner(live, TASK.as_bytes()),
    ));
    assert_eq!(fixture.events(), ["current", "observe", "retire:false"]);
}
