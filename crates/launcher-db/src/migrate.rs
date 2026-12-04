//! Forward-only schema migrations.
//!
//! The applied version is kept in a real `schema_migrations` table, one row per migration,
//! with an applied-at timestamp and a SHA-256 checksum of the SQL that was run. A row whose
//! name or checksum no longer matches the SQL shipped in this build means somebody edited a
//! released migration, which we refuse to run instead of silently diverging.
//!
//! Every migration is applied inside one IMMEDIATE transaction, so a failure leaves the file
//! exactly as it was. Re-running [`migrate`] on an up-to-date database is a no-op.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::DbError;

/// One baked-in schema change. Versions must be strictly increasing and never reused.
struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

// Keep the list ordered. Adding a migration means appending to this slice and bumping
// nothing else: the runner derives the current version from the list.
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "core",
        sql: include_str!("../migrations/0001_core.sql"),
    },
    Migration {
        version: 2,
        name: "modpack",
        sql: include_str!("../migrations/0002_modpack.sql"),
    },
];

const BOOTSTRAP: &str = "CREATE TABLE IF NOT EXISTS schema_migrations (
    version    INTEGER PRIMARY KEY NOT NULL,
    name       TEXT NOT NULL,
    checksum   TEXT NOT NULL,
    applied_at INTEGER NOT NULL
) STRICT;";

/// One row of `schema_migrations`, useful for diagnostics and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedMigration {
    /// Schema version this row records.
    pub version: i64,
    /// Human name of the migration (`core`, `modpack`, ...).
    pub name: String,
    /// SHA-256 of the SQL text when it was applied.
    pub checksum: String,
    /// Unix timestamp of the apply.
    pub applied_at: i64,
}

impl AppliedMigration {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            version: row.get(0)?,
            name: row.get(1)?,
            checksum: row.get(2)?,
            applied_at: row.get(3)?,
        })
    }
}

/// Applies every pending migration. Called once per [`crate::Database::open`].
pub(crate) fn migrate(conn: &mut Connection) -> Result<(), DbError> {
    apply(conn, None)
}

/// Highest applied version, or 0 for an untouched file.
pub(crate) fn schema_version(conn: &Connection) -> Result<i64, DbError> {
    let version = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0);
    Ok(version)
}

/// Rows from `schema_migrations`, oldest first.
pub(crate) fn applied(conn: &Connection) -> Result<Vec<AppliedMigration>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(AppliedMigration::read(row)?);
    }
    Ok(out)
}

/// Applies migrations up to `target` (inclusive), or everything when `None`.
fn apply(conn: &mut Connection, target: Option<i64>) -> Result<(), DbError> {
    validate_set()?;

    let latest_known = MIGRATIONS.last().map(|m| m.version).unwrap_or(0);
    let target = target.unwrap_or(latest_known).min(latest_known);

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(BOOTSTRAP)?;

    let mut applied_rows = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            applied_rows.push(AppliedMigration::read(row)?);
        }
    }

    if let Some(last) = applied_rows.last()
        && last.version > latest_known
    {
        return Err(DbError::SchemaTooNew {
            found: last.version,
            supported: latest_known,
        });
    }

    for row in &applied_rows {
        let Some(known) = MIGRATIONS.iter().find(|m| m.version == row.version) else {
            return Err(DbError::SchemaTooNew {
                found: row.version,
                supported: latest_known,
            });
        };
        if known.name != row.name {
            return Err(DbError::MigrationDrift {
                version: row.version,
                expected: known.name.to_owned(),
                found: row.name.clone(),
            });
        }
        let expected = checksum(known.sql);
        if expected != row.checksum {
            return Err(DbError::MigrationDrift {
                version: row.version,
                expected,
                found: row.checksum.clone(),
            });
        }
    }

    let applied_max = applied_rows.last().map(|r| r.version).unwrap_or(0);
    let now = launcher_utils::now_unix();
    let mut count = 0usize;

    for migration in MIGRATIONS
        .iter()
        .filter(|m| m.version > applied_max && m.version <= target)
    {
        tx.execute_batch(migration.sql)
            .map_err(|source| DbError::Migration {
                version: migration.version,
                name: migration.name,
                source,
            })?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES (?1, ?2, ?3, ?4)",
            params![
                migration.version,
                migration.name,
                checksum(migration.sql),
                now
            ],
        )?;
        count += 1;
    }

    tx.commit()?;

    if count > 0 {
        tracing::debug!(
            applied = count,
            version = target,
            "database schema migrated"
        );
    }
    Ok(())
}

fn validate_set() -> Result<(), DbError> {
    for pair in MIGRATIONS.windows(2) {
        if pair[0].version >= pair[1].version {
            return Err(DbError::InvalidMigrationSet(format!(
                "version {} must be lower than {}",
                pair[0].version, pair[1].version
            )));
        }
    }
    if MIGRATIONS.first().is_some_and(|m| m.version < 1) {
        return Err(DbError::InvalidMigrationSet(
            "versions must start at 1".to_owned(),
        ));
    }
    Ok(())
}

fn checksum(sql: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sql.as_bytes());
    hex::encode(hasher.finalize())
}

/// Number of migrations this build ships. Handy for diagnostics.
pub fn supported_version() -> i64 {
    MIGRATIONS.last().map(|m| m.version).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_exists(conn: &Connection, name: &str) -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![name],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
            == 1
    }

    #[test]
    fn upgrade_from_v1_to_v2() {
        let mut conn = Connection::open_in_memory().expect("open memory db");
        apply(&mut conn, Some(1)).expect("apply v1");

        assert_eq!(schema_version(&conn).expect("version"), 1);
        assert!(table_exists(&conn, "instances"));
        assert!(
            !table_exists(&conn, "packs"),
            "modpack tables must not exist yet"
        );

        apply(&mut conn, None).expect("apply remaining");
        assert_eq!(schema_version(&conn).expect("version"), 2);
        assert!(table_exists(&conn, "packs"));
        assert!(table_exists(&conn, "pack_sync_states"));
        assert_eq!(applied(&conn).expect("rows").len(), 2);

        // idempotent: another run must not duplicate rows
        apply(&mut conn, None).expect("re-apply");
        assert_eq!(applied(&conn).expect("rows").len(), 2);
    }

    #[test]
    fn detects_checksum_drift() {
        let mut conn = Connection::open_in_memory().expect("open memory db");
        apply(&mut conn, None).expect("apply all");
        conn.execute(
            "UPDATE schema_migrations SET checksum = 'not-the-real-one' WHERE version = 1",
            [],
        )
        .expect("tamper");

        let err = apply(&mut conn, None).expect_err("drift must be rejected");
        assert!(matches!(err, DbError::MigrationDrift { version: 1, .. }));
    }

    #[test]
    fn rejects_database_from_the_future() {
        let mut conn = Connection::open_in_memory().expect("open memory db");
        apply(&mut conn, None).expect("apply all");
        conn.execute(
            "INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES (99, 'future', 'x', 0)",
            [],
        )
        .expect("insert future row");

        let err = apply(&mut conn, None).expect_err("newer schema must be rejected");
        assert!(matches!(err, DbError::SchemaTooNew { found: 99, .. }));
    }

    #[test]
    fn supported_version_matches_last_migration() {
        assert_eq!(supported_version(), 2);
    }
}
