//! The facade: ties storage and providers together, owns no protocol details.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

#[cfg(feature = "microsoft")]
use auth_core::DeviceCodePrompt;
use auth_core::{
    Account, AccountProvider, AccountStorage, AuthError, AuthProvider, AuthSession, LicenseStatus,
    StoredCredentials, now_unix,
};
use uuid::Uuid;

use crate::tokens::TokenManager;

/// High-level entry point for launchers.
///
/// Cheap to clone (it is one `Arc`), safe to share between tasks, and deliberately dumb:
/// it picks a provider, asks it for a session, and stores the result. All the OAuth and
/// Xbox Live details live in the provider crates.
#[derive(Clone)]
pub struct AuthManager {
    inner: Arc<Inner>,
}

struct Inner {
    storage: Arc<dyn AccountStorage>,
    providers: RwLock<HashMap<&'static str, Arc<dyn AuthProvider>>>,
    tokens: TokenManager,
    #[cfg(feature = "offline")]
    offline: Arc<auth_offline::OfflineProvider>,
}

impl fmt::Debug for AuthManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthManager")
            .field("providers", &self.provider_ids())
            .finish_non_exhaustive()
    }
}

impl AuthManager {
    /// Starts a builder. This is the usual way in.
    pub fn builder() -> AuthManagerBuilder {
        AuthManagerBuilder::default()
    }

    /// Builds a manager over `storage` with the default providers for the enabled features.
    ///
    /// With the `offline` feature the built-in [`auth_offline::OfflineProvider`] is always
    /// registered. Microsoft is only registered when a client id is provided through the
    /// builder, since there is no sane default for it.
    pub async fn new(storage: Arc<dyn AccountStorage>) -> Result<Self, AuthError> {
        Self::builder().storage(storage).build().await
    }

    /// Adds or replaces a provider, keyed by its [`AuthProvider::id`].
    pub fn register_provider(&self, provider: Arc<dyn AuthProvider>) {
        self.inner
            .providers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(provider.id(), provider);
    }

    /// Ids of all registered providers, sorted so the output is stable.
    pub fn provider_ids(&self) -> Vec<&'static str> {
        let mut ids: Vec<_> = self
            .inner
            .providers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Creates a local offline account and stores it.
    ///
    /// The new account does not become active automatically — call
    /// [`AuthManager::set_active_account`] if that is what you want.
    #[cfg(feature = "offline")]
    pub async fn add_offline(&self, username: &str) -> Result<Account, AuthError> {
        // respect an explicit removal: if the user dropped the offline provider, do not
        // quietly resurrect it just because the feature is compiled in
        self.provider_for(AccountProvider::Offline)?;

        let account = self.inner.offline.create_profile(username)?;
        self.inner.storage.upsert_account(&account).await?;
        Ok(account)
    }

    /// Runs the full Microsoft device-code login and stores the account.
    ///
    /// The prompt is logged through `tracing` at info level; use
    /// [`AuthManager::add_microsoft_with_prompt`] to show it in your own UI instead.
    /// Needs the `microsoft` feature and a client id in the builder.
    #[cfg(feature = "microsoft")]
    pub async fn add_microsoft(&self) -> Result<Account, AuthError> {
        let session = self
            .authenticate_microsoft(&|prompt| {
                tracing::info!(
                    verification_uri = %prompt.verification_uri,
                    user_code = %prompt.user_code,
                    message = %prompt.message,
                    "microsoft device code"
                );
            })
            .await?;

        self.store_session(&session).await?;
        Ok(session.account)
    }

    /// Same as [`AuthManager::add_microsoft`], but hands the device-code prompt to `on_prompt`.
    ///
    /// The callback runs while the login is pending, so it must be quick: show the code and
    /// return. Polling happens inside the provider.
    #[cfg(feature = "microsoft")]
    pub async fn add_microsoft_with_prompt<F>(&self, on_prompt: F) -> Result<Account, AuthError>
    where
        F: Fn(DeviceCodePrompt) + Send + Sync + 'static,
    {
        let session = self.authenticate_microsoft(&on_prompt).await?;
        self.store_session(&session).await?;
        Ok(session.account)
    }

    /// Removes an account together with its credentials.
    ///
    /// If the account was active, the active slot is cleared. Unknown ids are not an error.
    pub async fn remove(&self, account_id: Uuid) -> Result<(), AuthError> {
        let active = self.inner.storage.active_account().await?;

        self.inner.storage.remove_account(account_id).await?;
        // be explicit for third-party storages that do not clean up on their own
        self.inner.storage.delete_credentials(account_id).await?;

        if active == Some(account_id) {
            self.inner.storage.set_active_account(None).await?;
        }

        Ok(())
    }

    /// Returns every stored account.
    pub async fn get_accounts(&self) -> Result<Vec<Account>, AuthError> {
        self.inner.storage.list_accounts().await
    }

    /// Returns one account by its local id, if it exists.
    pub async fn get_account(&self, account_id: Uuid) -> Result<Option<Account>, AuthError> {
        Ok(self
            .inner
            .storage
            .list_accounts()
            .await?
            .into_iter()
            .find(|account| account.id == account_id))
    }

    /// Refreshes an account through its provider.
    ///
    /// Offline accounts are rejected with [`AuthError::ProviderUnsupported`] — they have
    /// nothing to refresh. Microsoft accounts that still hold a live Minecraft token come
    /// back without touching the network.
    pub async fn refresh(&self, account_id: Uuid) -> Result<Account, AuthError> {
        let account = self
            .get_account(account_id)
            .await?
            .ok_or(AuthError::AccountNotFound(account_id))?;

        if account.is_offline() {
            return Err(AuthError::ProviderUnsupported("offline"));
        }

        let session = self.refresh_session(&account).await?;
        Ok(session.account)
    }

    /// Returns the active account, if one is set and still stored.
    pub async fn get_active_account(&self) -> Result<Option<Account>, AuthError> {
        let Some(id) = self.inner.storage.active_account().await? else {
            return Ok(None);
        };

        self.get_account(id).await
    }

    /// Sets or clears the active account and marks it as used.
    pub async fn set_active_account(&self, account_id: Option<Uuid>) -> Result<(), AuthError> {
        if let Some(id) = account_id {
            let account = self
                .get_account(id)
                .await?
                .ok_or(AuthError::AccountNotFound(id))?;
            self.touch(&account).await?;
        }

        self.inner.storage.set_active_account(account_id).await
    }

    /// Builds a launch-ready session for an account.
    ///
    /// Microsoft sessions refresh themselves when the cached token is dead. Offline
    /// sessions carry no token at all and are labelled [`LicenseStatus::Offline`] — no
    /// fake token, no fake licence.
    pub async fn get_session(&self, account_id: Uuid) -> Result<AuthSession, AuthError> {
        let account = self
            .get_account(account_id)
            .await?
            .ok_or(AuthError::AccountNotFound(account_id))?;

        let session = if account.is_offline() {
            AuthSession {
                account,
                minecraft_access_token: None,
                expires_at: i64::MAX,
                credentials: StoredCredentials::default(),
                license: LicenseStatus::Offline,
            }
        } else {
            let credentials = self
                .inner
                .storage
                .load_credentials(account_id)
                .await?
                .ok_or(AuthError::InvalidCredentials)?;

            match cached_session(&account, &credentials) {
                Some(session) => session,
                None => self.refresh_session(&account).await?,
            }
        };

        // get_session counts as "used", so the launcher can sort accounts by recency
        let account = self.touch(&session.account).await?;
        Ok(AuthSession { account, ..session })
    }

    fn provider_for(&self, provider: AccountProvider) -> Result<Arc<dyn AuthProvider>, AuthError> {
        let id = provider_id(provider);

        self.inner
            .providers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
            .ok_or_else(|| AuthError::ProviderNotFound(id.to_owned()))
    }

    /// Refreshes behind a per-account lock and re-checks the cache after taking it.
    async fn refresh_session(&self, account: &Account) -> Result<AuthSession, AuthError> {
        let lock = self.inner.tokens.lock_for(account.id).await;
        let _guard = lock.lock().await;

        let credentials = self
            .inner
            .storage
            .load_credentials(account.id)
            .await?
            .ok_or(AuthError::InvalidCredentials)?;

        // another task may have refreshed while we were waiting for the lock
        if let Some(session) = cached_session(account, &credentials) {
            return Ok(session);
        }

        let provider = self.provider_for(account.provider)?;
        tracing::debug!(account = %account.id, "refreshing account session");

        let session = provider.refresh(account, &credentials).await?;
        self.store_session(&session).await?;
        Ok(session)
    }

    #[cfg(feature = "microsoft")]
    async fn authenticate_microsoft(
        &self,
        on_prompt: &(dyn Fn(DeviceCodePrompt) + Send + Sync),
    ) -> Result<AuthSession, AuthError> {
        let provider = self.provider_for(AccountProvider::Microsoft)?;
        provider.authenticate_with_prompt(on_prompt).await
    }

    async fn store_session(&self, session: &AuthSession) -> Result<(), AuthError> {
        self.inner.storage.upsert_account(&session.account).await?;
        self.inner
            .storage
            .save_credentials(session.account.id, &session.credentials)
            .await
    }

    async fn touch(&self, account: &Account) -> Result<Account, AuthError> {
        let mut account = account.clone();
        account.touch(now_unix());
        self.inner.storage.upsert_account(&account).await?;
        Ok(account)
    }
}

fn provider_id(provider: AccountProvider) -> &'static str {
    match provider {
        AccountProvider::Microsoft => "microsoft",
        AccountProvider::Offline => "offline",
        // non_exhaustive: a provider we have never heard of has no id yet
        _ => "unknown",
    }
}

fn cached_session(account: &Account, credentials: &StoredCredentials) -> Option<AuthSession> {
    let token = credentials.minecraft_access_token.clone()?;
    let session = AuthSession {
        account: account.clone(),
        minecraft_access_token: Some(token),
        expires_at: credentials.minecraft_expires_at.unwrap_or(0),
        credentials: credentials.clone(),
        license: LicenseStatus::Licensed,
    };

    // is_expired_at already carries the one-minute margin
    (!session.is_expired_at(now_unix())).then_some(session)
}

/// Builds an [`AuthManager`].
///
/// Storage is required; providers are optional. With the `offline` feature the offline
/// provider is added for you, and `microsoft_client_id` adds the Microsoft one.
#[derive(Default)]
pub struct AuthManagerBuilder {
    storage: Option<Arc<dyn AccountStorage>>,
    providers: Vec<Arc<dyn AuthProvider>>,
    #[cfg(feature = "microsoft")]
    microsoft_client_id: Option<String>,
}

impl fmt::Debug for AuthManagerBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthManagerBuilder")
            .field("has_storage", &self.storage.is_some())
            .field("providers", &self.providers.len())
            .finish_non_exhaustive()
    }
}

impl AuthManagerBuilder {
    /// Sets the storage backend. Required.
    pub fn storage(mut self, storage: Arc<dyn AccountStorage>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Registers an extra provider (or overrides one by its id).
    pub fn provider(mut self, provider: Arc<dyn AuthProvider>) -> Self {
        self.providers.push(provider);
        self
    }

    /// Registers the Microsoft provider with `client_id` when the `microsoft` feature is on.
    #[cfg(feature = "microsoft")]
    pub fn microsoft_client_id(mut self, client_id: impl Into<String>) -> Self {
        self.microsoft_client_id = Some(client_id.into());
        self
    }

    /// Finishes the build.
    pub async fn build(self) -> Result<AuthManager, AuthError> {
        let storage = self
            .storage
            .ok_or_else(|| AuthError::Configuration("storage is required".to_owned()))?;

        let mut registry: HashMap<&'static str, Arc<dyn AuthProvider>> = HashMap::new();
        for provider in self.providers {
            registry.insert(provider.id(), provider);
        }

        #[cfg(feature = "offline")]
        let offline = Arc::new(auth_offline::OfflineProvider::new());

        // an explicitly registered provider always wins over the built-in one
        #[cfg(feature = "offline")]
        {
            let as_provider: Arc<dyn AuthProvider> = offline.clone();
            registry.entry("offline").or_insert(as_provider);
        }

        #[cfg(feature = "microsoft")]
        if let Some(client_id) = self.microsoft_client_id {
            let provider: Arc<dyn AuthProvider> =
                Arc::new(auth_microsoft::MicrosoftProvider::new(client_id));
            registry.entry("microsoft").or_insert(provider);
        }

        Ok(AuthManager {
            inner: Arc::new(Inner {
                storage,
                providers: RwLock::new(registry),
                tokens: TokenManager::new(),
                #[cfg(feature = "offline")]
                offline,
            }),
        })
    }
}

#[cfg(all(test, feature = "offline"))]
mod tests {
    use super::*;
    use auth_storage::MemoryStorage;

    async fn manager() -> (Arc<MemoryStorage>, AuthManager) {
        let storage = Arc::new(MemoryStorage::new());
        let manager = AuthManager::new(storage.clone()).await.unwrap();
        (storage, manager)
    }

    #[tokio::test]
    async fn offline_provider_is_registered() {
        let (_storage, manager) = manager().await;
        assert_eq!(manager.provider_ids(), vec!["offline"]);
    }

    #[tokio::test]
    async fn add_and_remove_offline_account() {
        let (_storage, manager) = manager().await;

        let account = manager.add_offline("Steve").await.unwrap();
        assert!(account.is_offline());
        assert_eq!(account.profile.username, "Steve");

        assert_eq!(manager.get_accounts().await.unwrap(), vec![account.clone()]);
        assert_eq!(
            manager.get_account(account.id).await.unwrap(),
            Some(account.clone())
        );

        manager.remove(account.id).await.unwrap();
        assert!(manager.get_accounts().await.unwrap().is_empty());
        assert_eq!(manager.get_account(account.id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn invalid_offline_username_is_rejected() {
        let (_storage, manager) = manager().await;
        let error = manager.add_offline("ab").await.unwrap_err();
        assert!(matches!(error, AuthError::InvalidProfile(_)));
    }

    #[tokio::test]
    async fn offline_session_has_no_token_and_offline_license() {
        let (_storage, manager) = manager().await;
        let account = manager.add_offline("Steve").await.unwrap();

        let session = manager.get_session(account.id).await.unwrap();
        assert_eq!(session.license, LicenseStatus::Offline);
        assert!(session.minecraft_access_token.is_none());
        assert_eq!(session.expires_at, i64::MAX);
        assert!(session.credentials.microsoft_refresh_token.is_none());
        assert!(session.account.last_used_at.is_some());
    }

    #[tokio::test]
    async fn several_accounts_keep_their_own_ids() {
        let (_storage, manager) = manager().await;
        let steve = manager.add_offline("Steve").await.unwrap();
        let alex = manager.add_offline("Alex").await.unwrap();

        let accounts = manager.get_accounts().await.unwrap();
        assert_eq!(accounts.len(), 2);
        assert!(accounts.iter().any(|account| account.id == steve.id));
        assert!(accounts.iter().any(|account| account.id == alex.id));
    }

    #[tokio::test]
    async fn active_account_can_be_set_and_cleared() {
        let (_storage, manager) = manager().await;
        let steve = manager.add_offline("Steve").await.unwrap();
        assert!(manager.get_active_account().await.unwrap().is_none());

        manager.set_active_account(Some(steve.id)).await.unwrap();
        let active = manager.get_active_account().await.unwrap().unwrap();
        assert_eq!(active.id, steve.id);
        assert!(active.last_used_at.is_some());

        manager.set_active_account(None).await.unwrap();
        assert!(manager.get_active_account().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn activating_unknown_account_fails() {
        let (_storage, manager) = manager().await;
        let error = manager
            .set_active_account(Some(Uuid::new_v4()))
            .await
            .unwrap_err();
        assert!(matches!(error, AuthError::AccountNotFound(_)));
    }

    #[tokio::test]
    async fn removing_active_account_clears_active() {
        let (_storage, manager) = manager().await;
        let steve = manager.add_offline("Steve").await.unwrap();
        manager.set_active_account(Some(steve.id)).await.unwrap();

        manager.remove(steve.id).await.unwrap();

        assert!(manager.get_active_account().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn removing_account_drops_its_credentials() {
        let (storage, manager) = manager().await;
        let steve = manager.add_offline("Steve").await.unwrap();
        storage
            .save_credentials(steve.id, &StoredCredentials::default())
            .await
            .unwrap();

        manager.remove(steve.id).await.unwrap();

        assert!(storage.load_credentials(steve.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn refresh_offline_is_unsupported() {
        let (_storage, manager) = manager().await;
        let steve = manager.add_offline("Steve").await.unwrap();

        let error = manager.refresh(steve.id).await.unwrap_err();
        assert!(matches!(error, AuthError::ProviderUnsupported("offline")));
    }

    #[tokio::test]
    async fn refresh_unknown_account_fails() {
        let (_storage, manager) = manager().await;
        let error = manager.refresh(Uuid::new_v4()).await.unwrap_err();
        assert!(matches!(error, AuthError::AccountNotFound(_)));
    }

    #[tokio::test]
    async fn get_session_unknown_account_fails() {
        let (_storage, manager) = manager().await;
        let error = manager.get_session(Uuid::new_v4()).await.unwrap_err();
        assert!(matches!(error, AuthError::AccountNotFound(_)));
    }

    #[tokio::test]
    async fn missing_storage_is_a_configuration_error() {
        let error = AuthManager::builder().build().await.unwrap_err();
        assert!(matches!(error, AuthError::Configuration(_)));
    }
}

#[cfg(test)]
mod refresh_tests {
    //! Token reuse is the part that decides whether a launcher hammers Microsoft on every
    //! click, so it gets a provider that counts calls instead of a real one.

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use async_trait::async_trait;
    use auth_core::{
        AccountProvider, AuthProvider, AuthSession, LicenseStatus, MicrosoftRefreshToken,
        MinecraftAccessToken, MinecraftProfile, StoredCredentials, now_unix,
    };
    use auth_storage::MemoryStorage;

    struct CountingProvider {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl AuthProvider for CountingProvider {
        fn id(&self) -> &'static str {
            "microsoft"
        }

        fn provider(&self) -> AccountProvider {
            AccountProvider::Microsoft
        }

        async fn authenticate(&self) -> Result<AuthSession, AuthError> {
            Err(AuthError::ProviderUnsupported("mock"))
        }

        async fn refresh(
            &self,
            account: &Account,
            credentials: &StoredCredentials,
        ) -> Result<AuthSession, AuthError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let expires_at = now_unix() + 3_600;

            Ok(AuthSession {
                account: account.clone(),
                minecraft_access_token: Some(MinecraftAccessToken::new("fresh")),
                expires_at,
                credentials: StoredCredentials {
                    minecraft_access_token: Some(MinecraftAccessToken::new("fresh")),
                    minecraft_expires_at: Some(expires_at),
                    ..credentials.clone()
                },
                license: LicenseStatus::Licensed,
            })
        }
    }

    async fn setup(
        expires_at: i64,
    ) -> (
        Arc<MemoryStorage>,
        AuthManager,
        Arc<CountingProvider>,
        Account,
    ) {
        let storage = Arc::new(MemoryStorage::new());
        let provider = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
        });

        let manager = AuthManager::builder()
            .storage(storage.clone())
            .provider(provider.clone())
            .build()
            .await
            .unwrap();

        let account = Account::new(
            AccountProvider::Microsoft,
            MinecraftProfile {
                uuid: Uuid::new_v4(),
                username: "Steve".to_owned(),
                skin: None,
            },
        );
        storage.upsert_account(&account).await.unwrap();
        storage
            .save_credentials(
                account.id,
                &StoredCredentials {
                    microsoft_refresh_token: Some(MicrosoftRefreshToken::new("refresh")),
                    minecraft_access_token: Some(MinecraftAccessToken::new("cached")),
                    minecraft_expires_at: Some(expires_at),
                    xbox_user_hash: Some("uhs".to_owned()),
                },
            )
            .await
            .unwrap();

        (storage, manager, provider, account)
    }

    #[tokio::test]
    async fn live_cached_token_skips_the_network() {
        let (_storage, manager, provider, account) = setup(now_unix() + 3_600).await;

        let session = manager.get_session(account.id).await.unwrap();

        assert_eq!(session.license, LicenseStatus::Licensed);
        assert_eq!(
            session
                .minecraft_access_token
                .as_ref()
                .map(|token| token.expose()),
            Some("cached")
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn expired_token_is_refreshed_once_and_saved() {
        let (storage, manager, provider, account) = setup(0).await;

        let session = manager.get_session(account.id).await.unwrap();
        assert_eq!(
            session
                .minecraft_access_token
                .as_ref()
                .map(|token| token.expose()),
            Some("fresh")
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

        let credentials = storage.load_credentials(account.id).await.unwrap().unwrap();
        assert_eq!(
            credentials
                .minecraft_access_token
                .as_ref()
                .map(|token| token.expose()),
            Some("fresh")
        );

        // the refreshed token is cached now, so a second call stays offline
        let _ = manager.get_session(account.id).await.unwrap();
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn refresh_returns_the_provider_account() {
        let (_storage, manager, provider, account) = setup(0).await;

        let refreshed = manager.refresh(account.id).await.unwrap();

        assert_eq!(refreshed.id, account.id);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn missing_credentials_are_invalid() {
        let storage = Arc::new(MemoryStorage::new());
        let manager = AuthManager::builder()
            .storage(storage.clone())
            .provider(Arc::new(CountingProvider {
                calls: AtomicUsize::new(0),
            }))
            .build()
            .await
            .unwrap();

        let account = Account::new(
            AccountProvider::Microsoft,
            MinecraftProfile {
                uuid: Uuid::new_v4(),
                username: "Steve".to_owned(),
                skin: None,
            },
        );
        storage.upsert_account(&account).await.unwrap();

        let error = manager.get_session(account.id).await.unwrap_err();
        assert!(matches!(error, AuthError::InvalidCredentials));
    }
}
