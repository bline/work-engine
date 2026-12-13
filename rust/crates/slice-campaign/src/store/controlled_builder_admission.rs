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
    AttemptHistory, CommitOutcome, ControlledAttemptKey, Stage, Step,
};
use crate::contract::{CampaignIdentity, Snapshot};
use crate::{CampaignError, Result};

const TERMINAL_TABLE: &str = "controlled_builder_terminal_v1";
const SUCCESSOR_TABLE: &str = "controlled_builder_successor_v1";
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
    CREATE TABLE IF NOT EXISTS controlled_builder_execution_v1 (
        attempt_id TEXT NOT NULL REFERENCES controlled_builder_commit_v1(attempt_id),
        stage INTEGER NOT NULL CHECK(stage BETWEEN 1 AND 6),
        previous_sha256 TEXT NOT NULL,
        witness_sha256 TEXT NOT NULL,
        sha256 TEXT NOT NULL,
        PRIMARY KEY (attempt_id,stage)
    ) STRICT;
    CREATE TABLE IF NOT EXISTS controlled_builder_successor_v1 (
        attempt_id TEXT PRIMARY KEY REFERENCES controlled_builder_commit_v1(attempt_id),
        held_sha256 TEXT NOT NULL,
        intent_sha256 TEXT NOT NULL,
        sha256 TEXT NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS controlled_builder_terminal_v1 (
        attempt_id TEXT PRIMARY KEY REFERENCES controlled_builder_commit_v1(attempt_id),
        key_json TEXT NOT NULL,
        previous_sha256 TEXT NOT NULL,
        witness_sha256 TEXT NOT NULL,
        sha256 TEXT NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS controlled_builder_export_v1 (
        attempt_id TEXT PRIMARY KEY REFERENCES controlled_builder_commit_v1(attempt_id),
        key_digest TEXT NOT NULL,
        gate_a_sha256 TEXT NOT NULL,
        commit_oid TEXT NOT NULL,
        tree_oid TEXT NOT NULL,
        patch_sha256 TEXT NOT NULL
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
    retired: BTreeSet<String>,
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
        if view.committed.len() != view.retired.len() {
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

fn require_exact_commit(conn: &Connection, key: &ControlledAttemptKey, digest: &str) -> Result<()> {
    let exact: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM controlled_builder_commit_v1
         WHERE approval_id=?1 AND approval_sha256=?2 AND attempt_id=?3 AND operation_id=?4
           AND root_id=?5 AND identity_key=?6 AND revision=?7 AND key_digest=?8)",
            params![
                key.approval_id,
                key.approval_sha256,
                key.attempt_id,
                key.operation_id,
                key.root_id,
                key.identity.key(),
                key.revision.as_str(),
                digest
            ],
            |row| row.get(0),
        )
        .map_err(store_error)?;
    if !exact {
        return Err(refused("exact controlled Builder commitment is absent"));
    }
    Ok(())
}

fn has_successor_mark(conn: &Connection, attempt_id: &str) -> Result<bool> {
    if !table_exists(conn, SUCCESSOR_TABLE)? {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM controlled_builder_successor_v1 WHERE attempt_id=?1)",
        [attempt_id],
        |row| row.get(0),
    )
    .map_err(store_error)
}

fn execution_chain(
    conn: &Connection,
    key: &ControlledAttemptKey,
    digest: &str,
) -> Result<Vec<Step>> {
    require_exact_commit(conn, key, digest)?;
    let mut query = conn.prepare(
        "SELECT stage,previous_sha256,witness_sha256,sha256 FROM controlled_builder_execution_v1
         WHERE attempt_id=?1 ORDER BY stage LIMIT 7",
    ).map_err(store_error)?;
    let mut stages: Vec<Step> = Vec::new();
    let mut rows = query.query([&key.attempt_id]).map_err(store_error)?;
    while let Some(row) = rows.next().map_err(store_error)? {
        let ordinal: i64 = row.get(0).map_err(store_error)?;
        let previous: String = row.get(1).map_err(store_error)?;
        let witness: String = row.get(2).map_err(store_error)?;
        let stored: String = row.get(3).map_err(store_error)?;
        let stage = Stage::from_number(ordinal)
            .filter(|_| ordinal == stages.len() as i64 + 1)
            .ok_or_else(|| {
                CampaignError::Integrity("controlled Builder phase sequence differs".into())
            })?;
        if previous != stages.last().map_or(digest, |step| &step.sha256)
            || (stage == Stage::Spent && witness != key.host_selection_sha256)
        {
            return Err(CampaignError::Integrity(
                "controlled Builder phase subject differs".into(),
            ));
        }
        let step = Step::new(digest, stage, &previous, &witness)?;
        if step.sha256 != stored {
            return Err(CampaignError::Integrity(
                "controlled Builder phase digest differs".into(),
            ));
        }
        stages.push(step);
    }
    if table_exists(conn, TERMINAL_TABLE)? {
        let terminal = conn
            .query_row(
                "SELECT key_json,previous_sha256,witness_sha256,sha256
             FROM controlled_builder_terminal_v1 WHERE attempt_id=?1",
                [&key.attempt_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(store_error)?;
        if let Some((raw_key, previous, witness, stored)) = terminal {
            let step = Step::new(digest, Stage::Retired, &previous, &witness)?;
            if !stages
                .last()
                .is_some_and(|s| s.stage == Stage::Held && s.sha256 == previous)
                || stored != step.sha256
                || decode_key(&raw_key)? != *key
                || has_successor_mark(conn, &key.attempt_id)?
            {
                return Err(refused("controlled Builder terminal chain differs"));
            }
            stages.push(step);
        }
    }
    Ok(stages)
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
    .map_err(store_error)
}

fn decode_key(raw: &str) -> Result<ControlledAttemptKey> {
    let key: ControlledAttemptKey =
        serde_json::from_str(raw).map_err(|_| refused("stored terminal attempt key malformed"))?;
    key.validate()?;
    Ok(key)
}

fn retired_approvals(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut retired = BTreeSet::new();
    if !table_exists(conn, TERMINAL_TABLE)? {
        return Ok(retired);
    }
    let mut query = conn
        .prepare("SELECT attempt_id,key_json FROM controlled_builder_terminal_v1")
        .map_err(store_error)?;
    let mut rows = query.query([]).map_err(store_error)?;
    while let Some(row) = rows.next().map_err(store_error)? {
        let attempt: String = row.get(0).map_err(store_error)?;
        let raw: String = row.get(1).map_err(store_error)?;
        let key = decode_key(&raw)?;
        let digest = crate::application::controlled_builder_admission::attempt_digest(&key)?;
        if key.attempt_id != attempt
            || !execution_chain(conn, &key, &digest)?
                .last()
                .is_some_and(|s| s.stage == Stage::Retired)
            || !retired.insert(key.approval_id)
        {
            return Err(refused(
                "stored terminal evidence does not retire an exact commit",
            ));
        }
    }
    Ok(retired)
}

fn any_unretired(conn: &Connection) -> Result<bool> {
    let retired = retired_approvals(conn)?;
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM controlled_builder_commit_v1",
            [],
            |row| row.get(0),
        )
        .map_err(store_error)?;
    Ok(count != retired.len() as i64)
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
            retired: BTreeSet::new(),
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
            view.retired = retired_approvals(&self.conn)?;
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
        if any_unretired(&tx)? {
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
            .and_then(|()| require_exact_commit(&self.conn, key, key_digest));
        match readback {
            Ok(()) => Ok(CommitOutcome::Confirmed),
            Err(error) => Ok(CommitOutcome::Unknown(error.to_string())),
        }
    }

    #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
    pub(crate) fn check_direct_runc_current(
        &self,
        key: &ControlledAttemptKey,
        digest: &str,
        now: i64,
    ) -> Result<()> {
        self.verify_binding()?;
        require_exact_commit(&self.conn, key, digest)?;
        require_current_implementing(&self.conn, key)?;
        if now >= key.expires_at_unix_ms || revoked(&self.conn, &key.approval_id)? {
            return Err(refused("direct runc effect approval expired or revoked"));
        }
        Ok(())
    }

    /// The dedicated retained direct-runc Campaign must have no admission,
    /// revocation, or dependent rows, even if a projection would omit them.
    #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
    pub(crate) fn require_empty_controlled_builder_history(&self) -> Result<()> {
        self.verify_binding()?;
        for table in [
            "controlled_builder_commit_v1",
            "controlled_builder_revocation_v1",
            "controlled_builder_execution_v1",
            "controlled_builder_successor_v1",
            "controlled_builder_terminal_v1",
            "controlled_builder_export_v1",
        ] {
            if table_exists(&self.conn, table)?
                && self
                    .conn
                    .query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table})"), [], |r| {
                        r.get::<_, bool>(0)
                    })
                    .map_err(store_error)?
            {
                return Err(refused(
                    "retained successor requires pristine controlled history",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn controlled_builder_steps(
        &self,
        key: &ControlledAttemptKey,
        key_digest: &str,
    ) -> Result<Vec<Step>> {
        self.verify_binding()?;
        execution_chain(&self.conn, key, key_digest)
    }

    pub(crate) fn read_controlled_export(
        &self,
        key: &ControlledAttemptKey,
        key_digest: &str,
    ) -> Result<Option<[String; 4]>> {
        self.verify_binding()?;
        require_exact_commit(&self.conn, key, key_digest)?;
        if !table_exists(&self.conn, "controlled_builder_export_v1")? {
            return Ok(None);
        }
        let row = self
            .conn
            .query_row(
                "SELECT key_digest,gate_a_sha256,commit_oid,tree_oid,patch_sha256
             FROM controlled_builder_export_v1 WHERE attempt_id=?1",
                [&key.attempt_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?],
                    ))
                },
            )
            .optional()
            .map_err(store_error)?;
        match row {
            Some((stored, fields)) if stored == key_digest => Ok(Some(fields)),
            Some(_) => Err(refused("controlled export attempt key differs")),
            None => Ok(None),
        }
    }

    pub(crate) fn persist_controlled_export(
        &mut self,
        key: &ControlledAttemptKey,
        key_digest: &str,
        export: &crate::subject_binding::CheckedControlledExport,
        acknowledge: bool,
    ) -> Result<()> {
        if export.attempt() != key || self.read_controlled_export(key, key_digest)?.is_some() {
            return Err(refused("controlled export crossed or already selected"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_error)?;
        if !execution_chain(&tx, key, key_digest)?
            .iter()
            .any(|step| step.stage == Stage::Held)
        {
            return Err(refused("controlled export lacks the exact Held execution"));
        }
        tx.execute_batch(SCHEMA).map_err(store_error)?;
        tx.execute(
            "INSERT INTO controlled_builder_export_v1
             (attempt_id,key_digest,gate_a_sha256,commit_oid,tree_oid,patch_sha256)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                key.attempt_id,
                key_digest,
                export.gate_a_digest(),
                export.commit(),
                export.tree(),
                export.task_patch_digest()
            ],
        )
        .map_err(store_error)?;
        tx.commit().map_err(store_error)?;
        if !acknowledge {
            return Err(refused(
                "controlled export acknowledgment lost; reconcile only",
            ));
        }
        let expected = [
            export.gate_a_digest().into(),
            export.commit().into(),
            export.tree().into(),
            export.task_patch_digest().into(),
        ];
        if self.read_controlled_export(key, key_digest)? != Some(expected) {
            return Err(refused("controlled export readback differs"));
        }
        Ok(())
    }

    pub(crate) fn controlled_builder_has_successor(
        &self,
        key: &ControlledAttemptKey,
        key_digest: &str,
    ) -> Result<bool> {
        self.verify_binding()?;
        require_exact_commit(&self.conn, key, key_digest)?;
        has_successor_mark(&self.conn, &key.attempt_id)
    }

    pub(crate) fn arm_controlled_builder_successor(
        &mut self,
        key: &ControlledAttemptKey,
        key_digest: &str,
        held: &str,
        intent: &str,
        mark: &str,
        acknowledge: bool,
    ) -> Result<()> {
        self.verify_binding()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_error)?;
        if !execution_chain(&tx, key, key_digest)?
            .last()
            .is_some_and(|step| step.stage == Stage::Held && step.sha256 == held)
            || has_successor_mark(&tx, &key.attempt_id)?
        {
            return Err(refused(
                "controlled successor is already armed or not at Held",
            ));
        }
        tx.execute_batch(SCHEMA).map_err(store_error)?;
        tx.execute(
            "INSERT INTO controlled_builder_successor_v1(attempt_id,held_sha256,intent_sha256,sha256)
             VALUES (?1,?2,?3,?4)",
            params![key.attempt_id, held, intent, mark],
        )
        .map_err(store_error)?;
        tx.commit().map_err(store_error)?;
        if !acknowledge {
            return Err(refused("controlled successor mark acknowledgment lost"));
        }
        self.verify_binding()?;
        let exact: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM controlled_builder_successor_v1
             WHERE attempt_id=?1 AND held_sha256=?2 AND intent_sha256=?3 AND sha256=?4)",
                params![key.attempt_id, held, intent, mark],
                |row| row.get(0),
            )
            .map_err(store_error)?;
        if !exact {
            return Err(refused("controlled successor mark readback differs"));
        }
        Ok(())
    }

    pub(crate) fn confirm_controlled_builder_step(
        &mut self,
        key: &ControlledAttemptKey,
        key_digest: &str,
        expected: Stage,
        step: &Step,
        acknowledge: bool,
    ) -> Result<()> {
        let result =
            self.append_controlled_builder_step(key, key_digest, expected, step, acknowledge);
        match (&result, &mut self.controlled_builder) {
            (Ok(()), OwnerView::Known(view)) if step.stage == Stage::Retired => {
                view.retired.insert(key.approval_id.clone());
            }
            (Err(_), view) => view.invalidate("controlled Builder phase not confirmed"),
            _ => {}
        }
        result
    }

    fn append_controlled_builder_step(
        &mut self,
        key: &ControlledAttemptKey,
        key_digest: &str,
        expected: Stage,
        step: &Step,
        acknowledge: bool,
    ) -> Result<()> {
        if !matches!(&self.controlled_builder, OwnerView::Known(view)
            if !view.retired.contains(&key.approval_id)
                && view.committed.get(&key.approval_id).is_some_and(|(_, _, digest)| digest == key_digest))
            || step.stage.number() != expected.number() + 1
        {
            return Err(refused("controlled Builder phase owner is unconfirmed"));
        }
        self.verify_binding()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_error)?;
        let chain = execution_chain(&tx, key, key_digest)?;
        let previous = chain.last().map_or((Stage::Committed, key_digest), |s| {
            (s.stage, s.sha256.as_str())
        });
        if previous != (expected, step.previous_sha256.as_str()) {
            return Err(refused("controlled Builder phase predecessor differs"));
        }
        if step.stage == Stage::Retired {
            if has_successor_mark(&tx, &key.attempt_id)? {
                return Err(refused(
                    "original retirement cannot discharge an armed successor",
                ));
            }
            // Distinct table keeps the existing 1..6 schema and witnesses intact.
            let raw =
                serde_json::to_string(key).map_err(|_| refused("terminal attempt encoding"))?;
            tx.execute(
                "INSERT INTO controlled_builder_terminal_v1(attempt_id,key_json,previous_sha256,witness_sha256,sha256)
                 VALUES (?1,?2,?3,?4,?5)",
                params![key.attempt_id, raw, step.previous_sha256, step.witness_sha256, step.sha256],
            ).map_err(store_error)?;
        } else {
            tx.execute(
                "INSERT INTO controlled_builder_execution_v1(attempt_id,stage,previous_sha256,witness_sha256,sha256)
                 VALUES (?1,?2,?3,?4,?5)",
                params![key.attempt_id, step.stage.number(), step.previous_sha256, step.witness_sha256, step.sha256],
            ).map_err(store_error)?;
        }
        tx.commit().map_err(store_error)?;
        if !acknowledge {
            return Err(refused("controlled Builder phase acknowledgement lost"));
        }
        if self.controlled_builder_steps(key, key_digest)?.last() != Some(step) {
            return Err(refused("controlled Builder phase readback differs"));
        }
        Ok(())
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
