//! Transactional installation commits.
//!
//! An installation writes into a staging directory owned by this module. The
//! live tree is never touched until every file is staged. [`InstallTransaction::commit`]
//! then does one rename into an immutable generation directory and one atomic
//! pointer write, so a reader either sees the old generation or the new one,
//! never a half-copied tree.
//!
//! ```text
//! <instance root>/
//!   .active-generation                 {"generation": 2, ...}
//!   .generations/1/                    immutable, previous commit
//!   .generations/2/                    immutable, live commit
//!   .transactions/<installation>/g2-<suffix>/
//!     journal.json
//!     staging/...
//! ```
//!
//! The journal is written before and after every state change. A crash leaves
//! either a complete generation plus a journal that says `committing`, or a
//! partial staging tree that is not referenced by the pointer. [`TransactionManager::recover_root`]
//! classifies both cases and either finishes the commit or removes the staging.
//!
//! Concurrent commits for one installation are blocked by an advisory file lock
//! under `<instance root>/.locks/transactions/`. The lock is released by the OS
//! on process death; the journal is what recovery uses afterwards.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use launcher_db::{Database, InstallationTransactionRecord, InstallationTransactionState};
use launcher_utils::{
    ContentHash, FileLock, HashAlgorithm, atomic_write_json, copy_atomic, create_dir_all,
    hash_file, now_unix, read_json, remove_dir_all_retry, remove_file_retry, safe_join,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::error::StorageError;
use crate::maintenance::{MAX_TOKEN_LEN, short_suffix, validate_token};

/// Directory under an instance root that holds open transactions.
pub const TRANSACTIONS_DIR: &str = ".transactions";

/// Directory under an instance root that holds committed generations.
pub const GENERATIONS_DIR: &str = ".generations";

/// File under an instance root that names the live generation.
pub const ACTIVE_GENERATION_FILE: &str = ".active-generation";

/// Journal file inside one transaction directory.
pub const JOURNAL_FILE: &str = "journal.json";

/// Schema version of the journal document.
pub const JOURNAL_SCHEMA_VERSION: u32 = 1;

/// Phase of one installation transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionState {
    /// Files are being staged; the live generation is untouched.
    Staging,
    /// The generation directory is in place and the pointer/database write is in flight.
    Committing,
    /// The pointer names this generation and the database agrees.
    Committed,
    /// The transaction is being undone.
    RollingBack,
    /// Staging was removed.
    RolledBack,
    /// The user cancelled before commit.
    Cancelled,
}

impl TransactionState {
    /// Stable text form used by the journal.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Staging => "staging",
            Self::Committing => "committing",
            Self::Committed => "committed",
            Self::RollingBack => "rolling_back",
            Self::RolledBack => "rolled_back",
            Self::Cancelled => "cancelled",
        }
    }

    /// True when the journal needs no further recovery work.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Committed | Self::RolledBack | Self::Cancelled)
    }
}

/// State of one named journal step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    /// Not started.
    Pending,
    /// In progress.
    Running,
    /// Finished.
    Completed,
    /// Failed; the transaction decides whether to continue.
    Failed,
    /// Not applicable.
    Skipped,
}

/// One named step in the journal, used for crash diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionStep {
    /// Step name (`stage`, `commit`, a processor id, ...).
    pub name: String,
    /// Current state.
    pub state: StepState,
    /// Optional human detail, never a secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Unix seconds of the last update.
    pub updated_at: i64,
}

/// Durable descriptor of an installation transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionJournal {
    /// Journal schema version.
    pub schema_version: u32,
    /// Transaction id.
    pub id: String,
    /// Installation that owns the transaction.
    pub installation_id: String,
    /// Instance being installed, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Generation being produced.
    pub generation: u64,
    /// Instance root that owns the generation pointer.
    pub target_root: PathBuf,
    /// Current phase.
    pub state: TransactionState,
    /// Named steps.
    #[serde(default)]
    pub steps: Vec<TransactionStep>,
    /// Files staged so far.
    #[serde(default)]
    pub files: u64,
    /// Bytes staged so far.
    #[serde(default)]
    pub bytes: u64,
    /// Unix seconds when the transaction opened.
    pub created_at: i64,
    /// Unix seconds of the last update.
    pub updated_at: i64,
    /// Last failure detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The live generation pointer written at commit time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveGeneration {
    /// Pointer schema version.
    pub schema_version: u32,
    /// Live generation.
    pub generation: u64,
    /// Installation that produced it.
    pub installation_id: String,
    /// Transaction id that produced it.
    pub transaction_id: String,
    /// Unix seconds when it became live.
    pub committed_at: i64,
}

/// Input for [`TransactionManager::begin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionSpec {
    /// Installation row this transaction belongs to.
    pub installation_id: String,
    /// Instance row whose generation pointer is updated.
    pub instance_id: Option<String>,
    /// Generation being produced; must be positive and unused.
    pub generation: u64,
    /// Instance directory that owns `.transactions/` and `.generations/`.
    pub root: PathBuf,
}

/// One staged file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedFile {
    /// Path relative to the staging root.
    pub relative: PathBuf,
    /// Absolute staging path.
    pub path: PathBuf,
    /// Bytes written.
    pub size: u64,
    /// SHA-256 of the staged bytes.
    pub sha256: String,
}

/// What a successful commit produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitOutcome {
    /// Live generation.
    pub generation: u64,
    /// Previous generation, or zero for a first install.
    pub previous_generation: u64,
    /// Immutable generation directory.
    pub generation_dir: PathBuf,
    /// Files in the committed tree.
    pub files: u64,
    /// Bytes in the committed tree.
    pub bytes: u64,
}

/// Classification produced by crash recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    /// The generation directory existed and was made live.
    Completed,
    /// Partial staging was removed.
    RolledBack,
    /// A terminal journal or old generation was cleaned up.
    Cleaned,
    /// A `.generations/<n>` directory has no journal and is not live.
    OrphanGeneration,
    /// A transaction directory had no readable journal and was removed.
    RemovedOrphanStaging,
    /// The journal could not be read or belongs to another root.
    Corrupt,
}

/// One recovery decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryEntry {
    /// Journal path, when one was read.
    pub journal_path: PathBuf,
    /// Transaction id, when known.
    pub transaction_id: Option<String>,
    /// Installation id, when known.
    pub installation_id: Option<String>,
    /// Generation, when known.
    pub generation: Option<u64>,
    /// What recovery did.
    pub action: RecoveryAction,
    /// Human detail.
    pub detail: String,
}

/// Aggregate recovery result.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RecoveryReport {
    /// Root that was scanned.
    pub root: PathBuf,
    /// Per-journal decisions.
    pub entries: Vec<RecoveryEntry>,
}

impl RecoveryReport {
    /// Number of entries with one action.
    pub fn count(&self, action: RecoveryAction) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.action == action)
            .count()
    }
}

/// Open transaction summary used by the garbage collector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTransaction {
    /// Transaction id.
    pub id: String,
    /// Installation id.
    pub installation_id: String,
    /// Instance id, when known.
    pub instance_id: Option<String>,
    /// Generation being produced.
    pub generation: u64,
    /// Current phase.
    pub state: TransactionState,
    /// Unix seconds when it opened.
    pub created_at: i64,
}

type RegistryMap = Mutex<HashMap<String, Arc<Mutex<()>>>>;

/// Creates and owns installation transactions.
#[derive(Clone)]
pub struct TransactionManager {
    database: Database,
    registry: Arc<RegistryMap>,
}

impl TransactionManager {
    /// Wrap a database handle.
    pub fn new(database: Database) -> Self {
        Self {
            database,
            registry: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Database handle behind the manager.
    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Open a transaction and its staging directory.
    pub async fn begin(&self, spec: TransactionSpec) -> Result<InstallTransaction, StorageError> {
        validate_token("installation id", &spec.installation_id, MAX_TOKEN_LEN)?;
        if let Some(instance) = &spec.instance_id {
            validate_token("instance id", instance, MAX_TOKEN_LEN)?;
        }
        if spec.generation == 0 {
            return Err(StorageError::InvalidPath {
                path: "generation".to_owned(),
                reason: "generation must be positive".to_owned(),
            });
        }
        let root = crate::maintenance::absolute_root(&spec.root)?;

        let registry_key = format!("{}::{}", root.display(), spec.installation_id);
        let _registry = lock_registry(&self.registry, registry_key).await;

        let transactions = root.join(TRANSACTIONS_DIR);
        create_dir_all(&transactions)?;
        let generations = root.join(GENERATIONS_DIR);
        create_dir_all(&generations)?;
        let generation_dir = generation_dir(&generations, spec.generation);
        if generation_dir.exists() {
            return Err(StorageError::Conflict {
                path: generation_dir,
                reason: "generation is already committed; generations are immutable".to_owned(),
            });
        }
        if let Some(pointer) = read_active_generation(&root)?
            && spec.generation <= pointer.generation
        {
            return Err(StorageError::Conflict {
                path: root.clone(),
                reason: format!(
                    "generation {} is not newer than the live generation {}",
                    spec.generation, pointer.generation
                ),
            });
        }

        let lock_path = transaction_lock_path(&root, &spec.installation_id);
        let lock = FileLock::try_acquire_exclusive_async(&lock_path)
            .await?
            .ok_or_else(|| StorageError::Locked {
                resource: lock_path.display().to_string(),
                reason: "another transaction for this installation is open".to_owned(),
            })?;

        let id = uuid::Uuid::new_v4().to_string();
        let dir = transactions.join(&spec.installation_id).join(format!(
            "g{}-{}",
            spec.generation,
            short_suffix()
        ));
        let staging = dir.join("staging");
        create_dir_all(&staging)?;

        let now = now_unix();
        let mut journal = TransactionJournal {
            schema_version: JOURNAL_SCHEMA_VERSION,
            id: id.clone(),
            installation_id: spec.installation_id.clone(),
            instance_id: spec.instance_id.clone(),
            generation: spec.generation,
            target_root: root.clone(),
            state: TransactionState::Staging,
            steps: vec![TransactionStep {
                name: "prepare".to_owned(),
                state: StepState::Completed,
                detail: None,
                updated_at: now,
            }],
            files: 0,
            bytes: 0,
            created_at: now,
            updated_at: now,
            error: None,
        };
        write_journal(&dir, &journal)?;

        // the unique (installation_id, generation) row may be left from an
        // older terminal attempt; replace it instead of failing forever
        if let Some(existing) = self
            .database
            .installation_transactions()
            .list_for_installation(&spec.installation_id)
            .await?
            .into_iter()
            .find(|row| row.generation == i64::try_from(spec.generation).unwrap_or(i64::MAX))
        {
            if existing.state == InstallationTransactionState::Open {
                let _ = remove_dir_all_retry(&dir);
                return Err(StorageError::Conflict {
                    path: dir,
                    reason: "an open transaction already exists for this generation".to_owned(),
                });
            }
            self.database
                .installation_transactions()
                .delete(&existing.id)
                .await?;
        }

        let record = InstallationTransactionRecord {
            id: id.clone(),
            installation_id: spec.installation_id.clone(),
            generation: i64::try_from(spec.generation).map_err(|_| StorageError::Corrupt {
                path: dir.clone(),
                reason: "generation does not fit in sqlite integer".to_owned(),
            })?,
            state: InstallationTransactionState::Open,
            journal_path: Some(dir.join(JOURNAL_FILE).to_string_lossy().into_owned()),
            created_at: now,
            finished_at: None,
            error: None,
        };
        if let Err(error) = self
            .database
            .installation_transactions()
            .insert(&record)
            .await
        {
            let _ = remove_dir_all_retry(&dir);
            if error.is_unique_violation() {
                return Err(StorageError::Conflict {
                    path: dir,
                    reason: "transaction row already exists".to_owned(),
                });
            }
            return Err(StorageError::Database(error));
        }

        journal.updated_at = now;
        Ok(InstallTransaction {
            manager: Arc::new(TransactionInner {
                database: self.database.clone(),
                registry: Arc::clone(&self.registry),
            }),
            dir,
            staging,
            journal,
            lock: Some(lock),
            finished: false,
        })
    }

    /// Open transactions under one instance root, newest first.
    pub fn active(&self, root: impl AsRef<Path>) -> Result<Vec<ActiveTransaction>, StorageError> {
        let root = root.as_ref();
        let mut out = Vec::new();
        for path in journal_paths(root)? {
            let Ok(journal) = load_journal(root, &path) else {
                continue;
            };
            if journal.state.is_terminal() {
                continue;
            }
            out.push(ActiveTransaction {
                id: journal.id,
                installation_id: journal.installation_id,
                instance_id: journal.instance_id,
                generation: journal.generation,
                state: journal.state,
                created_at: journal.created_at,
            });
        }
        out.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(out)
    }

    /// Recover one instance root after a restart.
    pub async fn recover_root(
        &self,
        root: impl AsRef<Path>,
    ) -> Result<RecoveryReport, StorageError> {
        let root = crate::maintenance::absolute_root(root.as_ref())?;
        let pointer = read_active_generation(&root)?;
        let mut report = RecoveryReport {
            root: root.clone(),
            entries: Vec::new(),
        };
        let paths = journal_paths(&root)?;
        let mut referenced_generations = Vec::new();

        for path in &paths {
            let journal = match load_journal(&root, path) {
                Ok(journal) => journal,
                Err(error) => {
                    report.entries.push(RecoveryEntry {
                        journal_path: path.clone(),
                        transaction_id: None,
                        installation_id: None,
                        generation: None,
                        action: RecoveryAction::Corrupt,
                        detail: error.to_string(),
                    });
                    continue;
                }
            };
            referenced_generations.push(journal.generation);
            let entry = self.recover_journal(&root, path, &journal, &pointer).await;
            report.entries.push(entry);
        }

        report.entries.extend(report_orphan_generations(
            &root,
            pointer.as_ref(),
            &referenced_generations,
        ));
        report.entries.extend(report_orphan_staging(&root));
        Ok(report)
    }

    /// Recover every enabled `Instances` root under a data root.
    pub async fn recover_all(
        &self,
        data_root: impl AsRef<Path>,
    ) -> Result<Vec<RecoveryReport>, StorageError> {
        let config = crate::roots::StorageConfig::load_or_default(data_root.as_ref())?;
        let mut reports = Vec::new();
        for root in crate::maintenance::instance_roots(&config) {
            reports.push(self.recover_root(root).await?);
        }
        Ok(reports)
    }

    async fn recover_journal(
        &self,
        root: &Path,
        path: &Path,
        journal: &TransactionJournal,
        pointer: &Option<ActiveGeneration>,
    ) -> RecoveryEntry {
        let generations = root.join(GENERATIONS_DIR);
        let generation_dir = generation_dir(&generations, journal.generation);
        let tx_dir = path.parent().map_or_else(PathBuf::new, Path::to_path_buf);

        let outcome = match journal.state {
            TransactionState::Committed => {
                if generation_dir.is_dir() {
                    let live = pointer
                        .as_ref()
                        .is_some_and(|live| live.generation == journal.generation);
                    let newer = pointer
                        .as_ref()
                        .is_some_and(|live| live.generation > journal.generation);
                    if !live && !newer {
                        if let Err(error) = write_pointer(root, journal, now_unix()) {
                            return corrupt_entry(path, journal, error.to_string());
                        }
                        if let Err(error) = self.mark_committed(journal).await {
                            return corrupt_entry(path, journal, error.to_string());
                        }
                    }
                    let _ = remove_dir_all_retry(&tx_dir);
                    RecoveryAction::Completed
                } else {
                    let _ = self
                        .mark_terminal(journal, TransactionState::RolledBack)
                        .await;
                    let _ = remove_dir_all_retry(&tx_dir);
                    RecoveryAction::RolledBack
                }
            }
            TransactionState::Committing => {
                if generation_dir.is_dir() {
                    let newer = pointer
                        .as_ref()
                        .is_some_and(|live| live.generation > journal.generation);
                    if !newer {
                        let needs_switch = pointer
                            .as_ref()
                            .is_none_or(|live| live.generation < journal.generation);
                        if needs_switch && let Err(error) = write_pointer(root, journal, now_unix())
                        {
                            return corrupt_entry(path, journal, error.to_string());
                        }
                        if let Err(error) = self.mark_committed(journal).await {
                            return corrupt_entry(path, journal, error.to_string());
                        }
                    }
                    let _ = remove_dir_all_retry(&tx_dir);
                    RecoveryAction::Completed
                } else {
                    let _ = self
                        .mark_terminal(journal, TransactionState::RolledBack)
                        .await;
                    let _ = remove_dir_all_retry(&tx_dir);
                    RecoveryAction::RolledBack
                }
            }
            TransactionState::Staging | TransactionState::RollingBack => {
                let _ = remove_dir_all_retry(tx_dir.join("staging"));
                if generation_dir.is_dir() && !generation_is_live(root, journal.generation) {
                    let _ = remove_dir_all_retry(&generation_dir);
                }
                let _ = self
                    .mark_terminal(journal, TransactionState::RolledBack)
                    .await;
                let _ = remove_dir_all_retry(&tx_dir);
                RecoveryAction::RolledBack
            }
            TransactionState::RolledBack | TransactionState::Cancelled => {
                let _ = remove_dir_all_retry(tx_dir.join("staging"));
                if generation_dir.is_dir() && !generation_is_live(root, journal.generation) {
                    let _ = remove_dir_all_retry(&generation_dir);
                }
                let _ = self.mark_terminal(journal, journal.state).await;
                let _ = remove_dir_all_retry(&tx_dir);
                RecoveryAction::Cleaned
            }
        };

        RecoveryEntry {
            journal_path: path.to_path_buf(),
            transaction_id: Some(journal.id.clone()),
            installation_id: Some(journal.installation_id.clone()),
            generation: Some(journal.generation),
            action: outcome,
            detail: match outcome {
                RecoveryAction::Completed => {
                    "generation dir was complete; commit resumed".to_owned()
                }
                RecoveryAction::RolledBack => {
                    "partial staging removed; old generation kept".to_owned()
                }
                RecoveryAction::Cleaned => "terminal journal cleaned up".to_owned(),
                RecoveryAction::OrphanGeneration => "orphan generation reported".to_owned(),
                RecoveryAction::RemovedOrphanStaging => "orphan staging removed".to_owned(),
                RecoveryAction::Corrupt => "journal is unreadable".to_owned(),
            },
        }
    }

    async fn mark_committed(&self, journal: &TransactionJournal) -> Result<(), StorageError> {
        let id = journal.id.clone();
        let installation = journal.installation_id.clone();
        let instance = journal.instance_id.clone();
        let generation = i64::try_from(journal.generation).unwrap_or(i64::MAX);
        let now = now_unix();
        self.database
            .transaction(move |tx| {
                tx.execute(
                    "UPDATE installation_transactions SET state = 'committed', finished_at = ?2, error = NULL WHERE id = ?1",
                    (id.as_str(), now),
                )?;
                tx.execute(
                    "UPDATE installations SET state = 'committed', updated_at = ?2, finished_at = ?2, error = NULL WHERE id = ?1",
                    (installation.as_str(), now),
                )?;
                if let Some(instance) = instance.as_deref() {
                    tx.execute(
                        "UPDATE instances SET state = 'ready', generation = ?2, updated_at = ?3 WHERE id = ?1",
                        (instance, generation, now),
                    )?;
                    tx.execute(
                        "INSERT INTO instance_installations (instance_id, installation_id, generation, status, updated_at, committed_at, error)
                         VALUES (?1, ?2, ?3, 'committed', ?4, ?4, NULL)
                         ON CONFLICT (instance_id) DO UPDATE SET
                            installation_id = excluded.installation_id,
                            generation = excluded.generation,
                            status = excluded.status,
                            updated_at = excluded.updated_at,
                            committed_at = excluded.committed_at,
                            error = NULL",
                        (instance, installation.as_str(), generation, now),
                    )?;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    async fn mark_terminal(
        &self,
        journal: &TransactionJournal,
        state: TransactionState,
    ) -> Result<(), StorageError> {
        let id = journal.id.clone();
        let installation = journal.installation_id.clone();
        let instance = journal.instance_id.clone();
        let generation = i64::try_from(journal.generation).unwrap_or(i64::MAX);
        let now = now_unix();
        let state_text = state.as_str().to_owned();
        self.database
            .transaction(move |tx| {
                tx.execute(
                    "UPDATE installation_transactions SET state = ?2, finished_at = ?3, error = NULL WHERE id = ?1",
                    (id, state_text.as_str(), now),
                )?;
                tx.execute(
                    "UPDATE installations SET state = ?2, updated_at = ?3, finished_at = ?3 WHERE id = ?1 AND state IN ('running', 'paused')",
                    (installation, state_text.as_str(), now),
                )?;
                if let Some(instance) = instance {
                    tx.execute(
                        "UPDATE instance_installations SET status = ?3, updated_at = ?4 WHERE instance_id = ?1 AND generation = ?2",
                        (instance, generation, state_text.as_str(), now),
                    )?;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }
}

/// One open installation transaction.
pub struct InstallTransaction {
    manager: Arc<TransactionInner>,
    dir: PathBuf,
    staging: PathBuf,
    journal: TransactionJournal,
    lock: Option<FileLock>,
    finished: bool,
}

struct TransactionInner {
    database: Database,
    #[allow(dead_code)]
    registry: Arc<RegistryMap>,
}

impl InstallTransaction {
    /// Transaction id.
    pub fn id(&self) -> &str {
        &self.journal.id
    }

    /// Installation that owns the transaction.
    pub fn installation_id(&self) -> &str {
        &self.journal.installation_id
    }

    /// Generation being produced.
    pub const fn generation(&self) -> u64 {
        self.journal.generation
    }

    /// Instance root that owns the pointer.
    pub fn root(&self) -> &Path {
        &self.journal.target_root
    }

    /// Staging directory files must be written into.
    pub fn staging_dir(&self) -> &Path {
        &self.staging
    }

    /// Current journal snapshot.
    pub fn journal(&self) -> &TransactionJournal {
        &self.journal
    }

    /// Absolute path of this transaction's journal file.
    pub fn journal_path(&self) -> PathBuf {
        self.dir.join(JOURNAL_FILE)
    }

    /// Absolute path of one staged relative path, with the normal path gate.
    pub fn staging_path(&self, relative: impl AsRef<Path>) -> Result<PathBuf, StorageError> {
        let relative = relative.as_ref();
        safe_join(&self.staging, relative).map_err(|error| StorageError::InvalidPath {
            path: relative.display().to_string(),
            reason: error.to_string(),
        })
    }

    /// Copy a file into staging and return its digest.
    pub async fn stage_file(
        &mut self,
        relative: impl AsRef<Path>,
        source: impl AsRef<Path>,
    ) -> Result<StagedFile, StorageError> {
        self.stage_file_verified(relative, source, None).await
    }

    /// Copy a file into staging, optionally checking the source digest first.
    pub async fn stage_file_verified(
        &mut self,
        relative: impl AsRef<Path>,
        source: impl AsRef<Path>,
        expected: Option<&ContentHash>,
    ) -> Result<StagedFile, StorageError> {
        self.require_state(TransactionState::Staging)?;
        let relative = relative.as_ref();
        let source = source.as_ref();
        let destination = self.staging_path(relative)?;
        if source.is_dir() {
            return Err(StorageError::InvalidPath {
                path: source.display().to_string(),
                reason: "stage_file expects a regular file".to_owned(),
            });
        }
        if !source.is_file() {
            return Err(StorageError::ArtifactNotFound {
                hash: source.display().to_string(),
            });
        }

        let source_buf = source.to_path_buf();
        let expected_hash = expected.cloned();
        let destination_for_copy = destination.clone();
        tokio::task::spawn_blocking(move || -> Result<u64, StorageError> {
            let size = launcher_utils::file_size(&source_buf)?;
            if let Some(hash) = &expected_hash
                && !launcher_utils::verify_file(&source_buf, hash)?
            {
                return Err(StorageError::HashMismatch {
                    expected: hash.to_string(),
                    actual: "source digest differs".to_owned(),
                });
            }
            copy_atomic(&source_buf, &destination_for_copy)?;
            Ok(size)
        })
        .await
        .map_err(|error| {
            StorageError::Utils(launcher_utils::UtilsError::Join(error.to_string()))
        })??;

        let hash = hash_file(HashAlgorithm::Sha256, &destination)?;
        if let Some(expected) = expected
            && !launcher_utils::verify_file(&destination, expected)?
        {
            let actual = hash_file(expected.algorithm, &destination)
                .unwrap_or_else(|_| "unreadable".to_owned());
            let _ = remove_file_retry(&destination);
            return Err(StorageError::HashMismatch {
                expected: expected.to_string(),
                actual: format!("{}:{actual}", expected.algorithm),
            });
        }
        let size = launcher_utils::file_size(&destination)?;
        self.journal.files = self.journal.files.saturating_add(1);
        self.journal.bytes = self.journal.bytes.saturating_add(size);
        self.journal.updated_at = now_unix();
        write_journal(&self.dir, &self.journal)?;

        Ok(StagedFile {
            relative: relative.to_path_buf(),
            path: destination,
            size,
            sha256: hash,
        })
    }

    /// Upsert one named journal step.
    pub fn record_step(
        &mut self,
        name: impl Into<String>,
        state: StepState,
        detail: Option<String>,
    ) -> Result<(), StorageError> {
        let name = name.into();
        let now = now_unix();
        if let Some(step) = self.journal.steps.iter_mut().find(|step| step.name == name) {
            step.state = state;
            step.detail = detail;
            step.updated_at = now;
        } else {
            self.journal.steps.push(TransactionStep {
                name,
                state,
                detail,
                updated_at: now,
            });
        }
        self.journal.updated_at = now;
        write_journal(&self.dir, &self.journal)
    }

    /// Commit the staged tree.
    ///
    /// The generation directory is renamed into place first, then the pointer
    /// and the database rows are written inside one SQLite transaction. If the
    /// database rejects the write, the pointer is restored and the generation
    /// directory is removed; the previous generation stays live.
    pub async fn commit(&mut self) -> Result<CommitOutcome, StorageError> {
        self.require_state(TransactionState::Staging)?;
        self.record_step("commit", StepState::Running, None)?;

        let root = self.journal.target_root.clone();
        let generations = root.join(GENERATIONS_DIR);
        create_dir_all(&generations)?;
        let generation_dir = generation_dir(&generations, self.journal.generation);
        let previous = read_active_generation(&root)?;
        let previous_generation = previous.as_ref().map_or(0, |pointer| pointer.generation);

        self.journal.state = TransactionState::Committing;
        self.journal.updated_at = now_unix();
        write_journal(&self.dir, &self.journal)?;

        fs::rename(&self.staging, &generation_dir).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                StorageError::Conflict {
                    path: generation_dir.clone(),
                    reason: "generation directory already exists".to_owned(),
                }
            } else {
                StorageError::io(&generation_dir, error)
            }
        })?;

        let pointer_path = active_generation_path(&root);
        let pointer = ActiveGeneration {
            schema_version: JOURNAL_SCHEMA_VERSION,
            generation: self.journal.generation,
            installation_id: self.journal.installation_id.clone(),
            transaction_id: self.journal.id.clone(),
            committed_at: now_unix(),
        };
        let id = self.journal.id.clone();
        let installation = self.journal.installation_id.clone();
        let instance = self.journal.instance_id.clone();
        let generation =
            i64::try_from(self.journal.generation).map_err(|_| StorageError::Corrupt {
                path: generation_dir.clone(),
                reason: "generation does not fit in sqlite integer".to_owned(),
            })?;
        let now = now_unix();
        let pointer_clone = pointer.clone();
        let pointer_path_clone = pointer_path.clone();

        let db_result = self
            .manager
            .database
            .transaction(move |tx| {
                atomic_write_json(&pointer_path_clone, &pointer_clone)
                    .map_err(DbErrorShim::utils)?;
                tx.execute(
                    "UPDATE installation_transactions SET state = 'committed', finished_at = ?2, error = NULL WHERE id = ?1",
                    (id.as_str(), now),
                )?;
                tx.execute(
                    "UPDATE installations SET state = 'committed', updated_at = ?2, finished_at = ?2, error = NULL WHERE id = ?1",
                    (installation.as_str(), now),
                )?;
                if let Some(instance) = instance.as_deref() {
                    tx.execute(
                        "UPDATE instances SET state = 'ready', generation = ?2, updated_at = ?3 WHERE id = ?1",
                        (instance, generation, now),
                    )?;
                    tx.execute(
                        "INSERT INTO instance_installations (instance_id, installation_id, generation, status, updated_at, committed_at, error)
                         VALUES (?1, ?2, ?3, 'committed', ?4, ?4, NULL)
                         ON CONFLICT (instance_id) DO UPDATE SET
                            installation_id = excluded.installation_id,
                            generation = excluded.generation,
                            status = excluded.status,
                            updated_at = excluded.updated_at,
                            committed_at = excluded.committed_at,
                            error = NULL",
                        (instance, installation.as_str(), generation, now),
                    )?;
                }
                Ok(())
            })
            .await;

        if let Err(error) = db_result {
            // the rename is done; undo the visible part, keep the previous tree
            restore_pointer(&root, previous.as_ref());
            if generation_dir.is_dir() && !generation_is_live(&root, self.journal.generation) {
                let _ = remove_dir_all_retry(&generation_dir);
            }
            self.journal.state = TransactionState::RollingBack;
            self.journal.error = Some(error.to_string());
            self.journal.updated_at = now_unix();
            let _ = write_journal(&self.dir, &self.journal);
            return Err(StorageError::Database(error));
        }

        self.journal.state = TransactionState::Committed;
        self.journal.error = None;
        self.journal.updated_at = now_unix();
        let _ = self.record_step("commit", StepState::Completed, None);
        self.finished = true;
        self.lock = None;
        let _ = remove_dir_all_retry(&self.dir);

        let outcome = CommitOutcome {
            generation: self.journal.generation,
            previous_generation,
            generation_dir: generation_dir.clone(),
            files: self.journal.files,
            bytes: self.journal.bytes,
        };
        tracing::info!(
            installation = %self.journal.installation_id,
            transaction = %self.journal.id,
            generation = outcome.generation,
            previous_generation,
            files = outcome.files,
            bytes = outcome.bytes,
            "installation generation committed"
        );
        Ok(outcome)
    }

    /// Throw the staging tree away and mark the transaction rolled back.
    pub async fn rollback(&mut self) -> Result<(), StorageError> {
        self.finish(TransactionState::RolledBack).await
    }

    /// Cancel before commit. Same cleanup as rollback, different journal state.
    pub async fn cancel(&mut self) -> Result<(), StorageError> {
        self.finish(TransactionState::Cancelled).await
    }

    async fn finish(&mut self, terminal: TransactionState) -> Result<(), StorageError> {
        if self.finished {
            return Ok(());
        }
        if self.journal.state == TransactionState::Committed {
            return Err(StorageError::Conflict {
                path: self.dir.clone(),
                reason: "a committed generation cannot be rolled back through its transaction"
                    .to_owned(),
            });
        }

        self.journal.state = TransactionState::RollingBack;
        self.journal.updated_at = now_unix();
        write_journal(&self.dir, &self.journal)?;
        let _ = remove_dir_all_retry(&self.staging);
        let generation_dir = generation_dir(
            &self.journal.target_root.join(GENERATIONS_DIR),
            self.journal.generation,
        );
        if generation_dir.is_dir()
            && !generation_is_live(&self.journal.target_root, self.journal.generation)
        {
            let _ = remove_dir_all_retry(&generation_dir);
        }

        let id = self.journal.id.clone();
        let installation = self.journal.installation_id.clone();
        let instance = self.journal.instance_id.clone();
        let generation = i64::try_from(self.journal.generation).unwrap_or(i64::MAX);
        let now = now_unix();
        let state_text = terminal.as_str().to_owned();
        let state_for_db = state_text.clone();
        self.manager
            .database
            .transaction(move |tx| {
                tx.execute(
                    "UPDATE installation_transactions SET state = ?2, finished_at = ?3, error = NULL WHERE id = ?1",
                    (id, state_for_db.as_str(), now),
                )?;
                tx.execute(
                    "UPDATE installations SET state = ?2, updated_at = ?3, finished_at = ?3 WHERE id = ?1 AND state IN ('running', 'paused')",
                    (installation, state_for_db.as_str(), now),
                )?;
                if let Some(instance) = instance {
                    tx.execute(
                        "UPDATE instance_installations SET status = ?3, updated_at = ?4 WHERE instance_id = ?1 AND generation = ?2",
                        (instance, generation, state_for_db.as_str(), now),
                    )?;
                }
                Ok(())
            })
            .await?;

        self.journal.state = terminal;
        self.journal.updated_at = now;
        let _ = write_journal(&self.dir, &self.journal);
        self.finished = true;
        self.lock = None;
        let _ = remove_dir_all_retry(&self.dir);
        tracing::info!(
            installation = %self.journal.installation_id,
            transaction = %self.journal.id,
            generation = self.journal.generation,
            state = terminal.as_str(),
            "installation transaction closed without commit"
        );
        Ok(())
    }

    fn require_state(&self, expected: TransactionState) -> Result<(), StorageError> {
        if self.journal.state != expected {
            return Err(StorageError::Conflict {
                path: self.dir.clone(),
                reason: format!(
                    "transaction is {}, expected {}",
                    self.journal.state.as_str(),
                    expected.as_str()
                ),
            });
        }
        Ok(())
    }
}

impl Drop for InstallTransaction {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // best-effort: remove the non-visible parts now, leave the directory so
        // recovery can still update the database row after a hard drop
        if matches!(
            self.journal.state,
            TransactionState::Staging | TransactionState::Committing
        ) {
            let _ = remove_dir_all_retry(&self.staging);
            let generation_dir = generation_dir(
                &self.journal.target_root.join(GENERATIONS_DIR),
                self.journal.generation,
            );
            if generation_dir.is_dir()
                && !generation_is_live(&self.journal.target_root, self.journal.generation)
            {
                let _ = remove_dir_all_retry(&generation_dir);
            }
            self.journal.state = TransactionState::RolledBack;
            self.journal.updated_at = now_unix();
            let _ = write_journal(&self.dir, &self.journal);
        }
    }
}

/// Path of the live generation pointer for an instance root.
pub fn active_generation_path(root: impl AsRef<Path>) -> PathBuf {
    root.as_ref().join(ACTIVE_GENERATION_FILE)
}

/// Read the live generation pointer, tolerating a missing file.
pub fn read_active_generation(
    root: impl AsRef<Path>,
) -> Result<Option<ActiveGeneration>, StorageError> {
    let path = active_generation_path(root);
    if !path.is_file() {
        return Ok(None);
    }
    let pointer: ActiveGeneration = read_json(&path).map_err(|error| StorageError::Corrupt {
        path: path.clone(),
        reason: error.to_string(),
    })?;
    if pointer.schema_version != JOURNAL_SCHEMA_VERSION || pointer.generation == 0 {
        return Err(StorageError::Corrupt {
            path,
            reason: "active generation pointer is invalid".to_owned(),
        });
    }
    Ok(Some(pointer))
}

/// Directory of one immutable generation.
pub fn generation_dir_path(root: impl AsRef<Path>, generation: u64) -> PathBuf {
    generation_dir(&root.as_ref().join(GENERATIONS_DIR), generation)
}

fn generation_dir(generations: &Path, generation: u64) -> PathBuf {
    generations.join(generation.to_string())
}

fn transaction_lock_path(root: &Path, installation: &str) -> PathBuf {
    root.join(crate::maintenance::LOCKS_DIR)
        .join("transactions")
        .join(format!("{installation}.lock"))
}

fn write_journal(dir: &Path, journal: &TransactionJournal) -> Result<(), StorageError> {
    let path = dir.join(JOURNAL_FILE);
    atomic_write_json(&path, journal).map_err(|error| StorageError::Corrupt {
        path,
        reason: format!("could not write journal: {error}"),
    })
}

fn load_journal(root: &Path, path: &Path) -> Result<TransactionJournal, StorageError> {
    let journal: TransactionJournal = read_json(path).map_err(|error| StorageError::Corrupt {
        path: path.to_path_buf(),
        reason: error.to_string(),
    })?;
    if journal.schema_version != JOURNAL_SCHEMA_VERSION {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            reason: format!("unsupported journal schema {}", journal.schema_version),
        });
    }
    if journal.target_root != root {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            reason: "journal belongs to another instance root".to_owned(),
        });
    }
    validate_token("installation id", &journal.installation_id, MAX_TOKEN_LEN)?;
    if journal.generation == 0 {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            reason: "journal generation is zero".to_owned(),
        });
    }
    Ok(journal)
}

fn journal_paths(root: &Path) -> Result<Vec<PathBuf>, StorageError> {
    let transactions = root.join(TRANSACTIONS_DIR);
    if !transactions.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    collect_journals(&transactions, 0, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_journals(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> Result<(), StorageError> {
    if depth > 4 {
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(StorageError::io(dir, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| StorageError::io(dir, error))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| StorageError::io(&path, error))?;
        if file_type.is_dir() {
            collect_journals(&path, depth + 1, out)?;
        } else if file_type.is_file() && entry.file_name().to_string_lossy() == JOURNAL_FILE {
            out.push(path);
        }
    }
    Ok(())
}

fn generation_is_live(root: &Path, generation: u64) -> bool {
    read_active_generation(root)
        .ok()
        .flatten()
        .is_some_and(|pointer| pointer.generation == generation)
}

fn write_pointer(
    root: &Path,
    journal: &TransactionJournal,
    committed_at: i64,
) -> Result<(), StorageError> {
    let pointer = ActiveGeneration {
        schema_version: JOURNAL_SCHEMA_VERSION,
        generation: journal.generation,
        installation_id: journal.installation_id.clone(),
        transaction_id: journal.id.clone(),
        committed_at,
    };
    atomic_write_json(active_generation_path(root), &pointer).map_err(|error| {
        StorageError::Corrupt {
            path: active_generation_path(root),
            reason: error.to_string(),
        }
    })
}

fn restore_pointer(root: &Path, previous: Option<&ActiveGeneration>) {
    let path = active_generation_path(root);
    match previous {
        Some(pointer) => {
            let _ = atomic_write_json(&path, pointer);
        }
        None => {
            let _ = remove_file_retry(&path);
        }
    }
}

fn corrupt_entry(path: &Path, journal: &TransactionJournal, detail: String) -> RecoveryEntry {
    RecoveryEntry {
        journal_path: path.to_path_buf(),
        transaction_id: Some(journal.id.clone()),
        installation_id: Some(journal.installation_id.clone()),
        generation: Some(journal.generation),
        action: RecoveryAction::Corrupt,
        detail,
    }
}

fn report_orphan_staging(root: &Path) -> Vec<RecoveryEntry> {
    let transactions = root.join(TRANSACTIONS_DIR);
    let mut out = Vec::new();
    let Ok(installations) = fs::read_dir(&transactions) else {
        return out;
    };
    for installation in installations.flatten() {
        if !installation.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(installation.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let tx_dir = entry.path();
            if tx_dir.join(JOURNAL_FILE).exists() {
                continue;
            }
            let mut unexpected = false;
            if let Ok(children) = fs::read_dir(&tx_dir) {
                for child in children.flatten() {
                    if child.file_name().to_string_lossy() != "staging" {
                        unexpected = true;
                    }
                }
            }
            if unexpected {
                out.push(RecoveryEntry {
                    journal_path: tx_dir.clone(),
                    transaction_id: None,
                    installation_id: None,
                    generation: None,
                    action: RecoveryAction::Corrupt,
                    detail: "transaction directory has no journal and unknown files".to_owned(),
                });
            } else {
                let _ = remove_dir_all_retry(&tx_dir);
                out.push(RecoveryEntry {
                    journal_path: tx_dir,
                    transaction_id: None,
                    installation_id: None,
                    generation: None,
                    action: RecoveryAction::RemovedOrphanStaging,
                    detail: "staging was created before the journal and removed".to_owned(),
                });
            }
        }
    }
    out
}

fn report_orphan_generations(
    root: &Path,
    pointer: Option<&ActiveGeneration>,
    referenced: &[u64],
) -> Vec<RecoveryEntry> {
    let generations = root.join(GENERATIONS_DIR);
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(&generations) else {
        return out;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(generation) = name.parse::<u64>() else {
            continue;
        };
        let live = pointer.is_some_and(|pointer| pointer.generation == generation);
        if live || referenced.contains(&generation) {
            continue;
        }
        out.push(RecoveryEntry {
            journal_path: PathBuf::new(),
            transaction_id: None,
            installation_id: None,
            generation: Some(generation),
            action: RecoveryAction::OrphanGeneration,
            detail: format!(
                "generation {} has no journal and is not live; left in place",
                generation
            ),
        });
    }
    out
}

async fn lock_registry(registry: &RegistryMap, key: String) -> OwnedMutexGuard<()> {
    let lock = {
        let mut map = registry.lock().await;
        map.retain(|_, value| Arc::strong_count(value) > 1);
        Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
    };
    lock.lock_owned().await
}

// A tiny bridge so the filesystem write inside the DB transaction can use the
// same `DbError` return type without leaking `launcher-utils` into that module.
struct DbErrorShim;

impl DbErrorShim {
    fn utils(error: launcher_utils::UtilsError) -> launcher_db::DbError {
        launcher_db::DbError::Io(std::io::Error::other(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_db::{InstallationRecord, InstallationState, InstanceRecord, InstanceState};

    const INSTALL: &str = "install-1";
    const INSTANCE: &str = "survival";

    async fn seeded() -> (Database, TransactionManager, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::open_in_memory().expect("db");
        let now = now_unix();
        db.instances()
            .insert(&InstanceRecord {
                id: INSTANCE.to_owned(),
                name: "Survival".to_owned(),
                game_version: "1.21.1".to_owned(),
                game_channel: "release".to_owned(),
                loader_id: None,
                loader_version: None,
                state: InstanceState::Installing,
                generation: 0,
                created_at: now,
                updated_at: now,
                last_played_at: None,
            })
            .await
            .expect("instance");
        db.installations()
            .insert(&InstallationRecord {
                id: INSTALL.to_owned(),
                instance_id: Some(INSTANCE.to_owned()),
                kind: "vanilla".to_owned(),
                game_version: "1.21.1".to_owned(),
                loader_id: None,
                loader_version: None,
                state: InstallationState::Running,
                generation: 1,
                plan_json: None,
                staging_path: None,
                created_at: now,
                updated_at: now,
                started_at: Some(now),
                finished_at: None,
                error: None,
            })
            .await
            .expect("installation");
        (db.clone(), TransactionManager::new(db), dir)
    }

    fn spec(root: &Path, generation: u64) -> TransactionSpec {
        TransactionSpec {
            installation_id: INSTALL.to_owned(),
            instance_id: Some(INSTANCE.to_owned()),
            generation,
            root: root.to_path_buf(),
        }
    }

    #[tokio::test]
    async fn commit_makes_generation_two_live() {
        let (db, manager, dir) = seeded().await;
        let root = dir.path().join("instances/survival");
        let source = dir.path().join("payload.jar");
        std::fs::write(&source, b"jar bytes").expect("write");

        let mut tx = manager.begin(spec(&root, 1)).await.expect("begin");
        tx.stage_file("mods/a.jar", &source).await.expect("stage");
        assert!(tx.staging_dir().join("mods/a.jar").is_file());
        let outcome = tx.commit().await.expect("commit");

        assert_eq!(outcome.generation, 1);
        assert_eq!(outcome.files, 1);
        assert!(outcome.generation_dir.join("mods/a.jar").is_file());
        let pointer = read_active_generation(&root)
            .expect("pointer")
            .expect("some");
        assert_eq!(pointer.generation, 1);
        let row = db
            .instances()
            .get(INSTANCE)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(row.generation, 1);
        assert_eq!(row.state, InstanceState::Ready);
    }

    #[tokio::test]
    async fn rollback_and_cancel_remove_staging() {
        let (_, manager, dir) = seeded().await;
        let root = dir.path().join("instances/survival");
        let source = dir.path().join("payload.bin");
        std::fs::write(&source, b"x").expect("write");

        let mut first = manager.begin(spec(&root, 1)).await.expect("begin");
        first.stage_file("a", &source).await.expect("stage");
        first.rollback().await.expect("rollback");
        assert!(!first.staging_dir().exists());
        assert!(!root.join(GENERATIONS_DIR).join("1").exists());

        let mut second = manager.begin(spec(&root, 2)).await.expect("begin");
        second.stage_file("b", &source).await.expect("stage");
        second.cancel().await.expect("cancel");
        assert!(!root.join(GENERATIONS_DIR).join("2").exists());
    }

    #[tokio::test]
    async fn table_validation_rejects_traversal() {
        let (_, manager, dir) = seeded().await;
        let root = dir.path().join("instances/survival");
        let source = dir.path().join("payload.bin");
        std::fs::write(&source, b"x").expect("write");
        let mut tx = manager.begin(spec(&root, 1)).await.expect("begin");

        let error = tx
            .stage_file_verified("../escape", &source, None)
            .await
            .expect_err("traversal");
        assert!(matches!(error, StorageError::InvalidPath { .. }));

        let bad = TransactionSpec {
            installation_id: "../bad".to_owned(),
            ..spec(&root, 2)
        };
        assert!(manager.begin(bad).await.is_err());
    }

    #[tokio::test]
    async fn a_second_open_transaction_for_the_same_installation_is_locked() {
        let (_, manager, dir) = seeded().await;
        let root = dir.path().join("instances/survival");
        let _first = manager.begin(spec(&root, 1)).await.expect("begin");
        let error = match manager.begin(spec(&root, 2)).await {
            Ok(_) => panic!("second begin must be locked"),
            Err(error) => error,
        };
        assert!(matches!(error, StorageError::Locked { .. }));
    }

    fn manual_journal(root: &Path, state: TransactionState) -> TransactionJournal {
        let now = now_unix();
        TransactionJournal {
            schema_version: JOURNAL_SCHEMA_VERSION,
            id: "dead-tx".to_owned(),
            installation_id: INSTALL.to_owned(),
            instance_id: Some(INSTANCE.to_owned()),
            generation: 1,
            target_root: root.to_path_buf(),
            state,
            steps: Vec::new(),
            files: 1,
            bytes: 4,
            created_at: now,
            updated_at: now,
            error: None,
        }
    }

    #[tokio::test]
    async fn recovery_rolls_back_partial_staging() {
        let (_, manager, dir) = seeded().await;
        let root = dir.path().join("instances/survival");
        let tx_dir = root.join(TRANSACTIONS_DIR).join(INSTALL).join("g1-dead");
        let staging = tx_dir.join("staging");
        std::fs::create_dir_all(&staging).expect("staging");
        std::fs::write(staging.join("half.jar"), b"half").expect("partial");
        let journal = manual_journal(&root, TransactionState::Staging);
        atomic_write_json(tx_dir.join(JOURNAL_FILE), &journal).expect("journal");

        let report = manager.recover_root(&root).await.expect("recover");
        assert_eq!(report.count(RecoveryAction::RolledBack), 1);
        assert!(!tx_dir.exists());
        assert!(!root.join(GENERATIONS_DIR).join("1").exists());
    }

    #[tokio::test]
    async fn recovery_finishes_a_committing_generation() {
        let (_, manager, dir) = seeded().await;
        let root = dir.path().join("instances/survival");
        let tx_dir = root.join(TRANSACTIONS_DIR).join(INSTALL).join("g1-dead");
        std::fs::create_dir_all(&tx_dir).expect("tx");
        let generation = root.join(GENERATIONS_DIR).join("1");
        std::fs::create_dir_all(&generation).expect("generation");
        std::fs::write(generation.join("complete.jar"), b"done").expect("file");
        let journal = manual_journal(&root, TransactionState::Committing);
        atomic_write_json(tx_dir.join(JOURNAL_FILE), &journal).expect("journal");

        let report = manager.recover_root(&root).await.expect("recover");
        assert_eq!(report.count(RecoveryAction::Completed), 1);
        let pointer = read_active_generation(&root)
            .expect("pointer")
            .expect("some");
        assert_eq!(pointer.generation, 1);
        assert!(generation.join("complete.jar").is_file());
    }

    #[tokio::test]
    async fn commit_restores_previous_generation_on_database_conflict() {
        let (db, manager, dir) = seeded().await;
        let root = dir.path().join("instances/survival");
        let source = dir.path().join("payload.bin");
        std::fs::write(&source, b"first").expect("write");

        let mut first = manager.begin(spec(&root, 1)).await.expect("begin");
        first.stage_file("a", &source).await.expect("stage");
        first.commit().await.expect("first commit");

        // force a database rejection after the pointer write so the commit
        // compensation path actually runs
        db.call(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_commit BEFORE UPDATE ON installation_transactions
                 WHEN NEW.state = 'committed'
                 BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )?;
            Ok(())
        })
        .await
        .expect("trigger");

        let mut second = manager.begin(spec(&root, 2)).await.expect("begin");
        second.stage_file("b", &source).await.expect("stage");
        let error = second.commit().await.expect_err("commit must fail");
        assert!(matches!(error, StorageError::Database(_)));
        let pointer = read_active_generation(&root)
            .expect("pointer")
            .expect("some");
        assert_eq!(pointer.generation, 1, "previous pointer restored");
        assert!(!root.join(GENERATIONS_DIR).join("2").exists());
    }
}
