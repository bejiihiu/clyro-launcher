//! Repositories for the modpack aggregate: packs, releases, installs, sync state and remotes.

use rusqlite::{Row, params};

use crate::Database;
use crate::DbError;
use crate::model::{
    PackChannel, PackInstallMode, PackInstallRecord, PackInstallState, PackRecord,
    PackReleaseRecord, PackRepositoryRecord, PackSourceType, PackSyncStateRecord, SyncState,
};
use crate::repo::{query_all, query_optional, row};

impl Database {
    /// Repository for the local pack library.
    pub fn packs(&self) -> Packs<'_> {
        Packs::new(self)
    }

    /// Repository for pack releases.
    pub fn pack_releases(&self) -> PackReleases<'_> {
        PackReleases::new(self)
    }

    /// Repository for per-instance pack subscriptions.
    pub fn pack_installs(&self) -> PackInstalls<'_> {
        PackInstalls::new(self)
    }

    /// Repository for per-file sync state.
    pub fn pack_sync_states(&self) -> PackSyncStates<'_> {
        PackSyncStates::new(self)
    }

    /// Repository for pack remotes.
    pub fn pack_repositories(&self) -> PackRepositories<'_> {
        PackRepositories::new(self)
    }
}

/// CRUD for `packs`.
pub struct Packs<'a> {
    db: &'a Database,
}

impl<'a> Packs<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a pack.
    pub async fn insert(&self, record: &PackRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO packs (id, name, slug, description, source_type, source_url, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        record.id,
                        record.name,
                        record.slug,
                        record.description,
                        record.source_type.as_str(),
                        record.source_url,
                        record.created_at,
                        record.updated_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or updates a pack by id.
    pub async fn upsert(&self, record: &PackRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO packs (id, name, slug, description, source_type, source_url, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT (id) DO UPDATE SET
                        name = excluded.name,
                        slug = excluded.slug,
                        description = excluded.description,
                        source_type = excluded.source_type,
                        source_url = excluded.source_url,
                        updated_at = excluded.updated_at",
                    params![
                        record.id,
                        record.name,
                        record.slug,
                        record.description,
                        record.source_type.as_str(),
                        record.source_url,
                        record.created_at,
                        record.updated_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches one pack.
    pub async fn get(&self, id: &str) -> Result<Option<PackRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, name, slug, description, source_type, source_url, created_at, updated_at FROM packs WHERE id = ?1",
                    params![id],
                    map_pack,
                )
            })
            .await
    }

    /// Lists every pack, newest first.
    pub async fn list(&self) -> Result<Vec<PackRecord>, DbError> {
        self.db
            .call(|conn| {
                query_all(
                    conn,
                    "SELECT id, name, slug, description, source_type, source_url, created_at, updated_at FROM packs ORDER BY created_at DESC, id",
                    [],
                    map_pack,
                )
            })
            .await
    }

    /// Lists packs imported from one source family.
    pub async fn list_by_source(
        &self,
        source_type: PackSourceType,
    ) -> Result<Vec<PackRecord>, DbError> {
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, name, slug, description, source_type, source_url, created_at, updated_at FROM packs WHERE source_type = ?1 ORDER BY name, id",
                    params![source_type.as_str()],
                    map_pack,
                )
            })
            .await
    }

    /// Deletes a pack. Releases, installs and remotes cascade.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute("DELETE FROM packs WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    /// Number of packs in the library.
    pub async fn count(&self) -> Result<i64, DbError> {
        self.db
            .call(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM packs", [], |row| row.get(0))?))
            .await
    }
}

fn map_pack(row: &Row<'_>) -> Result<PackRecord, DbError> {
    Ok(PackRecord {
        id: row::text(row, 0)?,
        name: row::text(row, 1)?,
        slug: row::opt_text(row, 2)?,
        description: row::opt_text(row, 3)?,
        source_type: row::value(row, 4)?,
        source_url: row::opt_text(row, 5)?,
        created_at: row::int(row, 6)?,
        updated_at: row::int(row, 7)?,
    })
}

/// CRUD for `pack_releases`.
pub struct PackReleases<'a> {
    db: &'a Database,
}

impl<'a> PackReleases<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a release. `(pack_id, version)` is unique.
    pub async fn insert(&self, record: &PackReleaseRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO pack_releases (id, pack_id, version, channel, commit_ref, lock_digest, manifest_json, published_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        record.id,
                        record.pack_id,
                        record.version,
                        record.channel.as_str(),
                        record.commit_ref,
                        record.lock_digest,
                        record.manifest_json,
                        record.published_at,
                        record.created_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or updates a release by `(pack_id, version)`, returning the stored id.
    pub async fn upsert(&self, record: &PackReleaseRecord) -> Result<String, DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                let id = conn.query_row(
                    "INSERT INTO pack_releases (id, pack_id, version, channel, commit_ref, lock_digest, manifest_json, published_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT (pack_id, version) DO UPDATE SET
                        channel = excluded.channel,
                        commit_ref = excluded.commit_ref,
                        lock_digest = excluded.lock_digest,
                        manifest_json = excluded.manifest_json,
                        published_at = excluded.published_at
                     RETURNING id",
                    params![
                        record.id,
                        record.pack_id,
                        record.version,
                        record.channel.as_str(),
                        record.commit_ref,
                        record.lock_digest,
                        record.manifest_json,
                        record.published_at,
                        record.created_at,
                    ],
                    |row| row.get::<_, String>(0),
                )?;
                Ok(id)
            })
            .await
    }

    /// Fetches one release.
    pub async fn get(&self, id: &str) -> Result<Option<PackReleaseRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, pack_id, version, channel, commit_ref, lock_digest, manifest_json, published_at, created_at FROM pack_releases WHERE id = ?1",
                    params![id],
                    map_release,
                )
            })
            .await
    }

    /// Lists all releases of a pack, newest first.
    pub async fn list_for_pack(&self, pack_id: &str) -> Result<Vec<PackReleaseRecord>, DbError> {
        let pack_id = pack_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, pack_id, version, channel, commit_ref, lock_digest, manifest_json, published_at, created_at FROM pack_releases WHERE pack_id = ?1 ORDER BY COALESCE(published_at, created_at) DESC, id",
                    params![pack_id],
                    map_release,
                )
            })
            .await
    }

    /// The newest release of a pack in one channel.
    pub async fn latest(
        &self,
        pack_id: &str,
        channel: PackChannel,
    ) -> Result<Option<PackReleaseRecord>, DbError> {
        let pack_id = pack_id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, pack_id, version, channel, commit_ref, lock_digest, manifest_json, published_at, created_at FROM pack_releases WHERE pack_id = ?1 AND channel = ?2 ORDER BY COALESCE(published_at, created_at) DESC, id DESC LIMIT 1",
                    params![pack_id, channel.as_str()],
                    map_release,
                )
            })
            .await
    }

    /// Deletes a release. Instances pointing at it get `NULL` (they fall back to their base).
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed =
                    conn.execute("DELETE FROM pack_releases WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }
}

fn map_release(row: &Row<'_>) -> Result<PackReleaseRecord, DbError> {
    Ok(PackReleaseRecord {
        id: row::text(row, 0)?,
        pack_id: row::text(row, 1)?,
        version: row::text(row, 2)?,
        channel: row::value(row, 3)?,
        commit_ref: row::opt_text(row, 4)?,
        lock_digest: row::opt_text(row, 5)?,
        manifest_json: row::opt_text(row, 6)?,
        published_at: row::opt_int(row, 7)?,
        created_at: row::int(row, 8)?,
    })
}

/// CRUD for `pack_installs`.
pub struct PackInstalls<'a> {
    db: &'a Database,
}

impl<'a> PackInstalls<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a subscription. One pack per instance is enforced by a unique constraint.
    pub async fn insert(&self, record: &PackInstallRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO pack_installs (id, instance_id, pack_id, release_id, base_release_id, mode, state, lock_digest, installed_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        record.id,
                        record.instance_id,
                        record.pack_id,
                        record.release_id,
                        record.base_release_id,
                        record.mode.as_str(),
                        record.state.as_str(),
                        record.lock_digest,
                        record.installed_at,
                        record.updated_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or updates the subscription of an instance.
    pub async fn upsert(&self, record: &PackInstallRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO pack_installs (id, instance_id, pack_id, release_id, base_release_id, mode, state, lock_digest, installed_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT (instance_id) DO UPDATE SET
                        pack_id = excluded.pack_id,
                        release_id = excluded.release_id,
                        base_release_id = excluded.base_release_id,
                        mode = excluded.mode,
                        state = excluded.state,
                        lock_digest = excluded.lock_digest,
                        installed_at = excluded.installed_at,
                        updated_at = excluded.updated_at",
                    params![
                        record.id,
                        record.instance_id,
                        record.pack_id,
                        record.release_id,
                        record.base_release_id,
                        record.mode.as_str(),
                        record.state.as_str(),
                        record.lock_digest,
                        record.installed_at,
                        record.updated_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches a subscription by id.
    pub async fn get(&self, id: &str) -> Result<Option<PackInstallRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, instance_id, pack_id, release_id, base_release_id, mode, state, lock_digest, installed_at, updated_at FROM pack_installs WHERE id = ?1",
                    params![id],
                    map_install,
                )
            })
            .await
    }

    /// Fetches the subscription of an instance.
    pub async fn get_by_instance(
        &self,
        instance_id: &str,
    ) -> Result<Option<PackInstallRecord>, DbError> {
        let instance_id = instance_id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, instance_id, pack_id, release_id, base_release_id, mode, state, lock_digest, installed_at, updated_at FROM pack_installs WHERE instance_id = ?1",
                    params![instance_id],
                    map_install,
                )
            })
            .await
    }

    /// Lists every instance following a pack.
    pub async fn list_by_pack(&self, pack_id: &str) -> Result<Vec<PackInstallRecord>, DbError> {
        let pack_id = pack_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, instance_id, pack_id, release_id, base_release_id, mode, state, lock_digest, installed_at, updated_at FROM pack_installs WHERE pack_id = ?1 ORDER BY installed_at, id",
                    params![pack_id],
                    map_install,
                )
            })
            .await
    }

    /// Moves a subscription to a new state.
    pub async fn set_state(
        &self,
        id: &str,
        state: PackInstallState,
        now: i64,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE pack_installs SET state = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, state.as_str(), now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Changes the tracking mode.
    pub async fn set_mode(
        &self,
        id: &str,
        mode: PackInstallMode,
        now: i64,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE pack_installs SET mode = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, mode.as_str(), now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Records the installed release and its lock digest, moving the base forward.
    pub async fn record_release(
        &self,
        id: &str,
        release_id: Option<&str>,
        lock_digest: Option<&str>,
        now: i64,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        let release_id = release_id.map(str::to_owned);
        let lock_digest = lock_digest.map(str::to_owned);
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE pack_installs SET release_id = ?2, base_release_id = ?2, lock_digest = ?3, updated_at = ?4 WHERE id = ?1",
                    params![id, release_id, lock_digest, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes a subscription. Sync rows cascade.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed =
                    conn.execute("DELETE FROM pack_installs WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }
}

fn map_install(row: &Row<'_>) -> Result<PackInstallRecord, DbError> {
    Ok(PackInstallRecord {
        id: row::text(row, 0)?,
        instance_id: row::text(row, 1)?,
        pack_id: row::text(row, 2)?,
        release_id: row::opt_text(row, 3)?,
        base_release_id: row::opt_text(row, 4)?,
        mode: row::value(row, 5)?,
        state: row::value(row, 6)?,
        lock_digest: row::opt_text(row, 7)?,
        installed_at: row::int(row, 8)?,
        updated_at: row::int(row, 9)?,
    })
}

/// CRUD for `pack_sync_states`.
pub struct PackSyncStates<'a> {
    db: &'a Database,
}

impl<'a> PackSyncStates<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a sync row.
    pub async fn insert(&self, record: &PackSyncStateRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO pack_sync_states (id, pack_install_id, file_path, policy, base_hash, local_hash, remote_hash, state, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        record.id,
                        record.pack_install_id,
                        record.file_path,
                        record.policy.as_str(),
                        record.base_hash,
                        record.local_hash,
                        record.remote_hash,
                        record.state.as_str(),
                        record.updated_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or updates the sync row for one file.
    pub async fn upsert(&self, record: &PackSyncStateRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO pack_sync_states (id, pack_install_id, file_path, policy, base_hash, local_hash, remote_hash, state, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT (pack_install_id, file_path) DO UPDATE SET
                        policy = excluded.policy,
                        base_hash = excluded.base_hash,
                        local_hash = excluded.local_hash,
                        remote_hash = excluded.remote_hash,
                        state = excluded.state,
                        updated_at = excluded.updated_at",
                    params![
                        record.id,
                        record.pack_install_id,
                        record.file_path,
                        record.policy.as_str(),
                        record.base_hash,
                        record.local_hash,
                        record.remote_hash,
                        record.state.as_str(),
                        record.updated_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches one file's sync state.
    pub async fn get(
        &self,
        pack_install_id: &str,
        file_path: &str,
    ) -> Result<Option<PackSyncStateRecord>, DbError> {
        let pack_install_id = pack_install_id.to_owned();
        let file_path = file_path.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, pack_install_id, file_path, policy, base_hash, local_hash, remote_hash, state, updated_at FROM pack_sync_states WHERE pack_install_id = ?1 AND file_path = ?2",
                    params![pack_install_id, file_path],
                    map_sync,
                )
            })
            .await
    }

    /// Lists every file of one install.
    pub async fn list_for_install(
        &self,
        pack_install_id: &str,
    ) -> Result<Vec<PackSyncStateRecord>, DbError> {
        let pack_install_id = pack_install_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, pack_install_id, file_path, policy, base_hash, local_hash, remote_hash, state, updated_at FROM pack_sync_states WHERE pack_install_id = ?1 ORDER BY file_path",
                    params![pack_install_id],
                    map_sync,
                )
            })
            .await
    }

    /// Lists files that need a user decision.
    pub async fn list_conflicts(
        &self,
        pack_install_id: &str,
    ) -> Result<Vec<PackSyncStateRecord>, DbError> {
        let pack_install_id = pack_install_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, pack_install_id, file_path, policy, base_hash, local_hash, remote_hash, state, updated_at FROM pack_sync_states WHERE pack_install_id = ?1 AND state = 'conflict' ORDER BY file_path",
                    params![pack_install_id],
                    map_sync,
                )
            })
            .await
    }

    /// Stores the three hashes and the resulting state for one file.
    pub async fn set_comparison(
        &self,
        id: &str,
        base_hash: Option<&str>,
        local_hash: Option<&str>,
        remote_hash: Option<&str>,
        state: SyncState,
        now: i64,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        let base_hash = base_hash.map(str::to_owned);
        let local_hash = local_hash.map(str::to_owned);
        let remote_hash = remote_hash.map(str::to_owned);
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE pack_sync_states SET base_hash = ?2, local_hash = ?3, remote_hash = ?4, state = ?5, updated_at = ?6 WHERE id = ?1",
                    params![
                        id,
                        base_hash,
                        local_hash,
                        remote_hash,
                        state.as_str(),
                        now
                    ],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes one sync row.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed =
                    conn.execute("DELETE FROM pack_sync_states WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }
}

fn map_sync(row: &Row<'_>) -> Result<PackSyncStateRecord, DbError> {
    Ok(PackSyncStateRecord {
        id: row::text(row, 0)?,
        pack_install_id: row::text(row, 1)?,
        file_path: row::text(row, 2)?,
        policy: row::value(row, 3)?,
        base_hash: row::opt_text(row, 4)?,
        local_hash: row::opt_text(row, 5)?,
        remote_hash: row::opt_text(row, 6)?,
        state: row::value(row, 7)?,
        updated_at: row::int(row, 8)?,
    })
}

/// CRUD for `pack_repositories`.
pub struct PackRepositories<'a> {
    db: &'a Database,
}

impl<'a> PackRepositories<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a remote. `(pack_id, provider, url)` is unique.
    pub async fn insert(&self, record: &PackRepositoryRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO pack_repositories (id, pack_id, provider, url, default_branch, credential_ref, last_synced_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        record.id,
                        record.pack_id,
                        record.provider.as_str(),
                        record.url,
                        record.default_branch,
                        record.credential_ref,
                        record.last_synced_at,
                        record.created_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or updates a remote by `(pack_id, provider, url)`.
    pub async fn upsert(&self, record: &PackRepositoryRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO pack_repositories (id, pack_id, provider, url, default_branch, credential_ref, last_synced_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT (pack_id, provider, url) DO UPDATE SET
                        default_branch = excluded.default_branch,
                        credential_ref = excluded.credential_ref,
                        last_synced_at = excluded.last_synced_at",
                    params![
                        record.id,
                        record.pack_id,
                        record.provider.as_str(),
                        record.url,
                        record.default_branch,
                        record.credential_ref,
                        record.last_synced_at,
                        record.created_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches one remote link.
    pub async fn get(&self, id: &str) -> Result<Option<PackRepositoryRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, pack_id, provider, url, default_branch, credential_ref, last_synced_at, created_at FROM pack_repositories WHERE id = ?1",
                    params![id],
                    map_repository,
                )
            })
            .await
    }

    /// Lists the remotes of one pack.
    pub async fn list_for_pack(&self, pack_id: &str) -> Result<Vec<PackRepositoryRecord>, DbError> {
        let pack_id = pack_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, pack_id, provider, url, default_branch, credential_ref, last_synced_at, created_at FROM pack_repositories WHERE pack_id = ?1 ORDER BY created_at, id",
                    params![pack_id],
                    map_repository,
                )
            })
            .await
    }

    /// Stamps a successful fetch or publish.
    pub async fn touch_last_synced(&self, id: &str, now: i64) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE pack_repositories SET last_synced_at = ?2 WHERE id = ?1",
                    params![id, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes a remote link.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed =
                    conn.execute("DELETE FROM pack_repositories WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }
}

fn map_repository(row: &Row<'_>) -> Result<PackRepositoryRecord, DbError> {
    Ok(PackRepositoryRecord {
        id: row::text(row, 0)?,
        pack_id: row::text(row, 1)?,
        provider: row::value(row, 2)?,
        url: row::text(row, 3)?,
        default_branch: row::opt_text(row, 4)?,
        credential_ref: row::opt_text(row, 5)?,
        last_synced_at: row::opt_int(row, 6)?,
        created_at: row::int(row, 7)?,
    })
}
