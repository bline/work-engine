//! Host side of the closed A11 controlled Builder entry.
//!
//! The Server consults [`ControlledBuilderHost::held_continuation`] before any
//! read or Campaign commit, then moves the committed attempt into
//! [`ControlledBuilderHost::enter`] exactly once. A Host observation returned
//! from `enter` is the implementer's own type: it is not release, task
//! acquisition, startup credit or endpoint proof.
use std::convert::Infallible;
use std::path::Path;

use slice_campaign::controlled_builder_admission::CommittedBuilderAttempt;

/// Earliest real edge missing from the shared Pi init-only machinery for an
/// honest A11 Held. Stated against the owning seam, not a modeled endpoint.
pub const MISSING_HELD_EDGE: &str = "pi_init_only_ready::acquisition::run_mode admits only \
Admission::Fixture(QualificationPort, AttemptBinding) or Admission::Foreground(ForegroundSelection); \
it opens Custody::begin and journals Kind::Selection before Admission::spend, and returns a Verdict \
after natural finish, dropping the original Start and stdout handles at Held. Missing: an admission \
variant that consumes a CommittedBuilderAttempt as its spend before Custody::begin and the Selection \
journal, and a Held continuation that keeps the original Start/stdout ownership, fence and retirement \
obligation bound to the attempt and operation instead of a Verdict.";

/// The actual Host cannot yet carry an A11 attempt to Held.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("controlled Builder Held continuation unavailable: {MISSING_HELD_EDGE}")]
pub struct MissingHeldEdge;

#[derive(Debug, thiserror::Error)]
pub enum HostEntryFailure {
    /// No Host effect happened. The committed attempt stays committed.
    #[error("Host refused before any effect: {0}")]
    BeforeEffect(String),
    /// A Host effect may have happened.
    #[error("Host entry outcome unknown: {0}")]
    Unknown(String),
}

/// One Host behind the closed Server entry. `enter` is called at most once per
/// committed attempt and is never retried.
pub trait ControlledBuilderHost {
    type Joined;
    /// Whether this Host has a real Held continuation. Must not read or write.
    fn held_continuation(&self) -> Result<(), MissingHeldEdge>;
    fn enter(
        &self,
        attempt: CommittedBuilderAttempt,
        operation_dir: &Path,
    ) -> Result<Self::Joined, HostEntryFailure>;
}

/// The actual Pi init-only Host.
pub struct PiInitOnlyHost;

impl ControlledBuilderHost for PiInitOnlyHost {
    type Joined = Infallible;

    fn held_continuation(&self) -> Result<(), MissingHeldEdge> {
        Err(MissingHeldEdge)
    }

    fn enter(
        &self,
        attempt: CommittedBuilderAttempt,
        _operation_dir: &Path,
    ) -> Result<Infallible, HostEntryFailure> {
        drop(attempt);
        Err(HostEntryFailure::BeforeEffect(MISSING_HELD_EDGE.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actual_host_reports_the_missing_held_edge_without_effects() {
        let error = PiInitOnlyHost.held_continuation().unwrap_err();
        let text = error.to_string();
        assert!(text.contains("Admission::spend") && text.contains("Held continuation"));
    }
}
