//! Repositories for instances, their installation head and settings.

use rusqlite::{Row, params};

use crate::Database;
use crate::DbError;
use crate::model::{
    InstallationState, InstanceInstallationRecord, InstanceRecord, InstanceSettingRecord,
    InstanceState,
};
use crate::repo::{query_all, query_optional, row};

const SELECT_INSTANCE_BY_ID: &str = "SELECT id, name, game_version, game_channel, loader_id, loader_version, state, generation, created_at, updated_at, last_played_at FROM instances WHERE id = ?1";

const SELECT_ALL_INSTANCES: &str = "SELECT id, name, game_version, game_channel, loader_id, loader_version, state, generation, created_at, updated_at, last_played_at FROM instances ORDER BY name, id";

const SELECT_INSTANCES_BY_STATE: &str = "SELECT id, name, game_version, game_channel, loader_id, loader_version, state, generation, created_at, updated_at, last_played_at FROM instances WHERE state = ?1 ORDER BY name, id";

impl Database {
    /// Repository for instance index rows.
    pub fn instances(&self) -> Instances<'_> {
        Instances::new(self)
    }

    /// Repository for the per-instance installation head.
    pub fn instance_installations(&self) -> InstanceInstallations<'_> {
        InstanceInstallations::new(self)
    }

    /// Repository for per-instance settings.
    pub fn instance_settings(&self) -> InstanceSettings<'_> {
        InstanceSettings::new(self)
    }
}

/// CRUD for `instances`.
pub struct Instances<'a> {
    db: &'a Database,
}

impl<'a> Instances<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a new instance row.
    pub async fn insert(&self, record: &InstanceRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO instances (id, name, game_version, game_channel, loader_id, loader_version, state, generation, created_at, updated_at, last_played_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        record.id,
                        record.name,
                        record.game_version,
                        record.game_channel,
                        record.loader_id,
                        record.loader_version,
                        record.state.as_str(),
                        record.generation,
                        record.created_at,
                        record.updated_at,
                        record.last_played_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or replaces an instance row, keeping `created_at` from the first write.
    pub async fn upsert(&self, record: &InstanceRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO instances (id, name, game_version, game_channel, loader_id, loader_version, state, generation, created_at, updated_at, last_played_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT (id) DO UPDATE SET
                        name = excluded.name,
                        game_version = excluded.game_version,
                        game_channel = excluded.game_channel,
                        loader_id = excluded.loader_id,
                        loader_version = excluded.loader_version,
                        state = excluded.state,
                        generation = excluded.generation,
                        updated_at = excluded.updated_at,
                        last_played_at = excluded.last_played_at",
                    params![
                        record.id,
                        record.name,
                        record.game_version,
                        record.game_channel,
                        record.loader_id,
                        record.loader_version,
                        record.state.as_str(),
                        record.generation,
                        record.created_at,
                        record.updated_at,
                        record.last_played_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches one instance by id.
    pub async fn get(&self, id: &str) -> Result<Option<InstanceRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(conn, SELECT_INSTANCE_BY_ID, params![id], map_instance)
            })
            .await
    }

    /// Lists every instance, ordered by name.
    pub async fn list(&self) -> Result<Vec<InstanceRecord>, DbError> {
        self.db
            .call(|conn| query_all(conn, SELECT_ALL_INSTANCES, params![], map_instance))
            .await
    }

    /// Lists instances in one lifecycle state.
    pub async fn list_by_state(
        &self,
        state: InstanceState,
    ) -> Result<Vec<InstanceRecord>, DbError> {
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    SELECT_INSTANCES_BY_STATE,
                    params![state.as_str()],
                    map_instance,
                )
            })
            .await
    }

    /// Updates the lifecycle state and the `updated_at` stamp.
    pub async fn set_state(
        &self,
        id: &str,
        state: InstanceState,
        now: i64,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE instances SET state = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, state.as_str(), now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Updates the generation the manifest points at.
    pub async fn set_generation(
        &self,
        id: &str,
        generation: i64,
        now: i64,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE instances SET generation = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, generation, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Records a launch timestamp.
    pub async fn touch_last_played(&self, id: &str, now: i64) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE instances SET last_played_at = ?2, updated_at = ?2 WHERE id = ?1",
                    params![id, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes an instance. Settings, installation head and journal rows cascade.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute("DELETE FROM instances WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    /// Number of instances.
    pub async fn count(&self) -> Result<i64, DbError> {
        self.db
            .call(|conn| {
                let count =
                    conn.query_row("SELECT COUNT(*) FROM instances", [], |row| row.get(0))?;
                Ok(count)
            })
            .await
    }
}

fn map_instance(row: &Row<'_>) -> Result<InstanceRecord, DbError> {
    Ok(InstanceRecord {
        id: row::text(row, 0)?,
        name: row::text(row, 1)?,
        game_version: row::text(row, 2)?,
        game_channel: row::text(row, 3)?,
        loader_id: row::opt_text(row, 4)?,
        loader_version: row::opt_text(row, 5)?,
        state: row::value(row, 6)?,
        generation: row::int(row, 7)?,
        created_at: row::int(row, 8)?,
        updated_at: row::int(row, 9)?,
        last_played_at: row::opt_int(row, 10)?,
    })
}

/// CRUD for `instance_installations`.
pub struct InstanceInstallations<'a> {
    db: &'a Database,
}

impl<'a> InstanceInstallations<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts the head row for an instance.
    pub async fn insert(&self, record: &InstanceInstallationRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO instance_installations (instance_id, installation_id, generation, status, updated_at, committed_at, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        record.instance_id,
                        record.installation_id,
                        record.generation,
                        record.status.as_str(),
                        record.updated_at,
                        record.committed_at,
                        record.error,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or updates the head row.
    pub async fn upsert(&self, record: &InstanceInstallationRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO instance_installations (instance_id, installation_id, generation, status, updated_at, committed_at, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT (instance_id) DO UPDATE SET
                        installation_id = excluded.installation_id,
                        generation = excluded.generation,
                        status = excluded.status,
                        updated_at = excluded.updated_at,
                        committed_at = excluded.committed_at,
                        error = excluded.error",
                    params![
                        record.instance_id,
                        record.installation_id,
                        record.generation,
                        record.status.as_str(),
                        record.updated_at,
                        record.committed_at,
                        record.error,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches the head row.
    pub async fn get(
        &self,
        instance_id: &str,
    ) -> Result<Option<InstanceInstallationRecord>, DbError> {
        let instance_id = instance_id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT instance_id, installation_id, generation, status, updated_at, committed_at, error FROM instance_installations WHERE instance_id = ?1",
                    params![instance_id],
                    map_head,
                )
            })
            .await
    }

    /// Moves the head to a new status; committing also stamps `committed_at`.
    pub async fn set_status(
        &self,
        instance_id: &str,
        status: InstallationState,
        now: i64,
        error: Option<&str>,
    ) -> Result<bool, DbError> {
        let instance_id = instance_id.to_owned();
        let error = error.map(str::to_owned);
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE instance_installations SET status = ?2, updated_at = ?3, error = ?4, committed_at = CASE WHEN ?2 = 'committed' THEN ?3 ELSE committed_at END WHERE instance_id = ?1",
                    params![instance_id, status.as_str(), now, error],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Lists heads that are not committed/rolled back, for crash recovery.
    pub async fn list_active(&self) -> Result<Vec<InstanceInstallationRecord>, DbError> {
        self.db
            .call(|conn| {
                query_all(
                    conn,
                    "SELECT instance_id, installation_id, generation, status, updated_at, committed_at, error FROM instance_installations WHERE status IN ('running', 'paused', 'failed') ORDER BY updated_at",
                    [],
                    map_head,
                )
            })
            .await
    }

    /// Deletes the head row of an instance. Deleting the instance cascades anyway.
    pub async fn delete(&self, instance_id: &str) -> Result<bool, DbError> {
        let instance_id = instance_id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM instance_installations WHERE instance_id = ?1",
                    params![instance_id],
                )?;
                Ok(changed > 0)
            })
            .await
    }
}

fn map_head(row: &Row<'_>) -> Result<InstanceInstallationRecord, DbError> {
    Ok(InstanceInstallationRecord {
        instance_id: row::text(row, 0)?,
        installation_id: row::opt_text(row, 1)?,
        generation: row::int(row, 2)?,
        status: row::value(row, 3)?,
        updated_at: row::int(row, 4)?,
        committed_at: row::opt_int(row, 5)?,
        error: row::opt_text(row, 6)?,
    })
}

/// CRUD for `instance_settings`.
pub struct InstanceSettings<'a> {
    db: &'a Database,
}

impl<'a> InstanceSettings<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Writes a setting, replacing any previous value.
    pub async fn put(
        &self,
        instance_id: &str,
        key: &str,
        value_json: &str,
        now: i64,
    ) -> Result<(), DbError> {
        let instance_id = instance_id.to_owned();
        let key = key.to_owned();
        let value_json = value_json.to_owned();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO instance_settings (instance_id, key, value_json, updated_at) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (instance_id, key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                    params![instance_id, key, value_json, now],
                )?;
                Ok(())
            })
            .await
    }

    /// Reads one setting.
    pub async fn get(&self, instance_id: &str, key: &str) -> Result<Option<String>, DbError> {
        let instance_id = instance_id.to_owned();
        let key = key.to_owned();
        self.db
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT value_json FROM instance_settings WHERE instance_id = ?1 AND key = ?2",
                )?;
                let mut rows = stmt.query(params![instance_id, key])?;
                match rows.next()? {
                    Some(row) => Ok(Some(row::text(row, 0)?)),
                    None => Ok(None),
                }
            })
            .await
    }

    /// Lists every setting of an instance, ordered by key.
    pub async fn list(&self, instance_id: &str) -> Result<Vec<InstanceSettingRecord>, DbError> {
        let instance_id = instance_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT instance_id, key, value_json, updated_at FROM instance_settings WHERE instance_id = ?1 ORDER BY key",
                    params![instance_id],
                    |row| {
                        Ok(InstanceSettingRecord {
                            instance_id: row::text(row, 0)?,
                            key: row::text(row, 1)?,
                            value_json: row::text(row, 2)?,
                            updated_at: row::int(row, 3)?,
                        })
                    },
                )
            })
            .await
    }

    /// Deletes one setting.
    pub async fn delete(&self, instance_id: &str, key: &str) -> Result<bool, DbError> {
        let instance_id = instance_id.to_owned();
        let key = key.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM instance_settings WHERE instance_id = ?1 AND key = ?2",
                    params![instance_id, key],
                )?;
                Ok(changed > 0)
            })
            .await
    }
}
