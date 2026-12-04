//! Repositories for the installation journal: attempts, steps and staging transactions.

use rusqlite::{Row, params};

use crate::Database;
use crate::DbError;
use crate::model::{
    InstallationRecord, InstallationState, InstallationStepRecord, InstallationStepState,
    InstallationTransactionRecord, InstallationTransactionState,
};
use crate::repo::{query_all, query_optional, row};

const SELECT_INSTALLATION_BY_ID: &str = "SELECT id, instance_id, kind, game_version, loader_id, loader_version, state, generation, plan_json, staging_path, created_at, updated_at, started_at, finished_at, error FROM installations WHERE id = ?1";

impl Database {
    /// Repository for installation attempts.
    pub fn installations(&self) -> Installations<'_> {
        Installations::new(self)
    }

    /// Repository for installation steps.
    pub fn installation_steps(&self) -> InstallationSteps<'_> {
        InstallationSteps::new(self)
    }

    /// Repository for staging transactions.
    pub fn installation_transactions(&self) -> InstallationTransactions<'_> {
        InstallationTransactions::new(self)
    }
}

/// CRUD and state machine for `installations`.
pub struct Installations<'a> {
    db: &'a Database,
}

impl<'a> Installations<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts an installation attempt.
    pub async fn insert(&self, record: &InstallationRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO installations (id, instance_id, kind, game_version, loader_id, loader_version, state, generation, plan_json, staging_path, created_at, updated_at, started_at, finished_at, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                    params![
                        record.id,
                        record.instance_id,
                        record.kind,
                        record.game_version,
                        record.loader_id,
                        record.loader_version,
                        record.state.as_str(),
                        record.generation,
                        record.plan_json,
                        record.staging_path,
                        record.created_at,
                        record.updated_at,
                        record.started_at,
                        record.finished_at,
                        record.error,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or updates an installation by id.
    pub async fn upsert(&self, record: &InstallationRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO installations (id, instance_id, kind, game_version, loader_id, loader_version, state, generation, plan_json, staging_path, created_at, updated_at, started_at, finished_at, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                     ON CONFLICT (id) DO UPDATE SET
                        instance_id = excluded.instance_id,
                        kind = excluded.kind,
                        game_version = excluded.game_version,
                        loader_id = excluded.loader_id,
                        loader_version = excluded.loader_version,
                        state = excluded.state,
                        generation = excluded.generation,
                        plan_json = excluded.plan_json,
                        staging_path = excluded.staging_path,
                        updated_at = excluded.updated_at,
                        started_at = excluded.started_at,
                        finished_at = excluded.finished_at,
                        error = excluded.error",
                    params![
                        record.id,
                        record.instance_id,
                        record.kind,
                        record.game_version,
                        record.loader_id,
                        record.loader_version,
                        record.state.as_str(),
                        record.generation,
                        record.plan_json,
                        record.staging_path,
                        record.created_at,
                        record.updated_at,
                        record.started_at,
                        record.finished_at,
                        record.error,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches one installation.
    pub async fn get(&self, id: &str) -> Result<Option<InstallationRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    SELECT_INSTALLATION_BY_ID,
                    params![id],
                    map_installation,
                )
            })
            .await
    }

    /// Lists an instance's attempts, oldest first.
    pub async fn list_by_instance(
        &self,
        instance_id: &str,
    ) -> Result<Vec<InstallationRecord>, DbError> {
        let instance_id = instance_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, instance_id, kind, game_version, loader_id, loader_version, state, generation, plan_json, staging_path, created_at, updated_at, started_at, finished_at, error FROM installations WHERE instance_id = ?1 ORDER BY created_at, id",
                    params![instance_id],
                    map_installation,
                )
            })
            .await
    }

    /// The newest attempt for an instance.
    pub async fn latest_for_instance(
        &self,
        instance_id: &str,
    ) -> Result<Option<InstallationRecord>, DbError> {
        let instance_id = instance_id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, instance_id, kind, game_version, loader_id, loader_version, state, generation, plan_json, staging_path, created_at, updated_at, started_at, finished_at, error FROM installations WHERE instance_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
                    params![instance_id],
                    map_installation,
                )
            })
            .await
    }

    /// Attempts that a restart should resume or roll back.
    pub async fn list_active(&self) -> Result<Vec<InstallationRecord>, DbError> {
        self.db
            .call(|conn| {
                query_all(
                    conn,
                    "SELECT id, instance_id, kind, game_version, loader_id, loader_version, state, generation, plan_json, staging_path, created_at, updated_at, started_at, finished_at, error FROM installations WHERE state IN ('running', 'paused') ORDER BY created_at",
                    [],
                    map_installation,
                )
            })
            .await
    }

    /// Moves an attempt to a new state and mirrors it onto the instance head in one transaction.
    pub async fn set_state(
        &self,
        id: &str,
        state: InstallationState,
        now: i64,
        error: Option<&str>,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        let error = error.map(str::to_owned);
        self.db
            .transaction(move |tx| {
                let changed = tx.execute(
                    "UPDATE installations
                     SET state = ?2,
                         updated_at = ?3,
                         error = ?4,
                         finished_at = CASE WHEN ?2 IN ('committed', 'rolled_back', 'failed', 'cancelled') THEN ?3 ELSE finished_at END
                     WHERE id = ?1",
                    params![id, state.as_str(), now, error],
                )?;
                tx.execute(
                    "UPDATE instance_installations
                     SET status = ?2,
                         updated_at = ?3,
                         error = ?4,
                         committed_at = CASE WHEN ?2 = 'committed' THEN ?3 ELSE committed_at END
                     WHERE instance_id = (SELECT instance_id FROM installations WHERE id = ?1)",
                    params![id, state.as_str(), now, error],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Stores the staging path once the transaction directory exists.
    pub async fn set_staging_path(
        &self,
        id: &str,
        staging_path: Option<&str>,
        now: i64,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        let staging_path = staging_path.map(str::to_owned);
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE installations SET staging_path = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, staging_path, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes an attempt. Steps and transactions cascade.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed =
                    conn.execute("DELETE FROM installations WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    /// Number of journal rows.
    pub async fn count(&self) -> Result<i64, DbError> {
        self.db
            .call(|conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM installations", [], |row| row.get(0))?)
            })
            .await
    }
}

fn map_installation(row: &Row<'_>) -> Result<InstallationRecord, DbError> {
    Ok(InstallationRecord {
        id: row::text(row, 0)?,
        instance_id: row::opt_text(row, 1)?,
        kind: row::text(row, 2)?,
        game_version: row::text(row, 3)?,
        loader_id: row::opt_text(row, 4)?,
        loader_version: row::opt_text(row, 5)?,
        state: row::value(row, 6)?,
        generation: row::int(row, 7)?,
        plan_json: row::opt_text(row, 8)?,
        staging_path: row::opt_text(row, 9)?,
        created_at: row::int(row, 10)?,
        updated_at: row::int(row, 11)?,
        started_at: row::opt_int(row, 12)?,
        finished_at: row::opt_int(row, 13)?,
        error: row::opt_text(row, 14)?,
    })
}

/// CRUD and resume queries for `installation_steps`.
pub struct InstallationSteps<'a> {
    db: &'a Database,
}

impl<'a> InstallationSteps<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts one step.
    pub async fn insert(&self, record: &InstallationStepRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db.call(move |conn| insert_step(conn, &record)).await
    }

    /// Inserts every step of a plan atomically. A duplicate ordinal aborts the whole batch.
    pub async fn insert_many(&self, records: &[InstallationStepRecord]) -> Result<(), DbError> {
        let records = records.to_vec();
        self.db
            .transaction(move |tx| {
                for record in &records {
                    insert_step(tx, record)?;
                }
                Ok(())
            })
            .await
    }

    /// Inserts or updates a step by `(installation_id, ordinal)`.
    pub async fn upsert(&self, record: &InstallationStepRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO installation_steps (id, installation_id, ordinal, kind, state, payload_json, attempts, created_at, started_at, finished_at, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT (installation_id, ordinal) DO UPDATE SET
                        kind = excluded.kind,
                        state = excluded.state,
                        payload_json = excluded.payload_json,
                        attempts = excluded.attempts,
                        started_at = excluded.started_at,
                        finished_at = excluded.finished_at,
                        error = excluded.error",
                    params![
                        record.id,
                        record.installation_id,
                        record.ordinal,
                        record.kind.as_str(),
                        record.state.as_str(),
                        record.payload_json,
                        record.attempts,
                        record.created_at,
                        record.started_at,
                        record.finished_at,
                        record.error,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Lists all steps of an installation in plan order.
    pub async fn list_for_installation(
        &self,
        installation_id: &str,
    ) -> Result<Vec<InstallationStepRecord>, DbError> {
        let installation_id = installation_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, installation_id, ordinal, kind, state, payload_json, attempts, created_at, started_at, finished_at, error FROM installation_steps WHERE installation_id = ?1 ORDER BY ordinal",
                    params![installation_id],
                    map_step,
                )
            })
            .await
    }

    /// The first pending step, or `None` when the plan is done.
    pub async fn next_pending(
        &self,
        installation_id: &str,
    ) -> Result<Option<InstallationStepRecord>, DbError> {
        let installation_id = installation_id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, installation_id, ordinal, kind, state, payload_json, attempts, created_at, started_at, finished_at, error FROM installation_steps WHERE installation_id = ?1 AND state = 'pending' ORDER BY ordinal LIMIT 1",
                    params![installation_id],
                    map_step,
                )
            })
            .await
    }

    /// Moves one step to a new state, bumping attempts when it starts.
    pub async fn set_state(
        &self,
        id: &str,
        state: InstallationStepState,
        now: i64,
        error: Option<&str>,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        let error = error.map(str::to_owned);
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE installation_steps
                     SET state = ?2,
                         error = ?3,
                         attempts = CASE WHEN ?2 = 'running' THEN attempts + 1 ELSE attempts END,
                         started_at = CASE WHEN ?2 = 'running' AND started_at IS NULL THEN ?4 ELSE started_at END,
                         finished_at = CASE WHEN ?2 IN ('completed', 'failed', 'skipped', 'cancelled') THEN ?4 ELSE finished_at END
                     WHERE id = ?1",
                    params![id, state.as_str(), error, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes one step. Deleting the installation cascades anyway.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed =
                    conn.execute("DELETE FROM installation_steps WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }
}

fn insert_step(
    conn: &rusqlite::Connection,
    record: &InstallationStepRecord,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO installation_steps (id, installation_id, ordinal, kind, state, payload_json, attempts, created_at, started_at, finished_at, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            record.id,
            record.installation_id,
            record.ordinal,
            record.kind.as_str(),
            record.state.as_str(),
            record.payload_json,
            record.attempts,
            record.created_at,
            record.started_at,
            record.finished_at,
            record.error,
        ],
    )?;
    Ok(())
}

fn map_step(row: &Row<'_>) -> Result<InstallationStepRecord, DbError> {
    Ok(InstallationStepRecord {
        id: row::text(row, 0)?,
        installation_id: row::text(row, 1)?,
        ordinal: row::int(row, 2)?,
        kind: row::value(row, 3)?,
        state: row::value(row, 4)?,
        payload_json: row::opt_text(row, 5)?,
        attempts: row::int(row, 6)?,
        created_at: row::int(row, 7)?,
        started_at: row::opt_int(row, 8)?,
        finished_at: row::opt_int(row, 9)?,
        error: row::opt_text(row, 10)?,
    })
}

/// CRUD for `installation_transactions`.
pub struct InstallationTransactions<'a> {
    db: &'a Database,
}

impl<'a> InstallationTransactions<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts the staging transaction for a generation.
    pub async fn insert(&self, record: &InstallationTransactionRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO installation_transactions (id, installation_id, generation, state, journal_path, created_at, finished_at, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        record.id,
                        record.installation_id,
                        record.generation,
                        record.state.as_str(),
                        record.journal_path,
                        record.created_at,
                        record.finished_at,
                        record.error,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches one transaction.
    pub async fn get(&self, id: &str) -> Result<Option<InstallationTransactionRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, installation_id, generation, state, journal_path, created_at, finished_at, error FROM installation_transactions WHERE id = ?1",
                    params![id],
                    map_transaction,
                )
            })
            .await
    }

    /// Transactions of one installation, oldest first.
    pub async fn list_for_installation(
        &self,
        installation_id: &str,
    ) -> Result<Vec<InstallationTransactionRecord>, DbError> {
        let installation_id = installation_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, installation_id, generation, state, journal_path, created_at, finished_at, error FROM installation_transactions WHERE installation_id = ?1 ORDER BY created_at, id",
                    params![installation_id],
                    map_transaction,
                )
            })
            .await
    }

    /// The open transaction of a generation, used by crash recovery.
    pub async fn latest_open(
        &self,
        installation_id: &str,
    ) -> Result<Option<InstallationTransactionRecord>, DbError> {
        let installation_id = installation_id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, installation_id, generation, state, journal_path, created_at, finished_at, error FROM installation_transactions WHERE installation_id = ?1 AND state = 'open' ORDER BY created_at DESC LIMIT 1",
                    params![installation_id],
                    map_transaction,
                )
            })
            .await
    }

    /// Moves a transaction to committed or rolled back.
    pub async fn set_state(
        &self,
        id: &str,
        state: InstallationTransactionState,
        now: i64,
        error: Option<&str>,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        let error = error.map(str::to_owned);
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE installation_transactions SET state = ?2, finished_at = ?3, error = ?4 WHERE id = ?1",
                    params![id, state.as_str(), now, error],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes one transaction record.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM installation_transactions WHERE id = ?1",
                    params![id],
                )?;
                Ok(changed > 0)
            })
            .await
    }
}

fn map_transaction(row: &Row<'_>) -> Result<InstallationTransactionRecord, DbError> {
    Ok(InstallationTransactionRecord {
        id: row::text(row, 0)?,
        installation_id: row::text(row, 1)?,
        generation: row::int(row, 2)?,
        state: row::value(row, 3)?,
        journal_path: row::opt_text(row, 4)?,
        created_at: row::int(row, 5)?,
        finished_at: row::opt_int(row, 6)?,
        error: row::opt_text(row, 7)?,
    })
}
