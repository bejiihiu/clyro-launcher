//! Integration tests for `JsonFileStorage`: metadata on disk, credentials elsewhere,
//! and the promise that the JSON file never learns what a token looks like.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use minecraft_auth::{
    Account, AccountProvider, AccountStorage, AuthManager, InMemorySecretStore, JsonFileStorage,
    LicenseStatus, MicrosoftRefreshToken, MinecraftAccessToken, MinecraftProfile, SecretStore,
    StoredCredentials,
};
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        // no tempfile crate in the workspace: a uuid suffix is unique enough
        Self {
            path: std::env::temp_dir().join(format!("minecraft-auth-it-{}", Uuid::new_v4())),
        }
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

fn secrets() -> Arc<dyn SecretStore> {
    Arc::new(InMemorySecretStore::new())
}

fn json_storage(path: &Path, secrets: Arc<dyn SecretStore>) -> JsonFileStorage {
    JsonFileStorage::new(path.to_path_buf(), secrets)
}

fn offline_account(username: &str) -> Account {
    Account::new(
        AccountProvider::Offline,
        MinecraftProfile {
            uuid: Uuid::new_v4(),
            username: username.to_owned(),
            skin: None,
        },
    )
}

fn credentials() -> StoredCredentials {
    StoredCredentials {
        microsoft_refresh_token: Some(MicrosoftRefreshToken::new(
            "REFRESH-TOKEN-MUST-NOT-LEAK-INTO-JSON",
        )),
        minecraft_access_token: Some(MinecraftAccessToken::new(
            "MC-TOKEN-MUST-NOT-LEAK-INTO-JSON",
        )),
        minecraft_expires_at: Some(1_700_000_000),
        xbox_user_hash: Some("UHS-MUST-STAY-IN-THE-SECRET-STORE".to_owned()),
    }
}

#[tokio::test]
async fn accounts_and_credentials_survive_a_restart() {
    let dir = TempDir::new();
    let secrets = secrets();
    let steve = offline_account("Steve");

    {
        let storage = json_storage(&dir.file(), secrets.clone());
        storage.initialize().await.unwrap();
        storage.upsert_account(&steve).await.unwrap();
        storage
            .save_credentials(steve.id, &credentials())
            .await
            .unwrap();
        storage.set_active_account(Some(steve.id)).await.unwrap();
    }

    // a new instance over the same path and secret store behaves like a fresh launch
    let reopened = json_storage(&dir.file(), secrets);
    reopened.initialize().await.unwrap();

    assert_eq!(reopened.list_accounts().await.unwrap(), vec![steve.clone()]);
    assert_eq!(reopened.active_account().await.unwrap(), Some(steve.id));

    let loaded = reopened.load_credentials(steve.id).await.unwrap().unwrap();
    assert_eq!(loaded.minecraft_expires_at, Some(1_700_000_000));
    assert_eq!(
        loaded
            .minecraft_access_token
            .as_ref()
            .map(|token| token.expose()),
        Some("MC-TOKEN-MUST-NOT-LEAK-INTO-JSON")
    );
    assert_eq!(
        loaded
            .microsoft_refresh_token
            .as_ref()
            .map(|token| token.expose()),
        Some("REFRESH-TOKEN-MUST-NOT-LEAK-INTO-JSON")
    );
}

#[tokio::test]
async fn the_metadata_file_contains_no_tokens_and_no_credentials() {
    let dir = TempDir::new();
    let secrets = secrets();
    let storage = json_storage(&dir.file(), secrets.clone());
    storage.initialize().await.unwrap();

    let steve = offline_account("Steve");
    storage.upsert_account(&steve).await.unwrap();
    storage
        .save_credentials(steve.id, &credentials())
        .await
        .unwrap();
    storage.set_active_account(Some(steve.id)).await.unwrap();

    let raw = tokio::fs::read_to_string(dir.file()).await.unwrap();

    // the account itself is there, readable in any text editor
    assert!(raw.contains("Steve"));
    assert!(raw.contains(&steve.id.to_string()));
    assert!(raw.contains("\"version\""));

    // ...and nothing that belongs to the secret store
    for marker in [
        "REFRESH-TOKEN-MUST-NOT-LEAK-INTO-JSON",
        "MC-TOKEN-MUST-NOT-LEAK-INTO-JSON",
        "UHS-MUST-STAY-IN-THE-SECRET-STORE",
        "refresh_token",
        "access_token",
    ] {
        assert!(!raw.contains(marker), "metadata file leaked {marker:?}");
    }

    // the credentials did go somewhere — just not into the file
    let stored = secrets
        .get(&format!("account:{}:credentials", steve.id))
        .await
        .unwrap();
    assert!(
        stored.is_some(),
        "credentials should live in the secret store"
    );
}

#[tokio::test]
async fn removing_an_account_clears_metadata_credentials_and_active() {
    let dir = TempDir::new();
    let secrets = secrets();
    let storage = json_storage(&dir.file(), secrets.clone());
    storage.initialize().await.unwrap();

    let steve = offline_account("Steve");
    storage.upsert_account(&steve).await.unwrap();
    storage
        .save_credentials(steve.id, &credentials())
        .await
        .unwrap();
    storage.set_active_account(Some(steve.id)).await.unwrap();

    storage.remove_account(steve.id).await.unwrap();

    assert!(storage.list_accounts().await.unwrap().is_empty());
    assert!(storage.active_account().await.unwrap().is_none());
    assert!(storage.load_credentials(steve.id).await.unwrap().is_none());
    assert!(
        secrets
            .get(&format!("account:{}:credentials", steve.id))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn removing_one_account_keeps_the_others() {
    let dir = TempDir::new();
    let secrets = secrets();
    let storage = json_storage(&dir.file(), secrets);
    storage.initialize().await.unwrap();

    let steve = offline_account("Steve");
    let alex = offline_account("Alex");
    storage.upsert_account(&steve).await.unwrap();
    storage.upsert_account(&alex).await.unwrap();

    storage.remove_account(steve.id).await.unwrap();

    assert_eq!(storage.list_accounts().await.unwrap(), vec![alex]);
}

#[tokio::test]
async fn a_manager_can_run_on_top_of_the_json_storage() {
    let dir = TempDir::new();
    let secrets = secrets();
    let storage = Arc::new(json_storage(&dir.file(), secrets.clone()));
    storage.initialize().await.unwrap();

    let auth = AuthManager::new(storage.clone()).await.unwrap();

    // storage has no "add offline" entry point, so seed the account directly
    let steve = offline_account("Steve");
    storage.upsert_account(&steve).await.unwrap();

    let session = auth.get_session(steve.id).await.unwrap();
    assert_eq!(session.license, LicenseStatus::Offline);
    assert!(session.minecraft_access_token.is_none());
    assert!(session.account.last_used_at.is_some());

    auth.set_active_account(Some(steve.id)).await.unwrap();
    assert_eq!(storage.active_account().await.unwrap(), Some(steve.id));

    // reopening the store confirms the active slot really is on disk
    let reopened = json_storage(&dir.file(), secrets);
    assert_eq!(
        reopened.active_account().await.unwrap(),
        Some(steve.id),
        "active account should be persisted in the metadata file"
    );
}
