//! Integration tests for provider registration and the error paths a launcher can hit
//! without any network access.

use std::sync::Arc;

use async_trait::async_trait;
use minecraft_auth::{
    Account, AccountProvider, AccountStorage, AuthError, AuthManager, AuthProvider, AuthSession,
    MemoryStorage, MinecraftAccessToken, MinecraftProfile, StoredCredentials,
};
use uuid::Uuid;

/// A provider that exists only to show up in the registry.
struct EchoProvider {
    id: &'static str,
}

impl EchoProvider {
    fn new(id: &'static str) -> Self {
        Self { id }
    }
}

#[async_trait]
impl AuthProvider for EchoProvider {
    fn id(&self) -> &'static str {
        self.id
    }

    fn provider(&self) -> AccountProvider {
        // the façade keys providers by id; the account kind is only a hint here
        AccountProvider::Offline
    }

    async fn authenticate(&self) -> Result<AuthSession, AuthError> {
        Err(AuthError::ProviderUnsupported(self.id))
    }

    async fn refresh(
        &self,
        _account: &Account,
        _credentials: &StoredCredentials,
    ) -> Result<AuthSession, AuthError> {
        Err(AuthError::ProviderUnsupported(self.id))
    }
}

async fn manager() -> AuthManager {
    AuthManager::new(Arc::new(MemoryStorage::new()))
        .await
        .expect("memory storage never fails to build")
}

fn profile(username: &str) -> MinecraftProfile {
    MinecraftProfile {
        uuid: Uuid::new_v4(),
        username: username.to_owned(),
        skin: None,
    }
}

#[tokio::test]
async fn a_custom_provider_is_registered_by_its_id() {
    let auth = manager().await;
    auth.register_provider(Arc::new(EchoProvider::new("echo")));

    let ids = auth.provider_ids();
    assert!(ids.contains(&"echo"), "{ids:?}");
    // no duplicates, even after the built-in offline provider is added
    assert_eq!(
        ids.len(),
        ids.iter().collect::<std::collections::HashSet<_>>().len()
    );
}

#[tokio::test]
async fn provider_ids_are_sorted() {
    let auth = manager().await;
    auth.register_provider(Arc::new(EchoProvider::new("zebra")));
    auth.register_provider(Arc::new(EchoProvider::new("alpha")));

    let ids = auth.provider_ids();
    assert!(ids.windows(2).all(|pair| pair[0] <= pair[1]), "{ids:?}");
}

#[tokio::test]
async fn registering_the_same_id_twice_replaces_the_provider() {
    let auth = manager().await;
    auth.register_provider(Arc::new(EchoProvider::new("echo")));
    auth.register_provider(Arc::new(EchoProvider::new("echo")));

    let ids = auth.provider_ids();
    assert_eq!(ids.iter().filter(|id| **id == "echo").count(), 1);
}

#[tokio::test]
async fn a_microsoft_account_without_a_provider_is_provider_not_found() {
    let storage = Arc::new(MemoryStorage::new());
    let auth = AuthManager::new(storage.clone()).await.unwrap();

    // no client id was configured, so no Microsoft provider exists
    let account = Account::new(AccountProvider::Microsoft, profile("Steve"));
    storage.upsert_account(&account).await.unwrap();
    storage
        .save_credentials(
            account.id,
            &StoredCredentials {
                minecraft_access_token: Some(MinecraftAccessToken::new("stale")),
                minecraft_expires_at: Some(0),
                ..StoredCredentials::default()
            },
        )
        .await
        .unwrap();

    let error = auth.get_session(account.id).await.unwrap_err();
    assert!(
        matches!(&error, AuthError::ProviderNotFound(id) if id == "microsoft"),
        "{error:?}"
    );
}

#[tokio::test]
async fn refreshing_an_offline_account_is_unsupported() {
    let storage = Arc::new(MemoryStorage::new());
    let auth = AuthManager::new(storage.clone()).await.unwrap();

    let account = Account::new(AccountProvider::Offline, profile("Steve"));
    storage.upsert_account(&account).await.unwrap();

    let error = auth.refresh(account.id).await.unwrap_err();
    assert!(
        matches!(error, AuthError::ProviderUnsupported("offline")),
        "{error:?}"
    );
}

#[tokio::test]
async fn removing_an_unknown_account_is_not_an_error() {
    let auth = manager().await;

    // third-party storages may see removed ids twice; the facade stays quiet
    auth.remove(Uuid::new_v4()).await.unwrap();
    assert!(auth.get_accounts().await.unwrap().is_empty());
}

#[tokio::test]
async fn building_without_storage_is_a_configuration_error() {
    let error = AuthManager::builder().build().await.unwrap_err();
    assert!(matches!(error, AuthError::Configuration(_)), "{error:?}");
}

#[tokio::test]
async fn asking_for_an_unknown_session_is_account_not_found() {
    let auth = manager().await;
    let missing = Uuid::new_v4();

    for error in [
        auth.get_session(missing).await.unwrap_err(),
        auth.refresh(missing).await.unwrap_err(),
    ] {
        assert!(
            matches!(error, AuthError::AccountNotFound(id) if id == missing),
            "{error:?}"
        );
    }
}
