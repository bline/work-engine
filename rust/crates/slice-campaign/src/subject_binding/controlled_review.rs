//! Native review subject for a checked controlled export. This is not a
//! historical checkpoint, gate receipt or review issuance.
use std::path::Path;

use serde_json::{Value, json};

use super::{
    CheckedControlledExport, git, git_text, raw_sha256, task_patch_digest,
    verify_candidate_snapshot, verify_prebuild_baseline,
};
use crate::{CampaignError, CandidateRef, Result, codec::campaign_digest};

#[derive(Clone)]
pub struct ControlledReviewSubject {
    identity: crate::CampaignIdentity,
    baseline: crate::Baseline,
    gate_a_digest: String,
    candidate: CandidateRef,
    profile: Value,
    profile_digest: String,
    export_receipt: Value,
}

impl ControlledReviewSubject {
    pub fn identity(&self) -> &crate::CampaignIdentity {
        &self.identity
    }
    pub fn baseline(&self) -> &crate::Baseline {
        &self.baseline
    }
    pub fn gate_a_digest(&self) -> &str {
        &self.gate_a_digest
    }
    pub fn candidate(&self) -> &CandidateRef {
        &self.candidate
    }
    pub fn profile(&self) -> &Value {
        &self.profile
    }
    pub fn profile_digest(&self) -> &str {
        &self.profile_digest
    }
    pub fn export_receipt(&self) -> &Value {
        &self.export_receipt
    }
}

fn invalid(reason: &str) -> CampaignError {
    CampaignError::Subject(format!("controlled native review: {reason}"))
}

/// Validate physical source and derive a native request subject from exactly
/// the controlled export. In production the caller must obtain the checked
/// export from live Campaign selection readback, not a detached object alone.
/// The profile reports deterministic physical changes, not correctness,
/// coverage, or a structural/semantic risk verdict.
pub fn verify_controlled_review_subject(
    repository: &Path,
    export: &CheckedControlledExport,
) -> Result<ControlledReviewSubject> {
    verify_prebuild_baseline(repository, &export.attempt().baseline)?;
    if git_text(repository, &["rev-parse", "--verify", "HEAD"], 128)? != export.commit()
        || git_text(
            repository,
            &["show", "-s", "--format=%T %P", export.commit()],
            256,
        )? != format!("{} {}", export.tree(), export.parent())
        || task_patch_digest(
            repository,
            &export.attempt().baseline.accepted_tree,
            export.tree(),
        )? != export.task_patch_digest()
    {
        return Err(invalid("checkout is not the exact canonical export"));
    }
    verify_candidate_snapshot(repository, export.tree())?;
    let raw = git(
        repository,
        &[
            "diff-tree",
            "-r",
            "--numstat",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            &export.attempt().baseline.accepted_tree,
            export.tree(),
        ],
        4 * 1024 * 1024,
    )?;
    if raw.last() != Some(&0) {
        return Err(invalid("physical numstat missing or truncated"));
    }
    let mut changes = Vec::new();
    for line in raw[..raw.len() - 1].split(|b| *b == 0) {
        let line = std::str::from_utf8(line).map_err(|_| invalid("physical path is not UTF-8"))?;
        let fields = line.splitn(3, '\t').collect::<Vec<_>>();
        let [added, deleted, name] = fields.as_slice() else {
            return Err(invalid("invalid numstat entry"));
        };
        let counts = if *added == "-" && *deleted == "-" {
            Value::Null
        } else {
            json!({"added":added.parse::<u64>().map_err(|_| invalid("invalid added count"))?,
                "deleted":deleted.parse::<u64>().map_err(|_| invalid("invalid deleted count"))?})
        };
        changes.push(json!({"path":name,"lineCounts":counts}));
    }
    let export_receipt = json!({
        "schema":"work-engine.controlled-native-review.export.v1",
        "attemptSha256":campaign_digest(&serde_json::to_value(export.attempt()).map_err(|_| invalid("attempt serialization"))?)?,
        "parent":export.parent(), "commit":export.commit(), "tree":export.tree(),
        "taskPatchDigest":export.task_patch_digest(), "gateASha256":export.gate_a_digest(),
    });
    let receipt_sha256 = raw_sha256(
        &serde_json::to_vec(&export_receipt).map_err(|_| invalid("receipt serialization"))?,
    );
    let mut profile = json!({
        "schema":"work-engine.controlled-native-review.physical.v1",
        "subject":export_receipt,
        "method":"git-numstat-v1-no-renames-no-textconv",
        "changes":changes,
    });
    let profile_digest = campaign_digest(&profile)?;
    profile["profile_digest"] = json!(profile_digest);
    let physical_profile_sha256 =
        raw_sha256(&serde_json::to_vec(&profile).map_err(|_| invalid("profile serialization"))?);
    Ok(ControlledReviewSubject {
        identity: export.attempt().identity.clone(),
        baseline: export.attempt().baseline.clone(),
        gate_a_digest: export.gate_a_digest().into(),
        candidate: CandidateRef {
            commit: export.commit().into(),
            tree: export.tree().into(),
            patch_identity: export.task_patch_digest().into(),
            receipt_sha256,
            physical_profile_sha256,
        },
        profile,
        profile_digest,
        export_receipt,
    })
}

/// Stage a checked projection in a new directory, then attach only the local
/// Git object graph of the selected export. Do not run checkout filters or
/// switch the source owner's HEAD. The caller supplies a protected private
/// destination and performs durable-selection readback around this operation.
#[cfg(feature = "controlled-builder-admission")]
pub(crate) fn stage_review_checkout(
    source: &Path,
    export: &CheckedControlledExport,
    dest: &Path,
) -> Result<()> {
    super::controlled_export::stage_checked_export(source, export, dest)?;
    let path = source
        .to_str()
        .ok_or_else(|| invalid("custody path is not UTF-8"))?;
    let format = match export.commit().len() {
        40 => "--object-format=sha1",
        64 => "--object-format=sha256",
        _ => return Err(invalid("unsupported object format")),
    };
    git(dest, &["init", "-q", "--template=", format], 128)?;
    git(
        dest,
        &[
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.file.allow=always",
            "-c",
            "core.hooksPath=/dev/null",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--",
            path,
            export.commit(),
        ],
        128,
    )?;
    git(
        dest,
        &["update-ref", "--no-deref", "HEAD", export.commit()],
        128,
    )?;
    git(dest, &["read-tree", export.tree()], 128)?;
    verify_controlled_review_subject(dest, export)?;
    Ok(())
}
