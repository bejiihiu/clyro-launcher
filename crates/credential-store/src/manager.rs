//! The high-level facade: a store plus the non-secret index.
//!
//! [`CredentialManager`] is what UI and provider code should hold. It keeps the two
//! halves in sync: the secret goes to the backend, the id and timestamps go to the index.
//! The index is a cache, so a credential is always read from the store, never from the
//! index.

use std::fmt;
use std::sync::Arc;

use launcher_utils::Timestamp;

use crate::error::CredentialError;
use crate::id::CredentialId;
use crate::index::{CredentialIndex, CredentialMetadata, default_index_path};
use crate::secret::Secret;
use crate::store::CredentialStore;
use crate::token::TokenBundle;

/// Store + index, with rotation metadata and token-bundle helpers.
pub struct CredentialManager {
    store: Arc<dyn CredentialStore>,
    index: CredentialIndex,
}

impl CredentialManager {
    /// Builds a manager over an existing store and index.
    pub fn new(store: Arc<dyn CredentialStore>, index: CredentialIndex) -> Self {
        Self { store, index }
    }

    /// Builds a manager whose index lives in the launcher data directory.
    pub fn with_default_index(store: Arc<dyn CredentialStore>) -> Result<Self, CredentialError> {
        let index = CredentialIndex::open(default_index_path()?)?;
        Ok(Self::new(store, index))
    }

    /// The backing store. Mostly useful for `health_check` and diagnostics.
    pub fn store(&self) -> &dyn CredentialStore {
        self.store.as_ref()
    }

    /// Stores a secret and records its metadata.
    ///
    /// If the index write fails the freshly written secret is removed again, so a caller
    /// never ends up with a credential that the UI cannot see.
    pub async fn set(
        &self,
        id: &CredentialId,
        secret: Secret,
    ) -> Result<CredentialMetadata, CredentialError> {
        self.store.set(id, secret).await?;
        match self.index.upsert(id, Timestamp::now(), None).await {
            Ok(metadata) => Ok(metadata),
            Err(error) => {
                let _ = self.store.delete(id).await;
                Err(error)
            }
        }
    }

    /// Reads a secret. `Ok(None)` means nothing is stored.
    pub async fn get(&self, id: &CredentialId) -> Result<Option<Secret>, CredentialError> {
        self.store.get(id).await
    }

    /// Removes a secret and its metadata.
    pub async fn delete(&self, id: &CredentialId) -> Result<(), CredentialError> {
        self.store.delete(id).await?;
        self.index.remove(id).await?;
        Ok(())
    }

    /// Lists recorded credentials that start with `prefix`, ordered by id.
    ///
    /// This reads the index, not the backend: credentials created outside the launcher
    /// are not listed.
    pub async fn list(&self, prefix: &str) -> Result<Vec<CredentialMetadata>, CredentialError> {
        Ok(self.index.list(prefix).await)
    }

    /// Metadata for one credential, if the index knows it.
    pub async fn metadata(
        &self,
        id: &CredentialId,
    ) -> Result<Option<CredentialMetadata>, CredentialError> {
        Ok(self.index.get(id).await)
    }

    /// Removes every credential recorded for one provider/account pair.
    ///
    /// Both the access and refresh entries are targeted even if the index lost track of
    /// one of them. Returns how many ids were processed.
    pub async fn delete_all_for_account(
        &self,
        provider: &str,
        account: &str,
    ) -> Result<usize, CredentialError> {
        let mut ids = vec![
            CredentialId::oauth(provider, account)?,
            CredentialId::oauth_refresh(provider, account)?,
        ];
        for id in self.index.ids_for_account(provider, account).await {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }

        for id in &ids {
            self.store.delete(id).await?;
        }
        for id in &ids {
            self.index.remove(id).await?;
        }
        Ok(ids.len())
    }

    /// Stores an access token plus its optional refresh token and expiry.
    ///
    /// The access and refresh tokens are separate entries, so they rotate independently.
    /// A bundle without a refresh token also drops any stale refresh token that a previous
    /// bundle left behind.
    pub async fn set_token_bundle(
        &self,
        provider: &str,
        account: &str,
        bundle: TokenBundle,
    ) -> Result<(), CredentialError> {
        let access_id = CredentialId::oauth(provider, account)?;
        let refresh_id = CredentialId::oauth_refresh(provider, account)?;
        let (access, refresh, expires_at) = bundle.into_parts();
        let now = Timestamp::now();

        self.store.set(&access_id, access).await?;

        let refresh_written = match refresh {
            Some(secret) => {
                if let Err(error) = self.store.set(&refresh_id, secret).await {
                    let _ = self.store.delete(&access_id).await;
                    return Err(error);
                }
                true
            }
            None => false,
        };

        if let Err(error) = self.index.upsert(&access_id, now, expires_at).await {
            let _ = self.store.delete(&access_id).await;
            if refresh_written {
                let _ = self.store.delete(&refresh_id).await;
            }
            return Err(error);
        }

        let secondary = if refresh_written {
            self.index.upsert(&refresh_id, now, None).await.map(|_| ())
        } else {
            match self.store.delete(&refresh_id).await {
                Ok(()) => self.index.remove(&refresh_id).await.map(|_| ()),
                Err(error) => Err(error),
            }
        };

        if let Err(error) = secondary {
            let _ = self.index.remove(&access_id).await;
            let _ = self.store.delete(&access_id).await;
            if refresh_written {
                let _ = self.index.remove(&refresh_id).await;
                let _ = self.store.delete(&refresh_id).await;
            }
            return Err(error);
        }
        Ok(())
    }

    /// Reads a token bundle back. `Ok(None)` when the access token is missing.
    pub async fn token_bundle(
        &self,
        provider: &str,
        account: &str,
    ) -> Result<Option<TokenBundle>, CredentialError> {
        let access_id = CredentialId::oauth(provider, account)?;
        let refresh_id = CredentialId::oauth_refresh(provider, account)?;

        let Some(access) = self.store.get(&access_id).await? else {
            return Ok(None);
        };
        let refresh = self.store.get(&refresh_id).await?;
        let expires_at = self
            .index
            .get(&access_id)
            .await
            .and_then(|metadata| metadata.expires_at());
        Ok(Some(TokenBundle::from_parts(access, refresh, expires_at)))
    }

    /// Removes the access and refresh tokens of one account.
    pub async fn delete_token_bundle(
        &self,
        provider: &str,
        account: &str,
    ) -> Result<(), CredentialError> {
        let access_id = CredentialId::oauth(provider, account)?;
        let refresh_id = CredentialId::oauth_refresh(provider, account)?;

        self.store.delete(&access_id).await?;
        self.store.delete(&refresh_id).await?;
        self.index.remove(&access_id).await?;
        self.index.remove(&refresh_id).await?;
        Ok(())
    }

    /// Checks both the backend and the index location.
    pub async fn health_check(&self) -> Result<(), CredentialError> {
        self.store.health_check().await?;
        self.index.health_check().await
    }
}

impl fmt::Debug for CredentialManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialManager")
            .field("backend", &self.store.backend_name())
            .field("index", &self.index.path())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::memory::MemoryStore;

    fn manager(dir: &tempfile::TempDir) -> CredentialManager {
        let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
        let index = CredentialIndex::open(dir.path().join("index.json")).unwrap();
        CredentialManager::new(store, index)
    }

    fn id() -> CredentialId {
        CredentialId::oauth("github", "alice").unwrap()
    }

    #[tokio::test]
    async fn set_get_delete_and_list() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager(&dir);
        let key = id();

        assert!(manager.get(&key).await.unwrap().is_none());

        let metadata = manager.set(&key, Secret::new("token")).await.unwrap();
        assert_eq!(metadata.id(), &key);
        assert_eq!(manager.get(&key).await.unwrap().unwrap().expose(), "token");

        let listed = manager.list("oauth:").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].provider(), "github");
        assert_eq!(listed[0].account(), Some("alice"));

        manager.delete(&key).await.unwrap();
        assert!(manager.get(&key).await.unwrap().is_none());
        assert!(manager.list("").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn overwrite_keeps_one_entry_and_bumps_updated_at() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager(&dir);
        let key = id();

        let first = manager.set(&key, Secret::new("one")).await.unwrap();
        let second = manager.set(&key, Secret::new("two")).await.unwrap();
        assert_eq!(second.created_at(), first.created_at());
        assert!(second.updated_at() >= first.updated_at());
        assert_eq!(manager.get(&key).await.unwrap().unwrap().expose(), "two");
        assert_eq!(manager.list("").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn failed_index_write_rolls_the_secret_back() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
        let index_path = dir.path().join("index.json");
        let manager = CredentialManager::new(store, CredentialIndex::open(&index_path).unwrap());
        // a directory where the index file should be makes the atomic rename fail
        std::fs::create_dir(&index_path).unwrap();

        let key = id();
        assert!(manager.set(&key, Secret::new("token")).await.is_err());
        assert!(manager.get(&key).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_all_for_account_removes_both_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager(&dir);
        manager
            .set_token_bundle(
                "github",
                "alice",
                TokenBundle::new("access").with_refresh("refresh"),
            )
            .await
            .unwrap();
        manager
            .set(
                &CredentialId::oauth("github", "bob").unwrap(),
                Secret::new("bob-token"),
            )
            .await
            .unwrap();

        let removed = manager
            .delete_all_for_account("github", "alice")
            .await
            .unwrap();
        assert!(removed >= 2);
        assert!(
            manager
                .token_bundle("github", "alice")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            manager
                .get(&CredentialId::oauth("github", "bob").unwrap())
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn token_bundle_round_trip_and_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager(&dir);
        assert!(
            manager
                .token_bundle("github", "alice")
                .await
                .unwrap()
                .is_none()
        );

        let expiry = Timestamp::from_unix(2_000_000_000);
        manager
            .set_token_bundle(
                "github",
                "alice",
                TokenBundle::new("access")
                    .with_refresh("refresh")
                    .with_expires_at(expiry),
            )
            .await
            .unwrap();

        let bundle = manager
            .token_bundle("github", "alice")
            .await
            .unwrap()
            .expect("bundle");
        assert_eq!(bundle.access().expose(), "access");
        assert_eq!(bundle.refresh().unwrap().expose(), "refresh");
        assert_eq!(bundle.expires_at(), Some(expiry));

        manager
            .delete_token_bundle("github", "alice")
            .await
            .unwrap();
        assert!(
            manager
                .token_bundle("github", "alice")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_bundle_without_refresh_drops_the_stale_one() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager(&dir);
        manager
            .set_token_bundle(
                "github",
                "alice",
                TokenBundle::new("access").with_refresh("old-refresh"),
            )
            .await
            .unwrap();
        manager
            .set_token_bundle("github", "alice", TokenBundle::new("fresh-access"))
            .await
            .unwrap();

        let bundle = manager
            .token_bundle("github", "alice")
            .await
            .unwrap()
            .expect("bundle");
        assert_eq!(bundle.access().expose(), "fresh-access");
        assert!(bundle.refresh().is_none());
    }

    #[tokio::test]
    async fn index_file_never_contains_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager(&dir);
        manager
            .set_token_bundle(
                "github",
                "alice",
                TokenBundle::new("access-value")
                    .with_refresh("refresh-value")
                    .with_expires_at(Timestamp::from_unix(2_000_000_000)),
            )
            .await
            .unwrap();

        let text = std::fs::read_to_string(dir.path().join("index.json")).unwrap();
        assert!(!text.contains("access-value"));
        assert!(!text.contains("refresh-value"));
        assert!(text.contains("oauth:github:alice"));
        assert!(text.contains("oauth_refresh:github:alice"));
        assert!(text.contains("2000000000"));
    }

    #[tokio::test]
    async fn health_check_covers_store_and_index() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager(&dir);
        manager.health_check().await.unwrap();
        assert_eq!(manager.store().backend_name(), "memory");
        let rendered = format!("{manager:?}");
        assert!(rendered.contains("memory"));
        assert!(rendered.contains("index.json"));
        assert!(!rendered.contains("token"));
    }
}
