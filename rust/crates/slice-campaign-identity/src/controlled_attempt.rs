//! Canonical first-entry identity. These values are evidence data, not capabilities.
use crate::{CampaignIdentity, IdentityError};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Baseline {
    pub accepted_commit: String,
    pub accepted_tree: String,
    pub inter_slice_commit: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignRevision(String);

impl CampaignRevision {
    pub fn new(value: String) -> Result<Self, IdentityError> {
        require_hex(&value, &[64], "campaign revision")?;
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The full key committed by the live Campaign owner. Copying, decoding, or
/// validating a projection of this key does not grant admission or execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlledAttemptKey {
    pub root_id: String,
    pub identity: CampaignIdentity,
    pub revision: CampaignRevision,
    pub objective_sha256: String,
    pub baseline: Baseline,
    pub approval_id: String,
    pub approval_sha256: String,
    pub attempt_id: String,
    pub operation_id: String,
    pub server_job_sha256: String,
    pub host_selection_sha256: String,
    pub task_sha256: String,
    pub task_byte_bound: u64,
    pub expires_at_unix_ms: i64,
}

fn require_hex(value: &str, widths: &[usize], name: &str) -> Result<(), IdentityError> {
    if widths.contains(&value.len())
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(())
    } else {
        Err(IdentityError(format!(
            "{name} is not an exact lowercase hex identity"
        )))
    }
}

impl ControlledAttemptKey {
    /// Shape check only. Consumers must compare the full value against the
    /// actual owner's key obtained on an independently trusted route.
    pub fn validate(&self) -> Result<(), IdentityError> {
        self.identity.validate()?;
        for (value, name) in [
            (&self.root_id, "Campaign root"),
            (&self.approval_id, "approval"),
        ] {
            if value.trim().is_empty() {
                return Err(IdentityError(format!("{name} is empty")));
            }
        }
        for (value, name) in [
            (self.revision.as_str(), "Campaign revision"),
            (&self.objective_sha256, "objective"),
            (&self.approval_sha256, "approval digest"),
            (&self.attempt_id, "attempt"),
            (&self.operation_id, "operation"),
            (&self.server_job_sha256, "Server job"),
            (&self.host_selection_sha256, "Host selection"),
            (&self.task_sha256, "opaque task"),
        ] {
            require_hex(value, &[64], name)?;
        }
        for (value, name) in [
            (&self.baseline.accepted_commit, "accepted commit"),
            (&self.baseline.accepted_tree, "accepted tree"),
            (&self.baseline.inter_slice_commit, "inter-slice commit"),
        ] {
            require_hex(value, &[40, 64], name)?;
        }
        if self.baseline.inter_slice_commit != self.baseline.accepted_commit
            || self.task_byte_bound == 0
            || self.task_byte_bound > 9_007_199_254_740_991
            || !(1..=9_007_199_254_740_991).contains(&self.expires_at_unix_ms)
        {
            return Err(IdentityError(
                "invalid admitted baseline, task or time bound".into(),
            ));
        }
        Ok(())
    }
}
