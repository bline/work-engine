//! Durable one-shot rows for A11 controlled Builder admission, and the
//! admission view held by the exclusive live writer.
//!
//! The view is a field of [`Store`]: it starts unhydrated when the writer
//! opens, is hydrated only by the authorized owner startup, and dies with the
//! writer and its lock. Every durable change that can alter an admission
//! decision passes through this writer and updates or invalidates the view:
//! [`Store::write`] (Campaign head), the commit and the revocation below. Any
//! ambiguous outcome, and any storage outcome that contradicts a positive
//! in-memory decision, makes the view uncertain for the rest of this writer's
//! lifetime, so no stale positive survives. Deterministic refusals are decided
//! from the view alone and never enter the store; only an admissible decision
//! reaches the `BEGIN IMMEDIATE` transaction, which re-checks the same facts.
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::Store;
use crate::application::controlled_builder_admission::{
    AttemptHistory, CommitOutcome, ControlledAttemptKey,
};
use crate::contract::{CampaignIdentity, Snapshot};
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

#[cfg(test)]
thread_local! {
    /// Report an applied Campaign write as unacknowledged.
    pub(crate) static LOSE_WRITE_ACKNOWLEDGMENT: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Test-only: whether [`Store::write`] must treat its commit as unacknowledged.
#[cfg(test)]
pub(super) fn lost_write_acknowledgment() -> std::result::Result<(), String> {
    if LOSE_WRITE_ACKNOWLEDGMENT.get() {
        return Err("campaign write acknowledgment lost".into());
    }
    Ok(())
}

/// Test-only: store operations entered on this thread since the last call.
#[cfg(test)]
pub(crate) fn take_binding_checks() -> usize {
    super::read_profile::take().binding_checks
}

fn store_error(error: rusqlite::Error) -> CampaignError {
    CampaignError::Integrity(format!(
        "controlled Builder admission store not confirmed: {error}"
    ))
}

fn refused(reason: &str) -> CampaignError {
    CampaignError::Conflict(format!("controlled Builder admission: {reason}"))
}

/// Committed row for an approval: (approval digest, revision at admission, key digest).
pub(crate) type CommittedRow = (String, String, String);

/// Current head of one Campaign identity as this writer last committed or hydrated it.
struct Head {
    revision: String,
    implementing: bool,
}

/// Admission facts known to the exclusive live writer.
pub(crate) struct KnownView {
    heads: BTreeMap<String, Head>,
    revoked: BTreeSet<String>,
    committed: BTreeMap<String, CommittedRow>,
}

/// The live writer's admission view. Only [`OwnerView::Known`] can admit.
#[derive(Default)]
pub(crate) enum OwnerView {
    /// Opened without the authorized admission startup.
    #[default]
    Unhydrated,
    Known(KnownView),
    /// An outcome this writer cannot settle; a new owner must hydrate.
    Uncertain(String),
}

impl OwnerView {
    /// Record a confirmed Campaign head commit from [`Store::write`].
    pub(super) fn observe_head(&mut self, state: &Snapshot) {
        if let Self::Known(view) = self {
            view.heads.insert(
                state.identity.key(),
                Head {
                    revision: state.revision.as_str().into(),
                    implementing: state.phase == "implementing",
                },
            );
        }
    }

    pub(super) fn invalidate(&mut self, reason: &str) {
        *self = Self::Uncertain(reason.into());
    }

    /// Decide admission for `key` at `now_unix_ms` from this view alone. This
    /// reads no file, SQL or sidecar, so a refusal leaves storage untouched.
    pub(crate) fn decide(&self, key: &ControlledAttemptKey, now_unix_ms: i64) -> Result<()> {
        let view = match self {
            Self::Known(view) => view,
            Self::Unhydrated => {
                return Err(refused(
                    "the live owner was not started for controlled Builder admission",
                ));
            }
            Self::Uncertain(reason) => {
                return Err(refused(&format!(
                    "owner state is uncertain ({reason}); reconcile with a newly started owner"
                )));
            }
        };
        match view.heads.get(&key.identity.key()) {
            Some(head) if head.revision == key.revision.as_str() && head.implementing => {}
            _ => {
                return Err(refused(
                    "campaign head is not the expected current implementing revision",
                ));
            }
        }
        if now_unix_ms >= key.expires_at_unix_ms {
            return Err(refused("approval expired"));
        }
        if view.revoked.contains(&key.approval_id) {
            return Err(refused("approval revoked"));
        }
        if view.committed.contains_key(&key.approval_id) {
            return Err(refused(
                "approval already committed; reconcile the existing attempt",
            ));
        }
        if !view.committed.is_empty() {
            return Err(refused(
                "an unretired controlled Builder attempt holds this campaign root",
            ));
        }
        Ok(())
    }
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

fn committed_row(conn: &Connection, approval_id: &str) -> Result<Option<CommittedRow>> {
    conn.query_row(
        "SELECT approval_sha256,revision,key_digest FROM controlled_builder_commit_v1 WHERE approval_id=?1",
        [approval_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
    .map_err(store_error)
}

fn any_committed(conn: &Connection) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM controlled_builder_commit_v1)",
        [],
        |row| row.get(0),
    )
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
    /// Authorized owner startup: load the durable admission facts into this
    /// writer's view. Grants nothing; admission still needs current pins.
    pub(crate) fn hydrate_controlled_builder(&mut self, identity: &CampaignIdentity) -> Result<()> {
        self.controlled_builder = OwnerView::Unhydrated;
        self.verify_binding()?;
        let mut heads = BTreeMap::new();
        if let Some(state) = self.read(identity)? {
            heads.insert(
                identity.key(),
                Head {
                    revision: state.revision.as_str().into(),
                    implementing: state.phase == "implementing",
                },
            );
        }
        let mut view = KnownView {
            heads,
            revoked: BTreeSet::new(),
            committed: BTreeMap::new(),
        };
        if tables_present(&self.conn)? {
            let mut statement = self
                .conn
                .prepare("SELECT approval_id FROM controlled_builder_revocation_v1")
                .map_err(store_error)?;
            for row in statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(store_error)?
            {
                view.revoked.insert(row.map_err(store_error)?);
            }
            let mut statement = self
                .conn
                .prepare(
                    "SELECT approval_id,approval_sha256,revision,key_digest FROM controlled_builder_commit_v1",
                )
                .map_err(store_error)?;
            for row in statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        (row.get(1)?, row.get(2)?, row.get(3)?),
                    ))
                })
                .map_err(store_error)?
            {
                let (approval_id, committed) = row.map_err(store_error)?;
                view.committed.insert(approval_id, committed);
            }
        }
        self.controlled_builder = OwnerView::Known(view);
        Ok(())
    }

    /// Commit exactly one attempt for `key.approval_id` after the live view
    /// admitted it at `now_unix_ms`. The same immediate transaction re-checks
    /// currentness, expiry, revocation, consumption and root exclusion. Only a
    /// confirmed exact readback returns [`CommitOutcome::Confirmed`]; every
    /// other outcome leaves the view uncertain.
    pub(crate) fn commit_controlled_builder(
        &mut self,
        key: &ControlledAttemptKey,
        key_digest: &str,
        now_unix_ms: i64,
        acknowledge: bool,
    ) -> Result<CommitOutcome> {
        let outcome = self.commit_controlled_builder_row(key, key_digest, now_unix_ms, acknowledge);
        match (&outcome, &mut self.controlled_builder) {
            (Ok(CommitOutcome::Confirmed), OwnerView::Known(view)) => {
                view.committed.insert(
                    key.approval_id.clone(),
                    (
                        key.approval_sha256.clone(),
                        key.revision.as_str().into(),
                        key_digest.into(),
                    ),
                );
            }
            (Ok(CommitOutcome::Unknown(_)), view) => {
                view.invalidate("controlled Builder commit outcome unknown")
            }
            (_, view) => view.invalidate("controlled Builder commit refused by storage"),
        }
        outcome
    }

    fn commit_controlled_builder_row(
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
        if any_committed(&tx)? {
            return Err(refused(
                "an unretired controlled Builder attempt holds this campaign root",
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
    /// does not undo the committed attempt or its root exclusion; that attempt
    /// still needs an independent terminal or abort. Any failure leaves the
    /// view uncertain.
    pub(crate) fn revoke_controlled_builder(
        &mut self,
        approval_id: &str,
        approval_sha256: &str,
        now_unix_ms: i64,
    ) -> Result<()> {
        let recorded =
            self.revoke_controlled_builder_row(approval_id, approval_sha256, now_unix_ms);
        match (&recorded, &mut self.controlled_builder) {
            (Ok(()), OwnerView::Known(view)) => {
                view.revoked.insert(approval_id.into());
            }
            (Ok(()), _) => {}
            (Err(_), view) => view.invalidate("controlled Builder revocation not confirmed"),
        }
        recorded
    }

    fn revoke_controlled_builder_row(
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

    /// Read-only durable history for one approval; never a capability and
    /// never a change to the live view.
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
