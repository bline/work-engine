//! Reader-side archive boundary. A protected composition must supply the
//! retained keeper directories and independently attested record digests.
//! There is deliberately no request/path loader, archive issuer, or selected
//! installed producer here. An archive transports observations attributed
//! to the named owner; it cannot turn configured flags into measurements.
use std::cell::RefCell;
use std::fs::{File, Metadata};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;

use rustix::fs::{Mode, OFlags, openat};
use serde::de::DeserializeOwned;

use super::*;
use crate::codec::raw_sha256;
use crate::controlled_builder_admission::ControlledSelectionOwner;
use crate::{Campaign, InitialCompletionOwners, InitialOutcomeLocator};

#[cfg(test)]
mod tests;

const RECORD_CAP: u64 = 1024 * 1024;
const EVIDENCE_CAP: u64 = 8 * 1024 * 1024;

fn invalid(reason: &str) -> CampaignError {
    CampaignError::Subject(reason.into())
}

fn io(error: std::io::Error) -> CampaignError {
    CampaignError::Io(error.to_string())
}

fn stable(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

/// A retained directory from the selected keeper, not the Builder, and a
/// digest from the protected reader selection, never from within the record.
pub(super) struct OwnerArchive {
    directory: File,
    uid: u32,
    device: u64,
    record_sha256: String,
}

impl OwnerArchive {
    pub(super) fn new(directory: File, uid: u32, record_sha256: String) -> Result<Self> {
        require_sha(&record_sha256, "attested keeper record")?;
        let meta = directory.metadata().map_err(io)?;
        if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o7022 != 0 {
            return Err(invalid("evidence keeper directory is not protected"));
        }
        Ok(Self {
            directory,
            uid,
            device: meta.dev(),
            record_sha256,
        })
    }

    fn read(&self, name: &str, bound: u64, sha: &str) -> Result<Option<Vec<u8>>> {
        require_sha(sha, "retained evidence digest")?;
        let dir = self.directory.metadata().map_err(io)?;
        if dir.uid() != self.uid || dir.mode() & 0o7022 != 0 {
            return Err(invalid("evidence keeper directory permissions changed"));
        }
        let file = match openat(
            &self.directory,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(e) if std::io::Error::from(e).kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io(e.into())),
        };
        let before = file.metadata().map_err(io)?;
        if !before.is_file()
            || before.uid() != self.uid
            || before.dev() != self.device
            || before.nlink() != 1
            || before.mode() & 0o7133 != 0
            || !(1..=bound).contains(&before.len())
        {
            return Err(invalid(
                "evidence member is not a bounded keeper-owned file",
            ));
        }
        let mut bytes = Vec::new();
        (&file)
            .take(bound + 1)
            .read_to_end(&mut bytes)
            .map_err(io)?;
        if !stable(&before, &file.metadata().map_err(io)?)
            || bytes.len() as u64 != before.len()
            || raw_sha256(&bytes) != sha
        {
            return Err(invalid(
                "retained keeper evidence changed or differs from pin",
            ));
        }
        Ok(Some(bytes))
    }

    fn record<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        self.read(name, RECORD_CAP, &self.record_sha256)?
            .map(|bytes| {
                serde_json::from_slice(&bytes).map_err(|_| invalid("keeper record is malformed"))
            })
            .transpose()
    }

    fn require_member(&self, name: &str, sha: &str) -> Result<()> {
        self.read(name, EVIDENCE_CAP, sha)?
            .ok_or_else(|| invalid("keeper evidence member missing"))?;
        Ok(())
    }
}

fn observed<T>(value: Result<Option<T>>) -> OwnerReadback<T> {
    match value {
        Ok(Some(v)) => OwnerReadback::Observed(v),
        Ok(None) => OwnerReadback::Absent,
        Err(e) => OwnerReadback::Unresolved(e.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Case {
    input_id: String,
    checked_result_sha256: String,
    passed: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GateBRecord {
    schema: String,
    attempt: A11AttemptKey,
    producer: String,
    export: ExportIdentity,
    gate_a_receipt_sha256: String,
    harness: ObservedHarness,
    execution_policy_sha256: String,
    execution_sha256: String,
    cleanup_sha256: String,
    cases: Vec<Case>,
    verdict: GateBVerdict,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct D7Record {
    schema: String,
    attempt: A11AttemptKey,
    observer: String,
    actor_sha256: String,
    confinement_policy_sha256: String,
    enforcement: D7Enforcement,
    status: D7Status,
    effective_readback_sha256: String,
}

/// Distinct keepers for evaluator and effective-state observations. A
/// protected caller must derive case IDs and execution policy from the
/// independently frozen inputs. They are not selected by the archive.
pub(super) struct RetainedReaders {
    gate_b: OwnerArchive,
    d7: OwnerArchive,
    cases: Vec<String>,
    execution_policy_sha256: String,
}

impl RetainedReaders {
    pub(super) fn new(
        gate_b: OwnerArchive,
        d7: OwnerArchive,
        builder_uid: u32,
        cases: Vec<String>,
        execution_policy_sha256: String,
    ) -> Result<Self> {
        require_sha(&execution_policy_sha256, "Gate B execution policy")?;
        let unique: std::collections::BTreeSet<_> = cases.iter().collect();
        if gate_b.uid == builder_uid
            || d7.uid == builder_uid
            || gate_b.uid == d7.uid
            || cases.is_empty()
            || unique.len() != cases.len()
            || cases.iter().any(|s| s.trim().is_empty())
        {
            return Err(invalid(
                "independent keepers or exact Gate B case list not established",
            ));
        }
        Ok(Self {
            gate_b,
            d7,
            cases,
            execution_policy_sha256,
        })
    }

    fn gate(
        &self,
        attempt: &A11AttemptKey,
        export: &ExportIdentity,
    ) -> Result<Option<GateBObservation>> {
        let Some(r): Option<GateBRecord> = self.gate_b.record("gate-b-result.json")? else {
            return Ok(None);
        };
        if r.schema != "work-engine.controlled-a11.gate-b.v1"
            || &r.attempt != attempt
            || &r.export != export
            || r.execution_policy_sha256 != self.execution_policy_sha256
            || !r
                .cases
                .iter()
                .map(|c| c.input_id.as_str())
                .eq(self.cases.iter().map(String::as_str))
        {
            return Err(invalid(
                "Gate B record does not cover the pinned execution and cases",
            ));
        }
        self.gate_b
            .require_member("gate-b-execution", &r.execution_sha256)?;
        self.gate_b
            .require_member("gate-b-cleanup", &r.cleanup_sha256)?;
        for (i, case) in r.cases.iter().enumerate() {
            // Never derive a disk path from the case ID. The keeper holds
            // one checked output at each position in the pinned case order.
            self.gate_b
                .require_member(&format!("gate-b-case-{i}"), &case.checked_result_sha256)?;
        }
        let executed =
            u32::try_from(r.cases.len()).map_err(|_| invalid("too many Gate B cases"))?;
        let passed = r.cases.iter().filter(|c| c.passed).count() as u32;
        if r.verdict == GateBVerdict::Passed && passed != executed {
            return Err(invalid("Gate B passed verdict contradicts case results"));
        }
        Ok(Some(GateBObservation {
            attempt: r.attempt,
            producer: r.producer,
            export: r.export,
            gate_a_receipt_sha256: r.gate_a_receipt_sha256,
            harness: r.harness,
            cases_executed: executed,
            cases_passed: passed,
            verdict: r.verdict,
            result_sha256: self.gate_b.record_sha256.clone(),
        }))
    }

    fn confinement(&self, attempt: &A11AttemptKey) -> Result<Option<D7Observation>> {
        let Some(r): Option<D7Record> = self.d7.record("d7-result.json")? else {
            return Ok(None);
        };
        if r.schema != "work-engine.controlled-a11.d7.v1" || &r.attempt != attempt {
            return Err(invalid("D7 readback does not bind the pinned attempt"));
        }
        if r.enforcement == D7Enforcement::Effective {
            self.d7
                .require_member("d7-effective-readback", &r.effective_readback_sha256)?;
        }
        Ok(Some(D7Observation {
            attempt: r.attempt,
            observer: r.observer,
            actor_sha256: r.actor_sha256,
            confinement_policy_sha256: r.confinement_policy_sha256,
            enforcement: r.enforcement,
            status: r.status,
            readback_sha256: self.d7.record_sha256.clone(),
        }))
    }
}

impl GateBReader for RetainedReaders {
    fn read_gate_b(
        &self,
        attempt: &A11AttemptKey,
        export: &ExportIdentity,
    ) -> OwnerReadback<GateBObservation> {
        observed(self.gate(attempt, export))
    }
}

impl D7Reader for RetainedReaders {
    fn read_d7(&self, attempt: &A11AttemptKey) -> OwnerReadback<D7Observation> {
        observed(self.confinement(attempt))
    }
}

/// Recheck committed Campaign and review owner state, not a native result
/// file. No Gate B dependency, replay, recovery, or review issuance.
pub(super) struct CommittedReview<'a, 'owners> {
    campaign: RefCell<&'a mut Campaign>,
    selection: &'a ControlledSelectionOwner,
    export: &'a CheckedControlledExport,
    locator: &'a InitialOutcomeLocator,
    owners: RefCell<&'a mut InitialCompletionOwners<'owners>>,
}

/// Assemble the existing decision-package consumer from retained owner ports.
/// No publishing or approval transition is reachable through this read.
pub(super) fn read_current(
    campaign: &mut Campaign,
    selection: &ControlledSelectionOwner,
    locator: &InitialOutcomeLocator,
    owners: &mut InitialCompletionOwners<'_>,
    pins: &ControlledA11Pins,
    archived: &RetainedReaders,
) -> std::result::Result<A11DecisionPackage, A11Refusal> {
    let error = |kind, detail: &str| A11Refusal {
        refusals: vec![refusal(A11Component::Export, kind, detail)],
    };
    if !selection.owns(campaign) {
        return Err(error(
            A11RefusalKind::Crossed,
            "different live Campaign owner",
        ));
    }
    let export = selection
        .read_current_export()
        .map_err(|e| error(A11RefusalKind::Unresolved, &e.to_string()))?
        .ok_or_else(|| error(A11RefusalKind::Missing, "no durably selected export"))?;
    let review = CommittedReview {
        campaign: RefCell::new(campaign),
        selection,
        export: &export,
        locator,
        owners: RefCell::new(owners),
    };
    verify_decision_package(
        pins,
        &A11Readers {
            export: &export,
            gate_b: archived,
            d7: archived,
            review: &review,
        },
    )
}

impl CheckedReviewReader for CommittedReview<'_, '_> {
    fn read_review(
        &self,
        attempt: &A11AttemptKey,
        subject: &str,
    ) -> OwnerReadback<ReviewObservation> {
        observed((|| {
            if self.export.attempt() != attempt
                || subject
                    != (ExportIdentity {
                        commit: self.export.commit().into(),
                        tree: self.export.tree().into(),
                        task_patch_digest: self.export.task_patch_digest().into(),
                    })
                    .subject_digest()
            {
                return Err(invalid("review read crosses the exact checked export"));
            }
            let Some((view, receipt)) = self.campaign.borrow_mut().read_controlled_review(
                self.selection,
                self.export,
                self.locator,
                &mut self.owners.borrow_mut(),
            )?
            else {
                return Ok(None);
            };
            let commit_receipt_sha256 = campaign_digest(&to_value(&receipt)?)?;
            Ok(Some(ReviewObservation {
                attempt: attempt.clone(),
                subject_digest: subject.into(),
                outcome: view.kind,
                committed_revision: receipt.result_revision,
                commit_receipt_sha256,
                review_operation_id: receipt.operation_id,
                native_verdict: view.native_verdict,
            }))
        })())
    }
}
