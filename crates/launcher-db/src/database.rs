//! Shared handle around a single SQLite connection.
//!
//! ADR-003: rusqlite is synchronous, so every call hops to the blocking pool and the
//! connection itself is guarded by a tokio mutex. One connection means one writer, which is
//! what a local launcher database wants; WAL still keeps writes cheap. The guard is acquired
//! on the async task and moved into the blocking closure, so no lock is ever held across an
//! `.await` point.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, Transaction, TransactionBehavior};
use tokio::sync::Mutex;

use crate::DbError;
use crate::migrate::{self, AppliedMigration};

/// How long SQLite waits for a competing writer before returning `SQLITE_BUSY`.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// 16 MiB of page cache, expressed in KiB because SQLite takes a negative value for "KiB".
const CACHE_SIZE_KIB: i64 = -16_000;

#[derive(Debug, Clone)]
enum Source {
    Memory,
    File(PathBuf),
}

#[derive(Debug)]
struct Inner {
    conn: Arc<Mutex<Connection>>,
    source: Source,
}

/// Cheap-to-clone handle to the launcher's SQLite database.
///
/// Cloning shares the same connection; every operation is serialized by the internal mutex.
/// Open once at startup and hand clones to the storage/download/job layers.
#[derive(Debug, Clone)]
pub struct Database {
    inner: Arc<Inner>,
}

impl Database {
    /// Opens (or creates) a database file and applies pending migrations.
    ///
    /// Missing parent directories are created. `":memory:"` is accepted as a convenience and
    /// behaves like [`Database::open_in_memory`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Err(DbError::InvalidPath("path is empty".to_owned()));
        }
        if path == Path::new(":memory:") {
            return Self::open_in_memory();
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn, Source::File(path.to_path_buf()))
    }

    /// Opens a private in-memory database. Each call is its own database; tests use this.
    pub fn open_in_memory() -> Result<Self, DbError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, Source::Memory)
    }

    fn from_connection(mut conn: Connection, source: Source) -> Result<Self, DbError> {
        configure(&conn)?;
        migrate::migrate(&mut conn)?;
        Ok(Self {
            inner: Arc::new(Inner {
                conn: Arc::new(Mutex::new(conn)),
                source,
            }),
        })
    }

    /// True for databases created with [`Database::open_in_memory`].
    pub fn is_in_memory(&self) -> bool {
        matches!(self.inner.source, Source::Memory)
    }

    /// Path of the database file, or `None` for an in-memory database.
    pub fn path(&self) -> Option<&Path> {
        match &self.inner.source {
            Source::File(path) => Some(path),
            Source::Memory => None,
        }
    }

    /// Runs `f` on the blocking pool with the connection locked.
    ///
    /// The closure must not call back into the database; it already holds the only connection.
    pub async fn call<F, T>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&mut Connection) -> Result<T, DbError> + Send + 'static,
        T: Send + 'static,
    {
        let mut guard = self.inner.conn.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || f(&mut guard)).await?
    }

    /// Runs `f` inside an `IMMEDIATE` transaction; commits on `Ok`, rolls back on `Err`.
    ///
    /// Use this whenever two rows must move together (artifact + reference, install head +
    /// step, sync state + hashes). The transaction never spans an await.
    pub async fn transaction<F, T>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, DbError> + Send + 'static,
        T: Send + 'static,
    {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let out = f(&tx)?;
            tx.commit()?;
            Ok(out)
        })
        .await
    }

    /// Blocking escape hatch for code that runs before the tokio runtime exists.
    ///
    /// Do not call this from an async task; it blocks the worker and tokio will panic on
    /// `blocking_lock` if it notices. Prefer [`Database::call`].
    pub fn with_connection<F, T>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&Connection) -> Result<T, DbError>,
    {
        let guard = self.inner.conn.blocking_lock();
        f(&guard)
    }

    /// Runs SQLite's `quick_check` and reports corruption instead of returning rows.
    pub async fn health_check(&self) -> Result<(), DbError> {
        self.call(|conn| {
            let status: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
            if status == "ok" {
                Ok(())
            } else {
                Err(DbError::Corrupt {
                    table: "database",
                    message: status,
                })
            }
        })
        .await
    }

    /// Refreshes planner statistics and truncates the WAL. Cheap enough to call after big jobs.
    pub async fn optimize(&self) -> Result<(), DbError> {
        self.call(|conn| {
            conn.execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);")?;
            Ok(())
        })
        .await
    }

    /// Rebuilds the database file and returns the space freed, in bytes.
    ///
    /// VACUUM rewrites the whole file, so callers should only run it from an explicit
    /// "compact database" action, never from a hot path.
    pub async fn vacuum(&self) -> Result<u64, DbError> {
        self.call(|conn| {
            let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
            let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
            let before = page_count.max(0) * page_size.max(0);
            conn.execute_batch("VACUUM")?;
            let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
            let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
            let after = page_count.max(0) * page_size.max(0);
            Ok(before.saturating_sub(after) as u64)
        })
        .await
    }

    /// Version recorded in `schema_migrations`.
    pub async fn schema_version(&self) -> Result<i64, DbError> {
        self.call(|conn| migrate::schema_version(conn)).await
    }

    /// Applied migration rows, oldest first.
    pub async fn applied_migrations(&self) -> Result<Vec<AppliedMigration>, DbError> {
        self.call(|conn| migrate::applied(conn)).await
    }
}

/// Applies the connection-level pragmas. Called once, before migrations.
fn configure(conn: &Connection) -> Result<(), DbError> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // 4 KiB pages: the SQLite default, pinned so a fresh file never inherits a weird value.
    conn.pragma_update(None, "page_size", 4096)?;
    conn.pragma_update(None, "cache_size", CACHE_SIZE_KIB)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    // WAL returns a row, so pragma_update (which executes) would fail here.
    let journal: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if journal != "wal" && journal != "memory" {
        return Err(DbError::UnsupportedJournalMode(journal));
    }
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let foreign_keys: i64 = conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    if foreign_keys != 1 {
        return Err(DbError::Pragma("foreign_keys"));
    }
    // No virtual tables or generated columns need untrusted schema functions.
    conn.pragma_update(None, "trusted_schema", "OFF")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_in_memory_and_reports_version() {
        let db = Database::open_in_memory().expect("open");
        assert!(db.is_in_memory());
        assert!(db.path().is_none());

        let version = db
            .with_connection(migrate::schema_version)
            .expect("version");
        assert_eq!(version, crate::migrate::supported_version());
    }

    #[test]
    fn rejects_empty_path() {
        let err = Database::open("").expect_err("empty path must fail");
        assert!(matches!(err, DbError::InvalidPath(_)));
    }
}
