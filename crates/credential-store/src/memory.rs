//! An in-process backend, for tests and headless runs.
//!
//! This is a real backend, not a test double: it implements the whole contract. It is
//! still never the automatic fallback when the OS store fails, because a token that only
//! lives in RAM disappears on exit and the caller has to know that.

use std::collections::BTreeMap;

use async_trait::async_trait;
use tokio::sync::RwLock;

use crate::error::CredentialError;
use crate::id::CredentialId;
use crate::secret::Secret;
use crate::store::CredentialStore;

/// Credentials kept in process memory.
///
/// Values are zeroised when the store is dropped. Reading returns a fresh [`Secret`]; the
/// copy is unavoidable for a map-backed store and both copies are zeroised on drop.
#[derive(Debug, Default)]
pub struct MemoryStore {
    entries: RwLock<BTreeMap<CredentialId, Secret>>,
}

impl MemoryStore {
    /// Creates an empty store.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl CredentialStore for MemoryStore {
    async fn set(&self, id: &CredentialId, secret: Secret) -> Result<(), CredentialError> {
        self.entries.write().await.insert(id.clone(), secret);
        Ok(())
    }

    async fn get(&self, id: &CredentialId) -> Result<Option<Secret>, CredentialError> {
        let entries = self.entries.read().await;
        Ok(entries
            .get(id)
            .map(|secret| Secret::new(secret.expose().to_owned())))
    }

    async fn delete(&self, id: &CredentialId) -> Result<(), CredentialError> {
        self.entries.write().await.remove(id);
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<CredentialId>, CredentialError> {
        let entries = self.entries.read().await;
        Ok(entries
            .keys()
            .filter(|id| id.to_string().starts_with(prefix))
            .cloned()
            .collect())
    }

    async fn health_check(&self) -> Result<(), CredentialError> {
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "memory"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(provider: &str, account: &str) -> CredentialId {
        CredentialId::oauth(provider, account).unwrap()
    }

    #[tokio::test]
    async fn round_trip_and_missing_key() {
        let store = MemoryStore::new();
        let key = id("github", "alice");
        assert!(store.get(&key).await.unwrap().is_none());

        store.set(&key, Secret::new("token")).await.unwrap();
        assert_eq!(store.get(&key).await.unwrap().unwrap().expose(), "token");

        store.delete(&key).await.unwrap();
        assert!(store.get(&key).await.unwrap().is_none());
        // deleting twice is fine
        store.delete(&key).await.unwrap();
    }

    #[tokio::test]
    async fn overwrite_replaces_the_value() {
        let store = MemoryStore::new();
        let key = id("github", "alice");
        store.set(&key, Secret::new("old")).await.unwrap();
        store.set(&key, Secret::new("new")).await.unwrap();
        assert_eq!(store.get(&key).await.unwrap().unwrap().expose(), "new");
        assert_eq!(store.list("").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn providers_and_accounts_do_not_collide() {
        let store = MemoryStore::new();
        let alice = id("github", "alice");
        let bob = id("github", "bob");
        let gitlab = id("gitlab", "alice");
        store.set(&alice, Secret::new("a")).await.unwrap();
        store.set(&bob, Secret::new("b")).await.unwrap();
        store.set(&gitlab, Secret::new("c")).await.unwrap();

        assert_eq!(store.get(&alice).await.unwrap().unwrap().expose(), "a");
        assert_eq!(store.get(&bob).await.unwrap().unwrap().expose(), "b");
        assert_eq!(store.get(&gitlab).await.unwrap().unwrap().expose(), "c");
    }

    #[tokio::test]
    async fn list_filters_by_prefix() {
        let store = MemoryStore::new();
        store
            .set(&id("github", "alice"), Secret::new("a"))
            .await
            .unwrap();
        store
            .set(
                &CredentialId::api_key("curseforge").unwrap(),
                Secret::new("k"),
            )
            .await
            .unwrap();

        let all = store.list("").await.unwrap();
        assert_eq!(all.len(), 2);

        let oauth = store.list("oauth:").await.unwrap();
        assert_eq!(oauth.len(), 1);
        assert_eq!(oauth[0].provider(), "github");

        assert!(store.list("api_key:").await.unwrap().len() == 1);
        assert!(store.list("nothing").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn health_check_is_always_ok() {
        let store = MemoryStore::new();
        store.health_check().await.unwrap();
        assert_eq!(store.backend_name(), "memory");
    }
}
