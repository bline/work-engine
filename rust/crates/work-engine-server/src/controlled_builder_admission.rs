//! Closed Server entry for one A11 controlled Builder attempt.
//!
//! Order: Host Held capability (no reads) → private operations root → durable
//! Campaign one-shot commit → Server operation binding with an uncertain entry
//! record → exactly one Host entry. The caller supplies the already-live
//! Campaign owner; this entry never opens one. Every failure after commit
//! leaves the attempt committed and unresolved; it needs an independent
//! terminal or abort and is never retried here. Failure to record a Host join
//! returns that join to its caller without claiming it was recorded. There
//! is no generic job-class route or installed approval source for this entry.
#![cfg_attr(
    not(test),
    allow(dead_code, reason = "no installed approval source; offline cut")
)]
use std::path::{Path, PathBuf};

use serde_json::json;
use slice_campaign::controlled_builder_admission::{
    AdmissionError, ControlledAttemptKey, OwnerPins,
};
use slice_campaign::{Campaign, CampaignRef};
use work_engine_manual_host::pi_docker::controlled_builder::{
    ControlledBuilderHost, HostEntryFailure, MissingHeldEdge,
};

use crate::job::{normal_absolute, private_dir, write_new};

const SCHEMA: &str = "work-engine.server.controlled-builder-entry.v1";

#[derive(Debug)]
pub(crate) enum EntryError<J> {
    /// The Host has no real Held continuation. Nothing was read or written.
    Disabled(MissingHeldEdge),
    /// Refused before commit. No Campaign commit and no Server or Host effect.
    BeforeCommit(String),
    /// The commit may be durable. Reconcile the attempt; never recommit.
    #[cfg_attr(
        test,
        allow(
            dead_code,
            reason = "lost acknowledgment is exercised at the Campaign owner"
        )
    )]
    CommitUnknown { attempt_id: String, reason: String },
    /// Committed and unresolved; needs an independent terminal or abort.
    AfterCommit {
        key: Box<ControlledAttemptKey>,
        stage: &'static str,
        reason: String,
    },
    /// The Host joined, but recording it failed or is uncertain. The caller
    /// still owns the join for independent disposition of this exact attempt.
    JoinUnrecorded {
        entry: Box<Entered<J>>,
        reason: String,
    },
}

/// The Host's own joined observation for the committed attempt. Not release,
/// task acquisition, startup credit or endpoint proof.
#[derive(Debug)]
pub(crate) struct Entered<J> {
    pub(crate) key: ControlledAttemptKey,
    pub(crate) operation_dir: PathBuf,
    pub(crate) joined: J,
}

pub(crate) fn enter<H: ControlledBuilderHost>(
    host: &H,
    campaign: &Campaign,
    pins: OwnerPins<'_>,
    expected: &CampaignRef,
    operations_root: &Path,
) -> Result<Entered<H::Joined>, EntryError<H::Joined>> {
    host.held_continuation().map_err(EntryError::Disabled)?;
    if !normal_absolute(operations_root) || !private_dir(operations_root) {
        return Err(EntryError::BeforeCommit(
            "operations root is not a private absolute directory".into(),
        ));
    }
    let attempt =
        campaign
            .commit_controlled_builder(pins, expected)
            .map_err(|error| match error {
                AdmissionError::Refused(error) => EntryError::BeforeCommit(error.to_string()),
                AdmissionError::OutcomeUnknown { attempt_id, reason } => {
                    EntryError::CommitUnknown { attempt_id, reason }
                }
            })?;
    let key = attempt.key().clone();
    let after = |stage: &'static str, reason: String| EntryError::AfterCommit {
        key: Box::new(key.clone()),
        stage,
        reason,
    };
    let dir = operations_root.join(&key.operation_id);
    std::fs::create_dir(&dir).map_err(|error| after("bind_operation", error.to_string()))?;
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .map_err(|error| after("bind_operation", error.to_string()))?;
    let record = |name: &str, state: &str| {
        write_new(
            &dir.join(name),
            &json!({"schema": SCHEMA, "attempt_id": key.attempt_id,
                    "operation_id": key.operation_id, "state": state}),
        )
    };
    write_new(
        &dir.join("binding.json"),
        &json!({"schema": SCHEMA, "key": key}),
    )
    .map_err(|error| after("bind_operation", error.into()))?;
    // From here a Host effect may exist until a terminal record says otherwise.
    record("entry-attempt.json", "uncertain")
        .map_err(|error| after("bind_operation", error.into()))?;
    let joined = host.enter(attempt, &dir).map_err(|failure| {
        let (stage, state, reason) = match failure {
            HostEntryFailure::BeforeEffect(reason) => (
                "host_refused_before_effect",
                "host_refused_before_effect",
                reason,
            ),
            HostEntryFailure::Unknown(reason) => ("host_outcome_unknown", "uncertain", reason),
        };
        let _ = record("entry-result.json", state);
        after(stage, reason)
    })?;
    let recorded = record("entry-result.json", "joined");
    let entry = Entered {
        key,
        operation_dir: dir,
        joined,
    };
    match recorded {
        Ok(()) => Ok(entry),
        Err(reason) => Err(EntryError::JoinUnrecorded {
            entry: Box::new(entry),
            reason: reason.into(),
        }),
    }
}

#[cfg(test)]
mod tests;
