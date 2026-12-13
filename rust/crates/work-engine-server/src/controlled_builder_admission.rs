//! Closed Server entry for one A11 controlled Builder attempt.
//!
//! Order: Host Held capability (no reads) → private operations root → durable
//! Campaign one-shot commit → Server operation binding with an uncertain entry
//! record → exactly one Host entry. The caller supplies the already-live
//! Campaign owner; this entry never opens one. Every failure after commit
//! leaves the attempt committed and unresolved; it needs an independent
//! terminal or abort and is never retried here. Failure to record a Host join
//! returns that join to its caller without claiming it was recorded. There
//! is no generic job-class route. The protected service startup is the only
//! source of current approval in this composition.
#![cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "closed first-entry path is not dispatched by installed Server"
    )
)]
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use review_workflow::startup::{FilePin as NativeStartupPin, TrustedStartup};

use serde::Deserialize;
use serde_json::json;
#[cfg(test)]
use slice_campaign::controlled_builder_admission::open_selected_owner;
use slice_campaign::controlled_builder_admission::{
    AdmissionError, ControlledAttemptKey, ControlledSelectionOwner, open_protected_selected_owner,
};
use slice_campaign::{Campaign, CampaignError, CampaignRef};
use work_engine_manual_host::pi_docker::controlled_builder::{
    BuilderHeldRecord, ControlledBuilderHost, HostEntryFailure, MissingHeldEdge, PiInitOnlyHost,
};

use crate::job::{normal_absolute, private_dir, write_new};

/// Only deserialized inside the service's protected startup configuration.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StartupSelection {
    #[cfg(test)]
    prebuild_sha256: String,
    #[cfg(test)]
    prebuild_document: String,
    #[cfg(not(test))]
    #[serde(rename = "prebuild_sha256")]
    _prebuild_sha256: String,
    #[cfg(not(test))]
    #[serde(rename = "prebuild_document")]
    _prebuild_document: String,
    current_approval: Option<String>,
    operations_root: Option<PathBuf>,
    #[serde(default)]
    dispatch: bool,
    // Interpreted only by the Campaign owner from the retained startup file.
    #[serde(rename = "export_source")]
    _export_source: Option<serde_json::Value>,
}

pub(crate) struct StartedOwner {
    pub(crate) campaign: Campaign,
    pub(crate) selection: Arc<ControlledSelectionOwner>,
}

pub(crate) struct StartedEntry {
    owner: StartedOwner,
    host: PiInitOnlyHost,
    operations_root: Option<PathBuf>,
    dispatch: bool,
}

/// Retained local A11 review entry. Neither an RPC caller nor an ordinary
/// Server startup can execute it; the one-shot process entry consumes it.
pub(crate) struct StartedNativeReview {
    startup: TrustedStartup,
    pin: NativeStartupPin,
    origin: Arc<ControlledSelectionOwner>,
}

impl StartedNativeReview {
    fn reopen(pin: &NativeStartupPin, origin: Arc<ControlledSelectionOwner>) -> review_workflow::Result<Self> {
        let startup = TrustedStartup::reopen_for_retained_controlled_export(pin, origin.clone())?;
        Ok(Self { startup, pin: pin.clone(), origin })
    }

    #[cfg(all(target_os = "linux", feature = "direct-a11-review"))]
    pub(crate) fn reopen_direct(
        pin: &NativeStartupPin,
        scope: slice_campaign::controlled_builder_admission::direct_runc::DeploymentScope,
    ) -> review_workflow::Result<Self> {
        use slice_campaign::controlled_builder_admission::direct_runc::Owner;
        let origin = Owner::open_export_owner(scope)?;
        Self::reopen(pin, Arc::new(origin))
    }

    pub(crate) async fn execute_initial(self) -> review_workflow::Result<serde_json::Value> {
        use review_workflow::protocol::{Command, Operation};
        use review_workflow::Workflow;

        // Initialization and reopening use the existing review job owner,
        // never a second execution owner for the originating Builder attempt.
        // This is its normal idempotent initialization, not a dispatch retry.
        let initialized = Workflow::initialize(self.startup)?;
        let startup = TrustedStartup::reopen_for_retained_controlled_export(&self.pin, self.origin)?;
        let command = Command {
            version: 1,
            request_id: "controlled-a11-local-initial".into(),
            operation: Operation::ExecuteInitial,
            obligation_id: Some(startup.document().obligation_id.clone()),
            operation_id: Some(startup.document().operation_id.clone()),
            expected_revision: Some(initialized.revision.as_str().into()),
        };
        Workflow::open(startup)?.run(&command).await
    }
}

impl StartedEntry {
    /// Only the same retained private origin can reopen this installed review.
    /// None of these arguments are selected by an RPC.
    pub(crate) fn reopen_native_startup(
        &self,
        pin: &NativeStartupPin,
    ) -> review_workflow::Result<StartedNativeReview> {
        StartedNativeReview::reopen(pin, self.owner.selection.clone())
    }

    /// Only the locally retained composition can reach this closed entry.
    /// No request may supply owner, profile, operation directory or grant.
    pub(crate) fn enter(
        &self,
        expected: &CampaignRef,
    ) -> Result<Entered<BuilderHeldRecord>, EntryError<BuilderHeldRecord>> {
        self.dispatch_available()
            .map_err(EntryError::BeforeCommit)?;
        let root = self
            .operations_root
            .as_deref()
            .ok_or(EntryError::Disabled(MissingHeldEdge))?;
        enter(&self.host, &self.owner.campaign, expected, root)
    }

    fn dispatch_available(&self) -> Result<(), String> {
        require_dispatch(self.dispatch).map_err(str::to_owned)
    }
}

/// Deliberately no opt-in around an incomplete capability. At protected
/// startup, reject an explicit dispatch request before reading the Host
/// selection or opening the Campaign writer. At entry, the same check keeps
/// a retained first-entry-only owner from committing a Builder attempt.
fn require_dispatch(selected: bool) -> Result<(), &'static str> {
    if !selected {
        return Err("controlled_builder_dispatch_disabled");
    }
    Err("controlled_builder_dispatch_unavailable: no exclusive Held successor receiver")
}

impl StartupSelection {
    pub(crate) fn start_protected(
        &self,
        config_path: &Path,
        retained_config: &File,
        startup_sha256: &str,
    ) -> Result<StartedEntry, &'static str> {
        if self.dispatch {
            require_dispatch(self.dispatch)?;
        }
        let host = match (&self.current_approval, &self.operations_root) {
            (None, None) => PiInitOnlyHost::default(),
            (Some(_), Some(root)) if normal_absolute(root) && private_dir(root) => {
                PiInitOnlyHost::load_protected().map_err(|_| "invalid_controlled_builder_host")?
            }
            _ => return Err("invalid_controlled_builder_operations_root"),
        };
        let (campaign, selection) =
            open_protected_selected_owner(config_path, retained_config, startup_sha256)
                .map_err(|_| "invalid_controlled_builder_owner")?;
        Ok(StartedEntry {
            owner: StartedOwner {
                campaign,
                selection: Arc::new(selection),
            },
            host,
            operations_root: self.operations_root.clone(),
            dispatch: self.dispatch,
        })
    }

    #[cfg(test)]
    fn start(&self) -> Result<StartedOwner, &'static str> {
        let (campaign, selection) = open_selected_owner(
            &self.prebuild_sha256,
            self.prebuild_document.as_bytes(),
            self.current_approval.as_deref().map(str::as_bytes),
        )
        .map_err(|_| "invalid_controlled_builder_owner")?;
        Ok(StartedOwner {
            campaign,
            selection: Arc::new(selection),
        })
    }
}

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
    expected: &CampaignRef,
    operations_root: &Path,
) -> Result<Entered<H::Joined>, EntryError<H::Joined>> {
    host.held_continuation().map_err(EntryError::Disabled)?;
    if !normal_absolute(operations_root) || !private_dir(operations_root) {
        return Err(EntryError::BeforeCommit(
            "operations root is not a private absolute directory".into(),
        ));
    }
    host.preflight().map_err(EntryError::BeforeCommit)?;
    let attempt = campaign
        .commit_controlled_builder(expected, |key| {
            host.verify_selection(key).map_err(CampaignError::Conflict)
        })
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
