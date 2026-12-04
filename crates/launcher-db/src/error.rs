//! Typed errors for the database layer.
//!
//! Every failure mode the rest of the launcher can act on gets its own variant; the
//! rusqlite error is kept as a source so diagnostics still see the raw SQLite message.

use thiserror::Error;

/// Error returned by [`crate::Database`] and the repositories.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DbError {
    /// A path that should point at a database file was empty.
    #[error("invalid database path: {0}")]
    InvalidPath(String),

    /// SQLite accepted the connection but refused the requested journal mode.
    #[error("sqlite did not enable WAL, journal mode is {0}")]
    UnsupportedJournalMode(String),

    /// A safety pragma could not be enabled, so the connection is not usable.
    #[error("sqlite pragma {0} could not be enabled")]
    Pragma(&'static str),

    /// The file was written by a newer launcher build than this one.
    #[error("schema version {found} is newer than the supported version {supported}")]
    SchemaTooNew {
        /// Version found in `schema_migrations`.
        found: i64,
        /// Highest version this build knows.
        supported: i64,
    },

    /// A released migration was edited after it had already been applied.
    #[error("migration {version} checksum mismatch: expected {expected}, found {found}")]
    MigrationDrift {
        /// Migration version whose recorded checksum disagrees.
        version: i64,
        /// Checksum of the SQL shipped in this build.
        expected: String,
        /// Checksum recorded when the migration was first applied.
        found: String,
    },

    /// The baked-in migration list is not a strictly increasing sequence.
    #[error("invalid migration set: {0}")]
    InvalidMigrationSet(String),

    /// A migration statement failed. The transaction was rolled back.
    #[error("migration {version} ({name}) failed: {source}")]
    Migration {
        /// Version being applied.
        version: i64,
        /// Human name of the migration.
        name: &'static str,
        /// Underlying SQLite error.
        #[source]
        source: rusqlite::Error,
    },

    /// A TEXT column held a value that is not part of the enum's vocabulary.
    #[error("unknown value for {column}: {value}")]
    InvalidValue {
        /// Column type or enum name that failed to parse.
        column: &'static str,
        /// The offending text.
        value: String,
    },

    /// SQLite reported that the database file itself is damaged.
    #[error("database integrity check failed: {message}")]
    Corrupt {
        /// Table (or `database`) the check was about.
        table: &'static str,
        /// First message returned by SQLite.
        message: String,
    },

    /// A raw SQLite failure not covered by a more specific variant.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// The blocking task carrying a query panicked or was aborted.
    #[error("database worker failed: {0}")]
    Worker(#[from] tokio::task::JoinError),

    /// Filesystem work around the database file failed.
    #[error("database filesystem error: {0}")]
    Io(#[from] std::io::Error),
}

impl DbError {
    /// True when SQLite rejected the write because of a UNIQUE or PRIMARY KEY constraint.
    ///
    /// Repositories rely on this instead of pre-checking so two writers cannot race.
    pub fn is_unique_violation(&self) -> bool {
        // 2067 = SQLITE_CONSTRAINT_UNIQUE, 1555 = SQLITE_CONSTRAINT_PRIMARYKEY
        matches!(self, Self::Sqlite(rusqlite::Error::SqliteFailure(err, _)) if matches!(err.extended_code, 2067 | 1555))
    }

    /// True when SQLite rejected a write because a foreign key would be orphaned.
    pub fn is_foreign_key_violation(&self) -> bool {
        // 787 = SQLITE_CONSTRAINT_FOREIGNKEY. An immediate `ON DELETE RESTRICT` action
        // reports 1811 (SQLITE_CONSTRAINT_TRIGGER) with a FOREIGN KEY constraint message.
        matches!(
            self,
            Self::Sqlite(rusqlite::Error::SqliteFailure(err, _))
                if matches!(err.extended_code, 787 | 1811)
        )
    }

    /// True when another connection or statement held the write lock past the busy timeout.
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(rusqlite::Error::SqliteFailure(err, _))
                if matches!(err.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        )
    }
}
