//! Held coding receiver custody: the one release transition for an A11 held
//! coding receiver, as a private offline seam.
//!
//! Order: check attempt currentness, then the exact Host writer endpoint,
//! receiver task and Pi session against the protected pins and the binding
//! held since `bind`, before asking for any protected task. Spend the
//! once-only release. Recheck. Only then obtain and verify the bounded task
//! bytes, encode the existing newline-delimited `bridge_prompt` with the
//! tighter consumption deadline, and write one frame under the writer's own
//! fence. Any partial or uncertain write is possible-send; nothing here
//! retries, replays, unspends or reacquires.
//!
//! Positive standing comes only from the two sealed ports below, and this
//! revision has no production implementation of either. The Contract B Held
//! actor's FD0 is its task-local null device by checked recipe (`OpenStdin`
//! and `AttachStdin` false) and kernel cut (`Descriptor::NullInput`), and no
//! supported Host/runtime owner binds an exclusive Host writer, through the
//! actual relay, to a successor receiver's FD0 and its single Pi session
//! (#6530). Nothing here launches, attaches, acquires a task, or enables a
//! release path; a passing inert test is not Host or runtime qualification.
#[cfg(test)]
#[path = "pi_coding_held_custody/tests.rs"]
mod tests;

use serde::Serialize;
use serde_json::json;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The receiver's input line bound (`HOST_LINE_BYTES`, "input frame bound"
/// in `receiver/pi-coding.mjs`). The terminating newline is outside it.
const RECEIVER_LINE_BYTES: usize = 131_072;

/// Attempt identity exactly as the protected owner represents it. Compared
/// for equality only; never parsed back into authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptRef {
    pub server_job_id: String,
    pub attempt: String,
    pub operation: String,
    pub host_selection_sha256: String,
}

/// One kernel task observed outside the receiver. A pid alone is not an
/// identity: start ticks, boot and container are always required.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeTask {
    pub container_id: String,
    pub pid: u32,
    pub start_ticks: String,
    pub boot_id: String,
}

/// Kernel pipe identity (`st_dev`, `st_ino`) as the custody owner observed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeEndpoint {
    pub device: u64,
    pub inode: u64,
}

/// How the Host writer reaches the receiver's FD0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputRelay {
    /// The custody owner created one kernel pipe, gave only its read end to
    /// the receiver as FD0, and holds the only writer: no reattach, inherited
    /// or alternate writer.
    ExclusiveDirectPipe,
    /// The pipe may have another writer.
    SharedPipe,
    /// A relay process sits between them (Docker attach, containerd FIFO or
    /// shim). No supported owner enforces its custody, so it is refused.
    Intermediary,
}

/// Expectations supplied by the protected attempt owner from its checked
/// Held use capability. Not deserializable: neither a request nor a
/// serialized key can supply them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleasePins {
    /// Admission owner's digest of the whole protected attempt key. Carried
    /// into the receipt; custody never checks or derives authority from it.
    pub admitted_attempt_sha256: String,
    pub attempt: AttemptRef,
    /// The Held original task that the receiver must succeed.
    pub original: RuntimeTask,
    /// Host-selected receiver construction: one in-memory Pi session and one
    /// dispatch path. A receiver-reported session ID cannot replace it.
    pub receiver_source_sha256: String,
    pub task_sha256: String,
    pub task_max_bytes: usize,
    pub invocation_id: String,
    pub turn_correlation: String,
    pub workspace_tools: bool,
    /// Upper consumption bound for the frame, in unix milliseconds.
    pub consumption_deadline_ms: u64,
    /// Monotonic custody deadline for every observation and the write fence.
    pub until: Instant,
}

/// One fresh custody observation, owned outside the receiver and the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiverObservation {
    /// The attempt this receiver and writer were bound to by the custody owner.
    pub attempt: AttemptRef,
    pub original: RuntimeTask,
    pub receiver: RuntimeTask,
    /// Receiver FD0, observed from outside the receiver.
    pub receiver_input: PipeEndpoint,
    /// The Host-held writer.
    pub host_writer: PipeEndpoint,
    pub relay: InputRelay,
    pub receiver_source_sha256: String,
    /// Session the receiver constructed: continuity only, never sufficient.
    pub session_id: String,
    /// Digest of the custody-retained evidence for this observation.
    pub evidence_sha256: String,
    pub observed_at: Instant,
}

/// Receiver, endpoint and session checked at `bind`; every later observation
/// must match it. Constructed only by this module's checker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundReceiver {
    receiver: RuntimeTask,
    endpoint: PipeEndpoint,
    session_id: String,
    evidence_sha256: String,
}

impl BoundReceiver {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    fn continues(&self, observation: &ReceiverObservation) -> bool {
        self.receiver == observation.receiver
            && self.endpoint == observation.receiver_input
            && self.session_id == observation.session_id
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CustodyRefusal {
    Pins,
    Closed,
    NotCurrent,
    ObservationAbsent,
    Stale,
    CrossedAttempt,
    CrossedRuntime,
    EndpointUnbound,
    SessionUnbound,
    ContinuityLost,
    AlreadySpent,
    SpendUnknown,
    TaskUnavailable,
    TaskMismatch,
    FrameBound,
    Fenced,
    WriteIncomplete,
}

/// Outcome of one release transition. `Sent` is one complete logical frame
/// on the bound writer, not receiver consumption or acceptance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "disposition", rename_all = "snake_case")]
pub enum Disposition {
    /// Not spent by this transition; nothing acquired or written.
    Refused {
        refusal: CustodyRefusal,
    },
    /// Spent, or spend outcome unknown; no byte written. Never rearmed.
    SpentNoSend {
        refusal: CustodyRefusal,
    },
    Sent {
        frame_bytes: usize,
    },
    /// Partial, interrupted or unknown write: contained, never retried.
    PossibleSend {
        refusal: CustodyRefusal,
    },
}

/// Payload-free release receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReleaseReceipt {
    pub admitted_attempt_sha256: String,
    pub custody_evidence_sha256: String,
    pub disposition: Disposition,
}

mod sealed {
    pub trait Sealed {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpendOutcome {
    Spent,
    AlreadySpent,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    NotStarted,
    Complete,
    Incomplete,
}

/// Host transport custody owner for one held receiver. Sealed: only the
/// owning Host custody code may implement it, and none does yet.
pub trait HeldReceiverCustody: sealed::Sealed {
    /// A fresh outside observation, or `None` if unavailable by `until`.
    fn observe(&mut self, attempt: &AttemptRef, until: Instant) -> Option<ReceiverObservation>;
    /// Write `frame` once on the exclusive writer bound to `bound`.
    /// Immediately before the first byte, under the writer's own exclusion,
    /// re-verify the live receiver and endpoint against `bound` and call
    /// `fence`; if either fails, write nothing and return `NotStarted`.
    /// Anything short of every byte written is `Incomplete`. Never retries.
    fn write_frame(
        &mut self,
        bound: &BoundReceiver,
        frame: &[u8],
        fence: &mut dyn FnMut() -> bool,
    ) -> WriteOutcome;
    /// Remove the live write capability; with `possible_send`, also contain
    /// and reconcile the exact actor. Called exactly once per custody.
    fn retire(&mut self, possible_send: bool);
}

/// Protected attempt owner: currentness, the once-only release and the task
/// source. Sealed for the same reason as `HeldReceiverCustody`.
pub trait HeldReleaseOwner: sealed::Sealed {
    /// The owner's current consumption bound in unix milliseconds while the
    /// attempt is unexpired, uncancelled and unrevoked. Read-only.
    fn current(&mut self, attempt: &AttemptRef) -> Option<u64>;
    /// Durably consume the attempt's single release. There is no unspend.
    fn spend_release(&mut self, attempt: &AttemptRef) -> SpendOutcome;
    /// Read at most `limit` task bytes from the source owner. Called only
    /// after this transition's `Spent`.
    fn acquire_task(&mut self, attempt: &AttemptRef, limit: usize) -> Option<Vec<u8>>;
}

fn sha256_hex(value: &str) -> bool {
    lower_hex(value, 64)
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn label(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && value.bytes().all(|b| b.is_ascii_graphic())
}

impl AttemptRef {
    fn valid(&self) -> bool {
        label(&self.server_job_id)
            && label(&self.attempt)
            && label(&self.operation)
            && sha256_hex(&self.host_selection_sha256)
    }
}

impl RuntimeTask {
    fn complete(&self) -> bool {
        sha256_hex(&self.container_id)
            && self.pid > 1
            && !self.start_ticks.is_empty()
            && self.start_ticks.len() <= 20
            && self.start_ticks.bytes().all(|b| b.is_ascii_digit())
            && lower_hex(&self.boot_id, 32)
    }
}

impl ReleasePins {
    fn valid(&self) -> bool {
        sha256_hex(&self.admitted_attempt_sha256)
            && self.attempt.valid()
            && self.original.complete()
            && sha256_hex(&self.receiver_source_sha256)
            && sha256_hex(&self.task_sha256)
            && self.task_max_bytes > 0
            && self.task_max_bytes < RECEIVER_LINE_BYTES
            && label(&self.invocation_id)
            && label(&self.turn_correlation)
            && self.consumption_deadline_ms > 0
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(u64::MAX, |d| {
            u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Owner currentness, tightened by the pinned bound and the custody deadline.
fn current_bound(
    owner: &mut impl HeldReleaseOwner,
    pins: &ReleasePins,
) -> Result<u64, CustodyRefusal> {
    let bound = owner
        .current(&pins.attempt)
        .ok_or(CustodyRefusal::NotCurrent)?
        .min(pins.consumption_deadline_ms);
    if Instant::now() >= pins.until || now_ms() >= bound {
        return Err(CustodyRefusal::NotCurrent);
    }
    Ok(bound)
}

fn check_observation(
    pins: &ReleasePins,
    observation: &ReceiverObservation,
    asked_at: Instant,
) -> Result<(), CustodyRefusal> {
    use CustodyRefusal::*;
    if observation.observed_at < asked_at || observation.observed_at >= pins.until {
        return Err(Stale);
    }
    if !sha256_hex(&observation.evidence_sha256) {
        return Err(ObservationAbsent);
    }
    if observation.attempt != pins.attempt {
        return Err(CrossedAttempt);
    }
    let (original, receiver) = (&observation.original, &observation.receiver);
    if *original != pins.original
        || !receiver.complete()
        || receiver.container_id != original.container_id
        || receiver.boot_id != original.boot_id
    {
        return Err(CrossedRuntime);
    }
    if observation.relay != InputRelay::ExclusiveDirectPipe
        || observation.host_writer != observation.receiver_input
        || observation.receiver_input.inode == 0
    {
        return Err(EndpointUnbound);
    }
    if observation.receiver_source_sha256 != pins.receiver_source_sha256
        || !label(&observation.session_id)
    {
        return Err(SessionUnbound);
    }
    Ok(())
}

fn observe_checked(
    custody: &mut impl HeldReceiverCustody,
    pins: &ReleasePins,
) -> Result<ReceiverObservation, CustodyRefusal> {
    let asked_at = Instant::now();
    let observation = custody
        .observe(&pins.attempt, pins.until)
        .ok_or(CustodyRefusal::ObservationAbsent)?;
    check_observation(pins, &observation, asked_at)?;
    Ok(observation)
}

/// Existing Host-to-receiver line: `bridge_prompt` plus the Host-set
/// `consumptionDeadlineMs`, newline-terminated. The prompt is the verified
/// task bytes verbatim.
fn encode_frame(
    pins: &ReleasePins,
    session_id: &str,
    task: Vec<u8>,
    consumption_deadline_ms: u64,
) -> Result<Vec<u8>, CustodyRefusal> {
    if task.len() > pins.task_max_bytes || crate::digest(&task) != pins.task_sha256 {
        return Err(CustodyRefusal::TaskMismatch);
    }
    let prompt = String::from_utf8(task).map_err(|_| CustodyRefusal::TaskMismatch)?;
    let mut line = serde_json::to_vec(&json!({
        "type": "bridge_prompt",
        "sessionId": session_id,
        "invocationId": pins.invocation_id,
        "turnCorrelation": pins.turn_correlation,
        "prompt": prompt,
        "workspaceTools": pins.workspace_tools,
        "consumptionDeadlineMs": consumption_deadline_ms,
    }))
    .map_err(|_| CustodyRefusal::FrameBound)?;
    if line.len() > RECEIVER_LINE_BYTES {
        return Err(CustodyRefusal::FrameBound);
    }
    line.push(b'\n');
    Ok(line)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Held,
    Writing,
    Retired,
}

/// Holds one checked receiver binding until a single release or closure.
/// Observing never spends; any refusal or drop retires the custody.
pub struct HeldReleaseGuard<C: HeldReceiverCustody, O: HeldReleaseOwner> {
    pins: ReleasePins,
    custody: C,
    owner: O,
    bound: BoundReceiver,
    stage: Stage,
}

impl<C: HeldReceiverCustody, O: HeldReleaseOwner> HeldReleaseGuard<C, O> {
    pub fn bind(pins: ReleasePins, mut custody: C, mut owner: O) -> Result<Self, CustodyRefusal> {
        let checked = if pins.valid() {
            current_bound(&mut owner, &pins).and_then(|_| observe_checked(&mut custody, &pins))
        } else {
            Err(CustodyRefusal::Pins)
        };
        match checked {
            Ok(observation) => Ok(Self {
                bound: BoundReceiver {
                    receiver: observation.receiver,
                    endpoint: observation.receiver_input,
                    session_id: observation.session_id,
                    evidence_sha256: observation.evidence_sha256,
                },
                pins,
                custody,
                owner,
                stage: Stage::Held,
            }),
            Err(refusal) => {
                custody.retire(false);
                Err(refusal)
            }
        }
    }

    /// Non-consuming recheck: never spends, acquires or writes. A refusal
    /// closes the guard.
    pub fn observe(&mut self) -> Result<&BoundReceiver, CustodyRefusal> {
        if self.stage != Stage::Held {
            return Err(CustodyRefusal::Closed);
        }
        if let Err(refusal) = self.recheck() {
            self.retire(false);
            return Err(refusal);
        }
        Ok(&self.bound)
    }

    /// The single release transition. Consumes the guard and always retires
    /// the custody.
    pub fn release(mut self) -> ReleaseReceipt {
        let disposition = self.transition();
        self.retire(matches!(disposition, Disposition::PossibleSend { .. }));
        ReleaseReceipt {
            admitted_attempt_sha256: self.pins.admitted_attempt_sha256.clone(),
            custody_evidence_sha256: self.bound.evidence_sha256.clone(),
            disposition,
        }
    }

    fn recheck(&mut self) -> Result<u64, CustodyRefusal> {
        let bound = current_bound(&mut self.owner, &self.pins)?;
        let observation = observe_checked(&mut self.custody, &self.pins)?;
        if !self.bound.continues(&observation) {
            return Err(CustodyRefusal::ContinuityLost);
        }
        Ok(bound)
    }

    fn transition(&mut self) -> Disposition {
        use Disposition::*;
        if self.stage != Stage::Held {
            return Refused {
                refusal: CustodyRefusal::Closed,
            };
        }
        if let Err(refusal) = self.recheck() {
            return Refused { refusal };
        }
        match self.owner.spend_release(&self.pins.attempt) {
            SpendOutcome::Spent => {}
            SpendOutcome::AlreadySpent => {
                return Refused {
                    refusal: CustodyRefusal::AlreadySpent,
                };
            }
            SpendOutcome::Unknown => {
                return SpentNoSend {
                    refusal: CustodyRefusal::SpendUnknown,
                };
            }
        }
        let deadline = match self.recheck() {
            Ok(deadline) => deadline,
            Err(refusal) => return SpentNoSend { refusal },
        };
        // One byte over the bound distinguishes oversize from exact size.
        let Some(task) = self
            .owner
            .acquire_task(&self.pins.attempt, self.pins.task_max_bytes + 1)
        else {
            return SpentNoSend {
                refusal: CustodyRefusal::TaskUnavailable,
            };
        };
        let frame = match encode_frame(&self.pins, &self.bound.session_id, task, deadline) {
            Ok(frame) => frame,
            Err(refusal) => return SpentNoSend { refusal },
        };
        self.stage = Stage::Writing;
        let (pins, owner) = (&self.pins, &mut self.owner);
        let mut fence = || current_bound(owner, pins).is_ok_and(|bound| bound >= deadline);
        match self.custody.write_frame(&self.bound, &frame, &mut fence) {
            WriteOutcome::NotStarted => SpentNoSend {
                refusal: CustodyRefusal::Fenced,
            },
            WriteOutcome::Complete => Sent {
                frame_bytes: frame.len(),
            },
            WriteOutcome::Incomplete => PossibleSend {
                refusal: CustodyRefusal::WriteIncomplete,
            },
        }
    }

    fn retire(&mut self, possible_send: bool) {
        if self.stage != Stage::Retired {
            self.stage = Stage::Retired;
            self.custody.retire(possible_send);
        }
    }
}

impl<C: HeldReceiverCustody, O: HeldReleaseOwner> Drop for HeldReleaseGuard<C, O> {
    fn drop(&mut self) {
        // A drop mid-write cannot rule out a sent byte.
        let possible_send = self.stage == Stage::Writing;
        self.retire(possible_send);
    }
}
