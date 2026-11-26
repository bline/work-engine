//! Host side of the closed A11 controlled Builder entry.
//!
//! The Server consults [`ControlledBuilderHost::held_continuation`] before any
//! read or Campaign commit, then moves the committed attempt into
//! [`ControlledBuilderHost::enter`] exactly once. A Host observation returned
//! from `enter` is the implementer's own type: it is not release, task
//! acquisition, startup credit or endpoint proof.
use std::path::Path;

use slice_campaign::controlled_builder_admission::{CommittedBuilderAttempt, ControlledAttemptKey};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use super::init_only_ready::acquisition::ProtectedBuilderSelection;

pub const MISSING_HELD_EDGE: &str = "no protected stock Pi Host selection is active";

/// No effect adapter is installed on the default route.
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
    /// Recheck the selected installation before commit, outside the Campaign
    /// gate. No runtime mutation and no authority to select a different Host.
    fn preflight(&self) -> Result<(), String> {
        Ok(())
    }
    /// In-memory veto only. No owner callbacks or effects. This compares an
    /// independently loaded Host selection with the owner's proposed key.
    fn verify_selection(&self, key: &ControlledAttemptKey) -> Result<(), String>;
    fn enter(
        &self,
        attempt: CommittedBuilderAttempt,
        operation_dir: &Path,
    ) -> Result<Self::Joined, HostEntryFailure>;
}

/// Historical Host evidence. Only confirmed Campaign terminal reconciliation
/// retires exclusion; nothing here proves receiver custody or release.
#[derive(Debug)]
pub struct BuilderHeldRecord {
    pub key: ControlledAttemptKey,
    pub held_position: u64,
    pub held_sha256: String,
    pub end_archive_sha256: Option<String>,
    pub end_observation_error: Option<String>,
    pub campaign_terminal_sha256: Option<String>,
    pub campaign_terminal_error: Option<String>,
}

/// The actual Pi init-only Host. The disabled default does not resolve or
/// read the protected profile. Only protected service startup may load it.
#[derive(Default)]
pub struct PiInitOnlyHost {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    selection: Option<ProtectedBuilderSelection>,
}

impl PiInitOnlyHost {
    pub fn load_protected() -> crate::Result<Self> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            Ok(Self {
                selection: Some(ProtectedBuilderSelection::load()?),
            })
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        crate::refuse(MISSING_HELD_EDGE)
    }
}

impl ControlledBuilderHost for PiInitOnlyHost {
    type Joined = BuilderHeldRecord;

    fn held_continuation(&self) -> Result<(), MissingHeldEdge> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if self.selection.is_some() {
            return Ok(());
        }
        Err(MissingHeldEdge)
    }

    fn preflight(&self) -> Result<(), String> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(selection) = &self.selection {
            return selection.preflight().map_err(|e| e.to_string());
        }
        Err(MISSING_HELD_EDGE.into())
    }

    fn verify_selection(&self, _key: &ControlledAttemptKey) -> Result<(), String> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(selection) = &self.selection {
            return selection.verify_attempt(_key).map_err(|e| e.to_string());
        }
        Err(MISSING_HELD_EDGE.into())
    }

    fn enter(
        &self,
        attempt: CommittedBuilderAttempt,
        operation_dir: &Path,
    ) -> Result<BuilderHeldRecord, HostEntryFailure> {
        let before = HostEntryFailure::BeforeEffect;
        if !attempt.has_protected_selection() {
            return Err(before(
                "attempt was not committed from the protected Campaign selection".into(),
            ));
        }
        self.verify_selection(attempt.key()).map_err(before)?;
        if operation_dir.file_name().and_then(|v| v.to_str()) != Some(&attempt.key().operation_id) {
            return Err(before(
                "operation directory crossed the exact committed attempt".into(),
            ));
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(selection) = &self.selection {
            return attempt
                .with_execution(|writer| selection.run(writer))
                .map_err(|e| HostEntryFailure::Unknown(e.to_string()));
        }
        Err(before(MISSING_HELD_EDGE.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actual_host_reports_the_missing_held_edge_without_effects() {
        let error = PiInitOnlyHost::default().held_continuation().unwrap_err();
        assert!(error.to_string().contains(MISSING_HELD_EDGE));
    }
}
