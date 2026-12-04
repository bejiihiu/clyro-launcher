//! Storage that forgets everything on restart.
//!
//! Handy for tests, for "portable mode with no disk writes", and for anyone who thinks
//! persistence is a feature of the enemy.

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use auth_core::{Account, AccountStorage, AuthError, StoredCredentials};
use tokio::sync::RwLock;
use uuid::Uuid;

/// Keeps accounts, credentials and the active id in RAM.
///
/// Nothing leaves the process, so there is no encryption to worry about and nothing to
/// clean up on exit. The flip side: every restart looks like a fresh launcher.
#[derive(Debug, Default)]
pub struct MemoryStorage {
    accounts: RwLock<BTreeMap<Uuid, Account>>,
    credentials: RwLock<HashMap<Uuid, StoredCredentials>>,
    active: RwLock<Option<Uuid>>,
}

impl MemoryStorage {
    /// Creates an empty storage.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl AccountStorage for MemoryStorage {
    async fn list_accounts(&self) -> Result<Vec<Account>, AuthError> {
        // BTreeMap keeps the order stable between calls, which makes tests and UIs calmer.
        Ok(self.accounts.read().await.values().cloned().collect())
    }

    async fn upsert_account(&self, account: &Account) -> Result<(), AuthError> {
        self.accounts
            .write()
            .await
            .insert(account.id, account.clone());
        Ok(())
    }

    async fn remove_account(&self, id: Uuid) -> Result<(), AuthError> {
        self.accounts.write().await.remove(&id);
        self.credentials.write().await.remove(&id);

        let mut active = self.active.write().await;
        if *active == Some(id) {
            *active = None;
        }
        Ok(())
    }

    async fn load_credentials(&self, id: Uuid) -> Result<Option<StoredCredentials>, AuthError> {
        Ok(self.credentials.read().await.get(&id).cloned())
    }

    async fn save_credentials(
        &self,
        id: Uuid,
        credentials: &StoredCredentials,
    ) -> Result<(), AuthError> {
        self.credentials
            .write()
            .await
            .insert(id, credentials.clone());
        Ok(())
    }

    async fn delete_credentials(&self, id: Uuid) -> Result<(), AuthError> {
        self.credentials.write().await.remove(&id);
        Ok(())
    }

    async fn active_account(&self) -> Result<Option<Uuid>, AuthError> {
        Ok(*self.active.read().await)
    }

    async fn set_active_account(&self, id: Option<Uuid>) -> Result<(), AuthError> {
        *self.active.write().await = id;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use auth_core::{AccountProvider, MinecraftAccessToken, MinecraftProfile};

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

    #[tokio::test]
    async fn accounts_roundtrip() {
        let storage = MemoryStorage::new();
        let steve = account("Steve");

        storage.upsert_account(&steve).await.unwrap();
        assert_eq!(storage.list_accounts().await.unwrap(), vec![steve.clone()]);

        let mut renamed = steve.clone();
        renamed.profile.username = "Steve2".to_owned();
        storage.upsert_account(&renamed).await.unwrap();

        let accounts = storage.list_accounts().await.unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].profile.username, "Steve2");
    }

    #[tokio::test]
    async fn credentials_roundtrip() {
        let storage = MemoryStorage::new();
        let steve = account("Steve");
        let credentials = StoredCredentials {
            minecraft_access_token: Some(MinecraftAccessToken::new("mc")),
            minecraft_expires_at: Some(1_700_000_000),
            ..StoredCredentials::default()
        };

        storage
            .save_credentials(steve.id, &credentials)
            .await
            .unwrap();
        let loaded = storage.load_credentials(steve.id).await.unwrap().unwrap();
        assert_eq!(loaded.minecraft_expires_at, Some(1_700_000_000));

        storage.delete_credentials(steve.id).await.unwrap();
        assert!(storage.load_credentials(steve.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn active_account_roundtrip() {
        let storage = MemoryStorage::new();
        let steve = account("Steve");

        storage.set_active_account(Some(steve.id)).await.unwrap();
        assert_eq!(storage.active_account().await.unwrap(), Some(steve.id));

        storage.set_active_account(None).await.unwrap();
        assert!(storage.active_account().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn remove_drops_account_credentials_and_active() {
        let storage = MemoryStorage::new();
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
}
