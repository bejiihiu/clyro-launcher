//! Repository types, one per aggregate.
//!
//! Each repository borrows [`crate::Database`] and exposes async methods. All SQL is
//! parameterized; nothing is formatted from user input. Use [`crate::Database::transaction`]
//! when a repository method is not enough and two aggregates must move together.

mod artifact;
mod download;
mod install;
mod instance;
mod job;
mod metadata;
mod pack;
mod runtime;

use rusqlite::{Connection, Params, Row};

use crate::DbError;

pub use artifact::{
    ArtifactReferences, ArtifactVerifications, Artifacts, StorageMigrations, StorageRoots,
};
pub use download::{DownloadSessions, DownloadTasks};
pub use install::{InstallationSteps, InstallationTransactions, Installations};
pub use instance::{InstanceInstallations, InstanceSettings, Instances};
pub use job::{BackupJobs, GcJobs};
pub use metadata::MetadataCache;
pub use pack::{PackInstalls, PackReleases, PackRepositories, PackSyncStates, Packs};
pub use runtime::{RuntimeReferences, Runtimes};

/// Runs a query and maps every row through `map`.
///
/// Manual iteration (instead of `query_map`) keeps the mapper typed: an unknown enum value
/// surfaces as [`DbError::InvalidValue`] rather than being flattened into a rusqlite error.
pub(crate) fn query_all<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    map: impl Fn(&Row<'_>) -> Result<T, DbError>,
) -> Result<Vec<T>, DbError> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(map(row)?);
    }
    Ok(out)
}

/// Runs a query that yields at most one row (the SQL should carry `LIMIT 1`).
pub(crate) fn query_optional<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    map: impl Fn(&Row<'_>) -> Result<T, DbError>,
) -> Result<Option<T>, DbError> {
    Ok(query_all(conn, sql, params, map)?.into_iter().next())
}

/// Typed column getters shared by the row mappers.
pub(crate) mod row {
    use rusqlite::Row;

    use crate::DbError;

    pub(crate) fn text(row: &Row<'_>, idx: usize) -> Result<String, DbError> {
        Ok(row.get(idx)?)
    }

    pub(crate) fn opt_text(row: &Row<'_>, idx: usize) -> Result<Option<String>, DbError> {
        Ok(row.get(idx)?)
    }

    pub(crate) fn int(row: &Row<'_>, idx: usize) -> Result<i64, DbError> {
        Ok(row.get(idx)?)
    }

    pub(crate) fn opt_int(row: &Row<'_>, idx: usize) -> Result<Option<i64>, DbError> {
        Ok(row.get(idx)?)
    }

    pub(crate) fn boolean(row: &Row<'_>, idx: usize) -> Result<bool, DbError> {
        Ok(row.get::<_, i64>(idx)? != 0)
    }

    pub(crate) fn value<T>(row: &Row<'_>, idx: usize) -> Result<T, DbError>
    where
        T: std::str::FromStr<Err = DbError>,
    {
        row.get::<_, String>(idx)?.parse()
    }
}
