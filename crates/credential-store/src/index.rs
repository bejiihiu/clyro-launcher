//! The non-secret metadata index.
//!
//! The OS credential store cannot enumerate its entries, so the UI cannot ask it "which
//! credentials exist?". This index answers that question. It holds ids and timestamps and
//! nothing else: no token, no key, no password. It is a cache of what the manager has
//! written, so a credential created by another tool will not show up here.
//!
//! Writes go through `launcher-utils` atomic JSON, so a crash cannot leave a half-written
//! index behind.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use launcher_utils::{Timestamp, UtilsError, atomic_write_json, read_json};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::error::CredentialError;
use crate::id::CredentialId;

const INDEX_VERSION: u32 = 1;
const INDEX_FILE: &str = "index.json";
const INDEX_DIR: &str = "credentials";

/// Default location of the index inside the launcher data directory.
pub fn default_index_path() -> Result<PathBuf, CredentialError> {
    let root = launcher_utils::default_data_root().map_err(|_| CredentialError::IndexPath)?;
    Ok(root.join(INDEX_DIR).join(INDEX_FILE))
}

/// Non-secret facts about one stored credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialMetadata {
    id: CredentialId,
    created_at: Timestamp,
    updated_at: Timestamp,
    expires_at: Option<Timestamp>,
}

impl CredentialMetadata {
    /// The credential this metadata describes.
    pub fn id(&self) -> &CredentialId {
        &self.id
    }

    /// The provider slug, copied from the id for UI convenience.
    pub fn provider(&self) -> &str {
        self.id.provider()
    }

    /// The account, when the kind has one.
    pub fn account(&self) -> Option<&str> {
        self.id.account()
    }

    /// When the credential was first stored.
    pub fn created_at(&self) -> Timestamp {
        self.created_at
    }

    /// When the secret last changed (rotation time).
    pub fn updated_at(&self) -> Timestamp {
        self.updated_at
    }

    /// When the token expires, if the caller told us.
    pub fn expires_at(&self) -> Option<Timestamp> {
        self.expires_at
    }

    /// Whether `now` is past the recorded expiry.
    pub fn is_expired(&self, now: Timestamp) -> bool {
        self.expires_at.is_some_and(|expiry| now >= expiry)
    }
}

/// The on-disk document. Kept private: the wire shape is an implementation detail.
#[derive(Debug, Serialize, Deserialize)]
struct IndexFile {
    version: u32,
    #[serde(default)]
    entries: Vec<IndexEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct IndexEntry {
    id: String,
    created_at: Timestamp,
    updated_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Default)]
struct IndexState {
    entries: BTreeMap<CredentialId, CredentialMetadata>,
}

/// The metadata index bound to one file.
///
/// Cloning is not supported on purpose: one manager owns one index, and all mutations go
/// through the same mutex so writes cannot interleave.
#[derive(Debug)]
pub struct CredentialIndex {
    path: PathBuf,
    state: Mutex<IndexState>,
}

impl CredentialIndex {
    /// Opens (or creates) an index at `path`.
    ///
    /// A missing file is an empty index. A file that does not parse is reported as
    /// [`CredentialError::IndexCorrupt`] instead of being silently replaced: the operator
    /// gets a chance to inspect it, and the store itself still works through `get`.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, CredentialError> {
        let path = path.into();
        let state = load(&path)?;
        Ok(Self {
            path,
            state: Mutex::new(state),
        })
    }

    /// Where this index is written.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// All metadata, ordered by id.
    pub async fn entries(&self) -> Vec<CredentialMetadata> {
        let state = self.state.lock().await;
        state.entries.values().cloned().collect()
    }

    /// Metadata for ids that start with `prefix`, ordered by id.
    pub async fn list(&self, prefix: &str) -> Vec<CredentialMetadata> {
        let state = self.state.lock().await;
        state
            .entries
            .values()
            .filter(|metadata| metadata.id.to_string().starts_with(prefix))
            .cloned()
            .collect()
    }

    /// Metadata for one id.
    pub async fn get(&self, id: &CredentialId) -> Option<CredentialMetadata> {
        let state = self.state.lock().await;
        state.entries.get(id).cloned()
    }

    /// Ids recorded for one provider/account pair.
    pub async fn ids_for_account(&self, provider: &str, account: &str) -> Vec<CredentialId> {
        let state = self.state.lock().await;
        state
            .entries
            .values()
            .filter(|metadata| {
                metadata.id.provider() == provider && metadata.id.account() == Some(account)
            })
            .map(|metadata| metadata.id.clone())
            .collect()
    }

    /// Inserts or updates one entry, preserving `created_at`.
    ///
    /// If the write fails the in-memory state is rolled back, so the index never claims a
    /// credential the file does not contain.
    pub async fn upsert(
        &self,
        id: &CredentialId,
        now: Timestamp,
        expires_at: Option<Timestamp>,
    ) -> Result<CredentialMetadata, CredentialError> {
        let mut state = self.state.lock().await;
        let previous = state.clone();
        let created_at = match state.entries.get(id) {
            Some(metadata) => metadata.created_at,
            None => now,
        };
        let metadata = CredentialMetadata {
            id: id.clone(),
            created_at,
            updated_at: now,
            expires_at,
        };
        state.entries.insert(id.clone(), metadata.clone());
        if let Err(error) = save(&self.path, &state) {
            *state = previous;
            return Err(error);
        }
        Ok(metadata)
    }

    /// Removes one entry.
    ///
    /// Returns whether the id was present. Missing ids are not an error.
    pub async fn remove(&self, id: &CredentialId) -> Result<bool, CredentialError> {
        let mut state = self.state.lock().await;
        let previous = state.clone();
        let removed = state.entries.remove(id).is_some();
        if !removed {
            return Ok(false);
        }
        if let Err(error) = save(&self.path, &state) {
            *state = previous;
            return Err(error);
        }
        Ok(true)
    }

    /// Checks that the index file's directory can be created and read.
    pub async fn health_check(&self) -> Result<(), CredentialError> {
        let parent = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        launcher_utils::create_dir_all(parent).map_err(|_| CredentialError::IndexWrite)
    }
}

fn load(path: &Path) -> Result<IndexState, CredentialError> {
    let file = match read_json::<IndexFile>(path) {
        Ok(file) => file,
        Err(UtilsError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Ok(IndexState::default());
        }
        Err(UtilsError::Io { source, .. }) if source.kind() == ErrorKind::PermissionDenied => {
            return Err(CredentialError::Denied);
        }
        Err(UtilsError::Json { .. }) => return Err(CredentialError::IndexCorrupt),
        Err(_) => return Err(CredentialError::IndexRead),
    };

    if file.version != INDEX_VERSION {
        return Err(CredentialError::IndexCorrupt);
    }

    let mut state = IndexState::default();
    for entry in file.entries {
        let Ok(id) = CredentialId::parse(&entry.id) else {
            // a hand-edited file can contain junk; drop the entry and keep the rest
            tracing::warn!("dropping an invalid credential index entry");
            continue;
        };
        let metadata = CredentialMetadata {
            id: id.clone(),
            created_at: entry.created_at,
            updated_at: entry.updated_at,
            expires_at: entry.expires_at,
        };
        state.entries.insert(id, metadata);
    }
    Ok(state)
}

fn save(path: &Path, state: &IndexState) -> Result<(), CredentialError> {
    let file = IndexFile {
        version: INDEX_VERSION,
        entries: state
            .entries
            .values()
            .map(|metadata| IndexEntry {
                id: metadata.id.to_string(),
                created_at: metadata.created_at,
                updated_at: metadata.updated_at,
                expires_at: metadata.expires_at,
            })
            .collect(),
    };
    atomic_write_json(path, &file).map_err(|error| match error {
        UtilsError::Io { source, .. } if source.kind() == ErrorKind::PermissionDenied => {
            CredentialError::Denied
        }
        _ => CredentialError::IndexWrite,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> CredentialId {
        CredentialId::oauth("github", "alice").unwrap()
    }

    #[tokio::test]
    async fn missing_file_opens_empty() {
        let dir = tempfile::tempdir().unwrap();
        let index = CredentialIndex::open(dir.path().join("nested/index.json")).unwrap();
        assert!(index.entries().await.is_empty());
    }

    #[tokio::test]
    async fn upsert_preserves_created_at_and_bumps_updated_at() {
        let dir = tempfile::tempdir().unwrap();
        let index = CredentialIndex::open(dir.path().join("index.json")).unwrap();
        let key = id();

        let first = index
            .upsert(&key, Timestamp::from_unix(100), None)
            .await
            .unwrap();
        assert_eq!(first.created_at(), Timestamp::from_unix(100));
        assert_eq!(first.updated_at(), Timestamp::from_unix(100));

        let second = index
            .upsert(&key, Timestamp::from_unix(200), None)
            .await
            .unwrap();
        assert_eq!(second.created_at(), Timestamp::from_unix(100));
        assert_eq!(second.updated_at(), Timestamp::from_unix(200));
    }

    #[tokio::test]
    async fn written_file_never_contains_a_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let index = CredentialIndex::open(&path).unwrap();
        index
            .upsert(&id(), Timestamp::from_unix(100), None)
            .await
            .unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("oauth:github:alice"));
        assert!(text.contains("\"version\": 1"));
        assert!(!text.to_lowercase().contains("secret"));
        // the directory holds exactly the index: the temp file was renamed into place
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn entries_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let index = CredentialIndex::open(&path).unwrap();
        index
            .upsert(
                &id(),
                Timestamp::from_unix(100),
                Some(Timestamp::from_unix(900)),
            )
            .await
            .unwrap();

        let reopened = CredentialIndex::open(&path).unwrap();
        let entries = reopened.entries().await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id(), &id());
        assert_eq!(entries[0].expires_at(), Some(Timestamp::from_unix(900)));
        assert!(entries[0].is_expired(Timestamp::from_unix(1_000)));
        assert!(!entries[0].is_expired(Timestamp::from_unix(800)));
    }

    #[tokio::test]
    async fn list_and_account_lookup_filter() {
        let dir = tempfile::tempdir().unwrap();
        let index = CredentialIndex::open(dir.path().join("index.json")).unwrap();
        let alice = CredentialId::oauth("github", "alice").unwrap();
        let refresh = CredentialId::oauth_refresh("github", "alice").unwrap();
        let bob = CredentialId::oauth("gitlab", "bob").unwrap();
        let key = CredentialId::api_key("curseforge").unwrap();
        for id in [&alice, &refresh, &bob, &key] {
            index
                .upsert(id, Timestamp::from_unix(100), None)
                .await
                .unwrap();
        }

        assert_eq!(index.list("oauth:").await.len(), 2);
        assert_eq!(index.list("api_key:").await.len(), 1);
        assert_eq!(index.ids_for_account("github", "alice").await.len(), 2);
        assert_eq!(index.ids_for_account("gitlab", "bob").await, vec![bob]);
        assert!(index.ids_for_account("github", "nobody").await.is_empty());
    }

    #[tokio::test]
    async fn remove_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let index = CredentialIndex::open(dir.path().join("index.json")).unwrap();
        index
            .upsert(&id(), Timestamp::from_unix(100), None)
            .await
            .unwrap();
        assert!(index.remove(&id()).await.unwrap());
        assert!(!index.remove(&id()).await.unwrap());
        assert!(index.entries().await.is_empty());
    }

    #[tokio::test]
    async fn corrupt_file_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        std::fs::write(&path, b"{ this is not json").unwrap();
        assert!(matches!(
            CredentialIndex::open(&path),
            Err(CredentialError::IndexCorrupt)
        ));

        std::fs::write(&path, br#"{"version": 99, "entries": []}"#).unwrap();
        assert!(matches!(
            CredentialIndex::open(&path),
            Err(CredentialError::IndexCorrupt)
        ));
    }

    #[tokio::test]
    async fn invalid_entries_are_dropped_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        std::fs::write(
            &path,
            br#"{"version": 1, "entries": [
                {"id": "not a credential", "created_at": 1, "updated_at": 1},
                {"id": "api_key:modrinth", "created_at": 1, "updated_at": 2}
            ]}"#,
        )
        .unwrap();
        let index = CredentialIndex::open(&path).unwrap();
        let entries = index.entries().await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id().to_string(), "api_key:modrinth");
    }

    #[tokio::test]
    async fn concurrent_writes_do_not_lose_entries() {
        let dir = tempfile::tempdir().unwrap();
        let index =
            std::sync::Arc::new(CredentialIndex::open(dir.path().join("index.json")).unwrap());
        let mut handles = Vec::new();
        for n in 0..8 {
            let index = index.clone();
            handles.push(tokio::spawn(async move {
                let id = CredentialId::oauth("github", format!("user{n}")).unwrap();
                index
                    .upsert(&id, Timestamp::from_unix(100 + n), None)
                    .await
                    .unwrap();
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }
        assert_eq!(index.entries().await.len(), 8);
    }
}
