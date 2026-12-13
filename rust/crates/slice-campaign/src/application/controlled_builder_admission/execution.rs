//! First-entry lifecycle for the exact attempt committed at the live Campaign
//! owner. Separate from all qualification grants, marks and fixture evidence.
use std::sync::{Arc, Mutex};

use serde_json::json;

use super::{CampaignInner, CommittedBuilderAttempt, ControlledAttemptKey, acknowledge};
use crate::codec::campaign_digest;
use crate::{CampaignError, require_sha};

/// Admission head and approval are frozen at commit. These states order the
/// single execution against itself, not against subsequent Campaign heads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Committed,
    Spent,
    CreateMarked,
    Created,
    StartMarked,
    Running,
    Held,
    Retired,
}

impl Stage {
    pub(crate) const fn number(self) -> i64 {
        match self {
            Self::Committed => 0,
            Self::Spent => 1,
            Self::CreateMarked => 2,
            Self::Created => 3,
            Self::StartMarked => 4,
            Self::Running => 5,
            Self::Held => 6,
            Self::Retired => 7,
        }
    }

    pub(crate) fn from_number(value: i64) -> Option<Self> {
        Some(match value {
            0 => Self::Committed,
            1 => Self::Spent,
            2 => Self::CreateMarked,
            3 => Self::Created,
            4 => Self::StartMarked,
            5 => Self::Running,
            6 => Self::Held,
            7 => Self::Retired,
            _ => return None,
        })
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::Spent => "spent",
            Self::CreateMarked => "create_marked",
            Self::Created => "created",
            Self::StartMarked => "start_marked",
            Self::Running => "running",
            Self::Held => "held",
            Self::Retired => "retired",
        }
    }
}

/// Observation only. A mark records authorization of one exact intent,
/// not evidence that the runtime received or applied it.
#[derive(Debug, PartialEq, Eq)]
pub struct Step {
    pub stage: Stage,
    pub previous_sha256: String,
    pub witness_sha256: String,
    pub sha256: String,
}

impl Step {
    pub(crate) fn new(
        key_digest: &str,
        stage: Stage,
        previous: &str,
        witness: &str,
    ) -> Result<Self, CampaignError> {
        require_sha(witness, "controlled Builder phase witness")?;
        let sha256 = campaign_digest(&json!({
            "domain": "work-engine.a11-execution-step.v1",
            "attemptKeySha256": key_digest,
            "previousSha256": previous,
            "stage": stage.label(),
            "witnessSha256": witness,
        }))?;
        Ok(Self {
            stage,
            previous_sha256: previous.into(),
            witness_sha256: witness.into(),
            sha256,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ExecutionProgress {
    pub key: ControlledAttemptKey,
    pub stages: Vec<Step>,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    #[error("controlled Builder execution is fenced or out of order")]
    Order,
    #[error(transparent)]
    Invalid(#[from] CampaignError),
    #[error("controlled Builder {stage} write not confirmed for {attempt_id}: {reason}")]
    Unconfirmed {
        attempt_id: String,
        stage: &'static str,
        reason: String,
    },
}

/// Borrowed by exactly one Host continuation. This borrow cannot escape the
/// scope as a writer, and no observation or durable history creates one.
/// A not-confirmed write fences the scope permanently; no subsequent mark
/// can follow it, even if the storage transaction later proves durable.
pub struct ScopedExecution {
    pub(super) owner: Arc<Mutex<CampaignInner>>,
    pub(super) key: ControlledAttemptKey,
    pub(super) key_digest: String,
    pub(super) current: Option<(Stage, String)>,
}

impl CommittedBuilderAttempt {
    /// Consume this confirmed result to lend the sole execution writer to a
    /// local Host acquisition scope. Dropping the scope does not settle or
    /// release the attempt's exclusion.
    pub fn with_execution<T>(self, run: impl FnOnce(&mut ScopedExecution) -> T) -> T {
        run(&mut ScopedExecution {
            current: Some((Stage::Committed, self.key_digest.clone())),
            owner: self.owner,
            key: self.key,
            key_digest: self.key_digest,
        })
    }
}

impl ScopedExecution {
    pub fn key(&self) -> &ControlledAttemptKey {
        &self.key
    }

    pub fn key_sha256(&self) -> &str {
        &self.key_digest
    }

    fn advance(
        &mut self,
        expected: Stage,
        next: Stage,
        witness_sha256: &str,
    ) -> Result<String, ExecutionError> {
        let Some((stage, previous)) = self.current.as_ref() else {
            return Err(ExecutionError::Order);
        };
        if *stage != expected {
            return Err(ExecutionError::Order);
        }
        let step = Step::new(&self.key_digest, next, previous, witness_sha256)?;
        self.current = None;
        let unconfirmed = |reason: String| ExecutionError::Unconfirmed {
            attempt_id: self.key.attempt_id.clone(),
            stage: next.label(),
            reason,
        };
        let mut owner = self
            .owner
            .lock()
            .map_err(|_| unconfirmed("owner gate poisoned".into()))?;
        owner
            .store
            .confirm_controlled_builder_step(
                &self.key,
                &self.key_digest,
                expected,
                &step,
                acknowledge(),
            )
            .map_err(|error| unconfirmed(error.to_string()))?;
        self.current = Some((next, step.sha256.clone()));
        Ok(step.sha256)
    }

    /// Spend once, against the Host selection already committed with the owner.
    pub fn spend(&mut self) -> Result<String, ExecutionError> {
        let selection = self.key.host_selection_sha256.clone();
        self.advance(Stage::Committed, Stage::Spent, &selection)
    }

    /// Commit the exact Create intent before the Host may issue it.
    pub fn mark_create(&mut self, request_sha256: &str) -> Result<String, ExecutionError> {
        self.advance(Stage::Spent, Stage::CreateMarked, request_sha256)
    }

    /// Record the checked exact Create readback, not a retry permit.
    pub fn confirm_created(&mut self, checked_sha256: &str) -> Result<String, ExecutionError> {
        self.advance(Stage::CreateMarked, Stage::Created, checked_sha256)
    }

    /// Commit the exact Start intent before the Host may issue it.
    pub fn mark_start(&mut self, request_sha256: &str) -> Result<String, ExecutionError> {
        self.advance(Stage::Created, Stage::StartMarked, request_sha256)
    }

    /// Record the checked original running execution, before Held.
    pub fn confirm_running(&mut self, checked_sha256: &str) -> Result<String, ExecutionError> {
        self.advance(Stage::StartMarked, Stage::Running, checked_sha256)
    }

    /// Record the exact checked Held cut. Neither this fact nor the phase
    /// digest proves receiver attachment, task release, or terminal absence.
    pub fn confirm_held(&mut self, checked_sha256: &str) -> Result<String, ExecutionError> {
        self.advance(Stage::Running, Stage::Held, checked_sha256)
    }

    /// Fence original-only retirement before any possible successor effect.
    /// A confirmed mark belongs to this live scope; it is neither a receiver
    /// capability nor proof that a successor exists. This path cannot discharge
    /// the obligation, including when no effect can later be proved.
    pub fn arm_successor(&mut self, intent_sha256: &str) -> Result<String, ExecutionError> {
        let Some((Stage::Held, held)) = self.current.as_ref() else {
            return Err(ExecutionError::Order);
        };
        require_sha(intent_sha256, "controlled successor intent")?;
        let mark = campaign_digest(&json!({
            "domain": "work-engine.a11-successor-mark.v1",
            "attemptKeySha256": self.key_digest,
            "heldSha256": held,
            "intentSha256": intent_sha256,
        }))?;
        let mut owner = self.owner.lock().map_err(|_| ExecutionError::Order)?;
        if let Err(error) = owner.store.arm_controlled_builder_successor(
            &self.key,
            &self.key_digest,
            held,
            intent_sha256,
            &mark,
            acknowledge(),
        ) {
            self.current = None;
            return Err(ExecutionError::Unconfirmed {
                attempt_id: self.key.attempt_id.clone(),
                stage: "successor_marked",
                reason: error.to_string(),
            });
        }
        Ok(mark)
    }

    /// Reconcile the exact original natural end. The caller supplies no proof,
    /// path, subject or digest. The Campaign owner independently reads its
    /// retained protected source, then appends against the same durable Held.
    /// Missing evidence is not absence; an uncertain write fences this owner.
    pub fn reconcile_natural_end(&mut self) -> Result<String, ExecutionError> {
        let Some((Stage::Held, predecessor)) = self.current.as_ref() else {
            return Err(ExecutionError::Order);
        };
        let mut owner = self.owner.lock().map_err(|_| ExecutionError::Order)?;
        if owner
            .store
            .controlled_builder_has_successor(&self.key, &self.key_digest)?
        {
            return Err(CampaignError::Conflict(
                "original retirement does not settle the armed successor or its outstanding work"
                    .into(),
            )
            .into());
        }
        let reader = owner.controlled_terminal.as_ref().ok_or_else(|| {
            CampaignError::Unsupported("controlled Builder terminal source not configured".into())
        })?;
        let chain = owner
            .store
            .controlled_builder_steps(&self.key, &self.key_digest)?;
        if !chain
            .last()
            .is_some_and(|s| s.stage == Stage::Held && &s.sha256 == predecessor)
        {
            return Err(ExecutionError::Order);
        }
        let witness = reader.observe(&self.key, &self.key_digest, &chain)?;
        let step = Step::new(&self.key_digest, Stage::Retired, predecessor, &witness)?;
        self.current = None;
        owner
            .store
            .confirm_controlled_builder_step(
                &self.key,
                &self.key_digest,
                Stage::Held,
                &step,
                acknowledge(),
            )
            .map_err(|error| ExecutionError::Unconfirmed {
                attempt_id: self.key.attempt_id.clone(),
                stage: Stage::Retired.label(),
                reason: error.to_string(),
            })?;
        self.current = Some((Stage::Retired, step.sha256.clone()));
        Ok(step.sha256)
    }
}
