//! Durable processor progress.
//!
//! The journal is a small JSON file under the staging root. It is an
//! optimization and a crash aid, not a source of truth: if it is missing or
//! corrupt the engine reruns processors and re-verifies their declared outputs.
//! A completed processor with no declared outputs (NeoForge) can only be
//! skipped because the journal says it finished.

use std::path::Path;

use serde::{Deserialize, Serialize};

use launcher_utils::{atomic_write_json, read_json};

use super::error::ProcessorError;

/// Schema version of the journal document.
pub(super) const JOURNAL_SCHEMA_VERSION: u32 = 1;

/// One processor's last known result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JournalEntry {
    /// Position in the installer's processor array.
    pub index: usize,
    /// Main class that ran.
    pub main_class: String,
    /// Terminal state.
    pub status: JournalStatus,
    /// Outputs as declared by the installer.
    #[serde(default)]
    pub outputs: Vec<JournalOutput>,
    /// How long it took.
    pub duration_ms: u64,
    /// Exit code, when known.
    #[serde(default)]
    pub exit_code: Option<i32>,
}

/// Terminal journal state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum JournalStatus {
    /// Ran and its outputs verified.
    Completed,
    /// Outputs already existed and verified, so it was skipped.
    Skipped,
    /// Ran and failed (kept for diagnostics; the engine reruns it).
    Failed,
}

/// One verified output recorded in the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JournalOutput {
    /// Absolute path under staging.
    pub path: String,
    /// SHA-1 that was verified.
    pub sha1: String,
}

/// Whole journal document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProcessorJournal {
    /// Schema version.
    pub schema_version: u32,
    /// Entries in execution order.
    #[serde(default)]
    pub processors: Vec<JournalEntry>,
}

impl Default for ProcessorJournal {
    fn default() -> Self {
        Self {
            schema_version: JOURNAL_SCHEMA_VERSION,
            processors: Vec::new(),
        }
    }
}

impl ProcessorJournal {
    /// Last entry for one processor index.
    pub fn entry(&self, index: usize) -> Option<&JournalEntry> {
        self.processors.iter().find(|entry| entry.index == index)
    }

    /// Insert or replace one entry.
    pub fn record(&mut self, entry: JournalEntry) {
        match self
            .processors
            .iter_mut()
            .find(|existing| existing.index == entry.index)
        {
            Some(existing) => *existing = entry,
            None => self.processors.push(entry),
        }
        self.processors.sort_by_key(|entry| entry.index);
    }
}

/// Load a journal, treating missing or corrupt files as empty.
pub(super) fn load(path: &Path) -> ProcessorJournal {
    if !path.is_file() {
        return ProcessorJournal::default();
    }
    match read_json::<ProcessorJournal>(path) {
        Ok(journal) if journal.schema_version == JOURNAL_SCHEMA_VERSION => journal,
        Ok(_) => {
            tracing::warn!(path = %path.display(), "processor journal has an unknown schema; rerunning");
            ProcessorJournal::default()
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), error = %error, "processor journal is unreadable; rerunning");
            ProcessorJournal::default()
        }
    }
}

/// Write the journal atomically.
pub(super) async fn save(path: &Path, journal: &ProcessorJournal) -> Result<(), ProcessorError> {
    let owned_path = path.to_path_buf();
    let owned_journal = journal.clone();
    tokio::task::spawn_blocking(move || atomic_write_json(&owned_path, &owned_journal))
        .await
        .map_err(|error| ProcessorError::Journal {
            path: path.display().to_string(),
            message: error.to_string(),
        })?
        .map_err(|error| ProcessorError::Journal {
            path: path.display().to_string(),
            message: error.to_string(),
        })
}
