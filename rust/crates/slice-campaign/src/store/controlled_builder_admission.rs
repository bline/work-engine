//! Durable one-shot rows for A11 controlled Builder admission. Every check and
//! write runs in one `BEGIN IMMEDIATE` transaction on the current owner opening.
//! A refusal rolls the transaction back, so it commits no schema or row; SQLite
//! may still touch its shared-memory sidecar while reading (#6495/#6511), which
//! makes owner-side refusals logically, not physically, write-free.
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::Store;
use crate::application::controlled_builder_admission::{
    AttemptHistory, CommitOutcome, ControlledAttemptKey,
};
use crate::{CampaignError, Result};

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS controlled_builder_commit_v1 (
        approval_id TEXT PRIMARY KEY,
        approval_sha256 TEXT NOT NULL,
        attempt_id TEXT NOT NULL UNIQUE,
        operation_id TEXT NOT NULL UNIQUE,
        root_id TEXT NOT NULL,
        identity_key TEXT NOT NULL,
        revision TEXT NOT NULL,
        key_digest TEXT NOT NULL,
        committed_at_unix_ms INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS controlled_builder_revocation_v1 (
        approval_id TEXT PRIMARY KEY,
        approval_sha256 TEXT NOT NULL,
        revoked_at_unix_ms INTEGER NOT NULL
    ) STRICT;
";

fn store_error(error: rusqlite::Error) -> CampaignError {
    CampaignError::Integrity(format!(
        "controlled Builder admission store not confirmed: {error}"
    ))
}

fn refused(reason: &str) -> CampaignError {
    CampaignError::Conflict(format!("controlled Builder admission: {reason}"))
}

fn tables_present(conn: &Connection) -> Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN
         ('controlled_builder_commit_v1','controlled_builder_revocation_v1')",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count == 2)
    .map_err(store_error)
}

/// Committed row for an approval: (approval digest, revision at admission, key digest).
pub(crate) type CommittedRow = (String, String, String);

fn committed_row(conn: &Connection, approval_id: &str) -> Result<Option<CommittedRow>> {
    conn.query_row(
        "SELECT approval_sha256,revision,key_digest FROM controlled_builder_commit_v1 WHERE approval_id=?1",
        [approval_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
    .map_err(store_error)
}

fn revoked(conn: &Connection, approval_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM controlled_builder_revocation_v1 WHERE approval_id=?1)",
        [approval_id],
        |row| row.get(0),
    )
    .map_err(store_error)
}

fn require_current_implementing(conn: &Connection, key: &ControlledAttemptKey) -> Result<()> {
    let state: Option<String> = conn
        .query_row(
            "SELECT state_json FROM campaign_state WHERE identity_key=?1 AND revision=?2",
            params![key.identity.key(), key.revision.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(store_error)?;
    let phase = state
        .as_deref()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        .and_then(|value| value["phase"].as_str().map(str::to_owned));
    if phase.as_deref() != Some("implementing") {
        return Err(refused(
            "campaign head is not the expected current implementing revision",
        ));
    }
    Ok(())
}

impl Store {
    /// Commit exactly one attempt for `key.approval_id` if, inside the same
    /// immediate transaction, the head is current, the approval is unexpired,
    /// unrevoked and unconsumed. Only a confirmed exact readback returns
    /// [`CommitOutcome::Confirmed`].
    pub(crate) fn commit_controlled_builder(
        &mut self,
        key: &ControlledAttemptKey,
        key_digest: &str,
        now_unix_ms: i64,
        acknowledge: bool,
    ) -> Result<CommitOutcome> {
        self.verify_binding()?;
        if key.root_id != self.root_id {
            return Err(refused("campaign root differs"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_error)?;
        tx.execute_batch(SCHEMA).map_err(store_error)?;
        require_current_implementing(&tx, key)?;
        if now_unix_ms >= key.expires_at_unix_ms {
            return Err(refused("approval expired"));
        }
        if revoked(&tx, &key.approval_id)? {
            return Err(refused("approval revoked"));
        }
        if committed_row(&tx, &key.approval_id)?.is_some() {
            return Err(refused(
                "approval already committed; reconcile the existing attempt",
            ));
        }
        tx.execute(
            "INSERT INTO controlled_builder_commit_v1(approval_id,approval_sha256,attempt_id,operation_id,
             root_id,identity_key,revision,key_digest,committed_at_unix_ms) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                key.approval_id,
                key.approval_sha256,
                key.attempt_id,
                key.operation_id,
                key.root_id,
                key.identity.key(),
                key.revision.as_str(),
                key_digest,
                now_unix_ms
            ],
        )
        .map_err(store_error)?;
        if let Err(error) = tx.commit() {
            return Ok(CommitOutcome::Unknown(error.to_string()));
        }
        if !acknowledge {
            return Ok(CommitOutcome::Unknown("commit acknowledgment lost".into()));
        }
        let readback = self
            .verify_binding()
            .and_then(|()| committed_row(&self.conn, &key.approval_id));
        match readback {
            Ok(Some((approval, revision, digest)))
                if approval == key.approval_sha256
                    && revision == key.revision.as_str()
                    && digest == key_digest =>
            {
                Ok(CommitOutcome::Confirmed)
            }
            Ok(_) => Ok(CommitOutcome::Unknown(
                "committed attempt readback differs".into(),
            )),
            Err(error) => Ok(CommitOutcome::Unknown(error.to_string())),
        }
    }

    /// Record an owner revocation. A revocation after commit is recorded but
    /// does not undo the committed attempt; that attempt still needs an
    /// independent terminal or abort.
    pub(crate) fn revoke_controlled_builder(
        &mut self,
        approval_id: &str,
        approval_sha256: &str,
        now_unix_ms: i64,
    ) -> Result<()> {
        self.verify_binding()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_error)?;
        tx.execute_batch(SCHEMA).map_err(store_error)?;
        tx.execute(
            "INSERT INTO controlled_builder_revocation_v1(approval_id,approval_sha256,revoked_at_unix_ms)
             VALUES (?1,?2,?3) ON CONFLICT(approval_id) DO NOTHING",
            params![approval_id, approval_sha256, now_unix_ms],
        )
        .map_err(store_error)?;
        tx.commit().map_err(store_error)?;
        self.verify_binding()?;
        if !revoked(&self.conn, approval_id)? {
            return Err(refused("revocation readback differs"));
        }
        Ok(())
    }

    /// Read-only history for one approval; never a capability.
    pub(crate) fn controlled_builder_history(
        &self,
        approval_id: &str,
    ) -> Result<(bool, Option<CommittedRow>)> {
        self.verify_binding()?;
        if !tables_present(&self.conn)? {
            return Ok((false, None));
        }
        Ok((
            revoked(&self.conn, approval_id)?,
            committed_row(&self.conn, approval_id)?,
        ))
    }
}

/// Classify stored rows against the approval's rebuilt key.
pub(crate) fn classify(
    revoked: bool,
    committed: Option<CommittedRow>,
    rebuild: impl FnOnce(&str) -> Result<(ControlledAttemptKey, String)>,
) -> Result<AttemptHistory> {
    let Some((_, revision, stored_digest)) = committed else {
        return Ok(if revoked {
            AttemptHistory::Revoked
        } else {
            AttemptHistory::Absent
        });
    };
    let (key, digest) = rebuild(&revision)?;
    if digest != stored_digest {
        return Err(CampaignError::Integrity(
            "committed attempt differs from the owner approval".into(),
        ));
    }
    Ok(if revoked {
        AttemptHistory::CommittedThenRevoked(key)
    } else {
        AttemptHistory::Committed(key)
    })
}
