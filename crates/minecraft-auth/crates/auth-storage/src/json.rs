//! JSON metadata on disk, credentials elsewhere.
//!
//! The file holds exactly what is safe to read in a text editor: a version, the active
//! account id, and the account list. Tokens go through a [`SecretStore`]. Writes are
//! atomic-ish (temp file + rename) so a crash mid-save cannot leave half a JSON document
//! with your accounts gone.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use auth_core::{Account, AccountStorage, AuthError, StoredCredentials};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::secrets::SecretStore;
use crate::storage::{credentials_from_json, credentials_key, credentials_to_json};

/// Bump this when the on-disk shape changes in a way old launchers cannot read.
const METADATA_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct MetadataFile {
    version: u32,
    #[serde(default)]
    active_account: Option<Uuid>,
    #[serde(default)]
    accounts: Vec<Account>,
}

impl MetadataFile {
    fn empty() -> Self {
        Self {
            version: METADATA_VERSION,
            active_account: None,
            accounts: Vec::new(),
        }
    }
}

/// Accounts in a JSON file, credentials in a [`SecretStore`].
///
/// One instance is expected to live for the whole app; the internal mutex serializes
/// read-modify-write cycles so two tasks cannot clobber each other's `active_account`.
pub struct JsonFileStorage {
    path: PathBuf,
    secrets: Arc<dyn SecretStore>,
    gate: Mutex<()>,
}

impl JsonFileStorage {
    /// Creates a storage reading and writing `path`, with `secrets` holding the tokens.
    pub fn new(path: impl Into<PathBuf>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            path: path.into(),
            secrets,
            gate: Mutex::new(()),
        }
    }

    /// Makes sure the file and its parent directory exist.
    ///
    /// Safe to call more than once: an existing file is left untouched, so a second
    /// startup does not wipe the accounts added during the first one.
    pub async fn initialize(&self) -> Result<(), AuthError> {
        let _gate = self.gate.lock().await;

        if let Some(parent) = self.path.parent() {
            self.ensure_dir(parent).await?;
        }

        match tokio::fs::read(&self.path).await {
            Ok(bytes) => {
                // parse it, but do not rewrite: the file might have newer fields we ignore
                parse_metadata(&bytes).map(|_| ())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.write_metadata(&MetadataFile::empty()).await
            }
            Err(error) => Err(io_error("read metadata", &error)),
        }
    }

    /// Absolute-ish path this storage writes to.
    pub fn path(&self) -> &Path {
        &self.path
    }

    async fn ensure_dir(&self, parent: &Path) -> Result<(), AuthError> {
        if parent.as_os_str().is_empty() {
            return Ok(());
        }
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| io_error("create metadata directory", &error))
    }

    async fn load_metadata(&self) -> Result<MetadataFile, AuthError> {
        match tokio::fs::read(&self.path).await {
            Ok(bytes) => parse_metadata(&bytes),
            // no file yet = empty launcher; initialize() will create it on first save
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(MetadataFile::empty()),
            Err(error) => Err(io_error("read metadata", &error)),
        }
    }

    async fn write_metadata(&self, file: &MetadataFile) -> Result<(), AuthError> {
        if let Some(parent) = self.path.parent() {
            self.ensure_dir(parent).await?;
        }

        let bytes = serde_json::to_vec_pretty(file)
            .map_err(|_| AuthError::Storage("failed to serialize metadata".to_owned()))?;

        // temp file in the same directory: rename is atomic only within one filesystem
        let temp = self.temp_path();
        tokio::fs::write(&temp, &bytes)
            .await
            .map_err(|error| io_error("write metadata", &error))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let permissions = std::fs::Permissions::from_mode(0o600);
            if let Err(error) = tokio::fs::set_permissions(&temp, permissions).await {
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(io_error("set metadata permissions", &error));
            }
        }

        if let Err(error) = tokio::fs::rename(&temp, &self.path).await {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(io_error("replace metadata", &error));
        }

        Ok(())
    }

    fn temp_path(&self) -> PathBuf {
        let name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("accounts.json");
        // uuid suffix: two processes writing the same store should not share a temp file
        self.path
            .with_file_name(format!(".{name}.tmp-{}", Uuid::new_v4()))
    }

    async fn save_metadata(&self, update: impl FnOnce(&mut MetadataFile)) -> Result<(), AuthError> {
        let _gate = self.gate.lock().await;
        let mut file = self.load_metadata().await?;
        update(&mut file);
        self.write_metadata(&file).await
    }
}

impl fmt::Debug for JsonFileStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JsonFileStorage")
            .field("path", &self.path)
            .field("secrets", &"<secret store>")
            .finish()
    }
}

fn parse_metadata(bytes: &[u8]) -> Result<MetadataFile, AuthError> {
    let file: MetadataFile = serde_json::from_slice(bytes)
        .map_err(|_| AuthError::Storage("metadata file is malformed".to_owned()))?;

    if file.version != METADATA_VERSION {
        return Err(AuthError::Storage(format!(
            "unsupported metadata version {}",
            file.version
        )));
    }

    Ok(file)
}

fn io_error(what: &str, error: &std::io::Error) -> AuthError {
    // io errors do not quote file contents, so this is safe to surface
    AuthError::Storage(format!("failed to {what}: {error}"))
}

#[async_trait]
impl AccountStorage for JsonFileStorage {
    async fn list_accounts(&self) -> Result<Vec<Account>, AuthError> {
        Ok(self.load_metadata().await?.accounts)
    }

    async fn upsert_account(&self, account: &Account) -> Result<(), AuthError> {
        self.save_metadata(
            |file| match file.accounts.iter_mut().find(|it| it.id == account.id) {
                Some(slot) => *slot = account.clone(),
                None => file.accounts.push(account.clone()),
            },
        )
        .await
    }

    async fn remove_account(&self, id: Uuid) -> Result<(), AuthError> {
        self.save_metadata(|file| {
            file.accounts.retain(|account| account.id != id);
            if file.active_account == Some(id) {
                file.active_account = None;
            }
        })
        .await?;

        // metadata is gone first; a leftover secret is harmless, a dangling account is not
        self.secrets.delete(&credentials_key(id)).await
    }

    async fn load_credentials(&self, id: Uuid) -> Result<Option<StoredCredentials>, AuthError> {
        match self.secrets.get(&credentials_key(id)).await? {
            Some(raw) => credentials_from_json(&raw).map(Some),
            None => Ok(None),
        }
    }

    async fn save_credentials(
        &self,
        id: Uuid,
        credentials: &StoredCredentials,
    ) -> Result<(), AuthError> {
        let raw = credentials_to_json(credentials)?;
        self.secrets.set(&credentials_key(id), &raw).await
    }

    async fn delete_credentials(&self, id: Uuid) -> Result<(), AuthError> {
        self.secrets.delete(&credentials_key(id)).await
    }

    async fn active_account(&self) -> Result<Option<Uuid>, AuthError> {
        Ok(self.load_metadata().await?.active_account)
    }

    async fn set_active_account(&self, id: Option<Uuid>) -> Result<(), AuthError> {
        self.save_metadata(|file| file.active_account = id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::InMemorySecretStore;
    use auth_core::{
        AccountProvider, MicrosoftRefreshToken, MinecraftAccessToken, MinecraftProfile,
    };

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            // no tempfile crate: a uuid suffix is unique enough and cleans up by itself
            let path =
                std::env::temp_dir().join(format!("minecraft-auth-storage-{}", Uuid::new_v4()));
            Self { path }
        }

        fn file(&self) -> PathBuf {
            self.path.join("accounts.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn account(username: &str) -> Account {
        Account::new(
            AccountProvider::Offline,
            MinecraftProfile {
                uuid: Uuid::new_v4(),
                username: username.to_owned(),
                skin: None,
            },
        )
    }

    fn storage() -> (TempDir, JsonFileStorage) {
        let dir = TempDir::new();
        let secrets = Arc::new(InMemorySecretStore::new());
        let storage = JsonFileStorage::new(dir.file(), secrets);
        (dir, storage)
    }

    #[tokio::test]
    async fn initialize_creates_empty_file() {
        let (dir, storage) = storage();
        storage.initialize().await.unwrap();

        let raw = tokio::fs::read_to_string(dir.file()).await.unwrap();
        assert!(raw.contains("\"version\""));
        assert!(raw.contains("\"active_account\""));
        assert!(raw.contains("\"accounts\""));
        assert!(storage.list_accounts().await.unwrap().is_empty());
        assert!(storage.active_account().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn initialize_twice_keeps_existing_accounts() {
        let (_dir, storage) = storage();
        storage.initialize().await.unwrap();
        let steve = account("Steve");
        storage.upsert_account(&steve).await.unwrap();

        storage.initialize().await.unwrap();

        assert_eq!(storage.list_accounts().await.unwrap(), vec![steve]);
    }

    #[tokio::test]
    async fn json_roundtrip_survives_reopen() {
        let dir = TempDir::new();
        let secrets = Arc::new(InMemorySecretStore::new());
        let steve = account("Steve");

        {
            let storage = JsonFileStorage::new(dir.file(), secrets.clone());
            storage.initialize().await.unwrap();
            storage.upsert_account(&steve).await.unwrap();
            storage
                .save_credentials(
                    steve.id,
                    &StoredCredentials {
                        microsoft_refresh_token: Some(MicrosoftRefreshToken::new("refresh-value")),
                        minecraft_access_token: Some(MinecraftAccessToken::new("mc-value")),
                        minecraft_expires_at: Some(1_700_000_000),
                        xbox_user_hash: Some("uhs-value".to_owned()),
                    },
                )
                .await
                .unwrap();
            storage.set_active_account(Some(steve.id)).await.unwrap();
        }

        let reopened = JsonFileStorage::new(dir.file(), secrets);
        reopened.initialize().await.unwrap();

        assert_eq!(reopened.list_accounts().await.unwrap(), vec![steve.clone()]);
        assert_eq!(reopened.active_account().await.unwrap(), Some(steve.id));

        let credentials = reopened.load_credentials(steve.id).await.unwrap().unwrap();
        assert_eq!(
            credentials
                .minecraft_access_token
                .as_ref()
                .map(|t| t.expose()),
            Some("mc-value")
        );
        assert_eq!(credentials.minecraft_expires_at, Some(1_700_000_000));
        assert_eq!(credentials.xbox_user_hash.as_deref(), Some("uhs-value"));
    }

    #[tokio::test]
    async fn metadata_file_never_contains_tokens() {
        let (dir, storage) = storage();
        storage.initialize().await.unwrap();
        let steve = account("Steve");
        storage.upsert_account(&steve).await.unwrap();
        storage
            .save_credentials(
                steve.id,
                &StoredCredentials {
                    microsoft_refresh_token: Some(MicrosoftRefreshToken::new(
                        "very-secret-refresh",
                    )),
                    minecraft_access_token: Some(MinecraftAccessToken::new("very-secret-token")),
                    minecraft_expires_at: Some(1_700_000_000),
                    xbox_user_hash: Some("uhs".to_owned()),
                },
            )
            .await
            .unwrap();

        let raw = tokio::fs::read_to_string(dir.file()).await.unwrap();
        assert!(!raw.contains("very-secret"));
        assert!(!raw.contains("refresh_token"));
        assert!(raw.contains("Steve"));
    }

    #[tokio::test]
    async fn remove_account_clears_secrets_and_active() {
        let (_dir, storage) = storage();
        let steve = account("Steve");
        storage.upsert_account(&steve).await.unwrap();
        storage
            .save_credentials(steve.id, &StoredCredentials::default())
            .await
            .unwrap();
        storage.set_active_account(Some(steve.id)).await.unwrap();

        storage.remove_account(steve.id).await.unwrap();

        assert!(storage.list_accounts().await.unwrap().is_empty());
        assert!(storage.load_credentials(steve.id).await.unwrap().is_none());
        assert!(storage.active_account().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn remove_keeps_other_accounts() {
        let (_dir, storage) = storage();
        let steve = account("Steve");
        let alex = account("Alex");
        storage.upsert_account(&steve).await.unwrap();
        storage.upsert_account(&alex).await.unwrap();

        storage.remove_account(steve.id).await.unwrap();

        assert_eq!(storage.list_accounts().await.unwrap(), vec![alex]);
    }

    #[tokio::test]
    async fn upsert_replaces_by_id() {
        let (_dir, storage) = storage();
        let mut steve = account("Steve");
        storage.upsert_account(&steve).await.unwrap();

        steve.profile.username = "Steve2".to_owned();
        storage.upsert_account(&steve).await.unwrap();

        let accounts = storage.list_accounts().await.unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].profile.username, "Steve2");
    }

    #[tokio::test]
    async fn unknown_version_is_rejected() {
        let (dir, storage) = storage();
        storage.initialize().await.unwrap();

        let broken = "{\"version\":99,\"active_account\":null,\"accounts\":[]}";
        tokio::fs::create_dir_all(&dir.path).await.unwrap();
        tokio::fs::write(dir.file(), broken).await.unwrap();

        let error = storage.list_accounts().await.unwrap_err();
        assert!(matches!(error, AuthError::Storage(_)));
    }
}
