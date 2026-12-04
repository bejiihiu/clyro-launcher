//! The offline provider: local profiles, no network, no tokens.

use async_trait::async_trait;
use auth_core::{
    Account, AccountProvider, AuthError, AuthProvider, AuthSession, StoredCredentials,
};
use uuid::Uuid;

use crate::profile;

/// Creates and manages offline accounts.
///
/// "Offline" means the game never talks to Mojang: the username is whatever the user
/// typed and the UUID is derived from it. Good for LAN, modding and tests; not a way to
/// play on `online-mode=true` servers.
#[derive(Debug, Clone, Copy, Default)]
pub struct OfflineProvider;

impl OfflineProvider {
    /// Creates the provider. It is stateless, so this is just a named constructor.
    pub fn new() -> Self {
        Self
    }

    /// Builds an offline [`Account`] for `username`.
    ///
    /// The name is trimmed, truncated to 16 chars and validated; violations come back as
    /// [`AuthError::InvalidProfile`].
    pub fn create_profile(&self, username: &str) -> Result<Account, AuthError> {
        profile::create_account(username)
    }

    /// Returns the stable Java-compatible offline UUID for `username`.
    ///
    /// Matches `UUID.nameUUIDFromBytes("OfflinePlayer:" + username)` from the vanilla
    /// server, so offline worlds keep their player data across launches.
    pub fn uuid_for(username: &str) -> Uuid {
        profile::offline_uuid(username)
    }

    /// Renames an offline account.
    ///
    /// Keeps the local account id and `created_at`, replaces the profile (and therefore
    /// the UUID, since offline UUIDs are name-derived).
    pub fn rename(&self, account: &Account, new_username: &str) -> Result<Account, AuthError> {
        profile::rename_account(account, new_username)
    }
}

#[async_trait]
impl AuthProvider for OfflineProvider {
    fn id(&self) -> &'static str {
        "offline"
    }

    fn provider(&self) -> AccountProvider {
        AccountProvider::Offline
    }

    async fn authenticate(&self) -> Result<AuthSession, AuthError> {
        // оффлайн не умеет «войти» — аккаунт создаётся через create_profile, а сессию
        // собирает фасад. притворяться, что тут есть логин, было бы враньём.
        Err(AuthError::ProviderUnsupported("offline"))
    }

    async fn refresh(
        &self,
        _account: &Account,
        _credentials: &StoredCredentials,
    ) -> Result<AuthSession, AuthError> {
        Err(AuthError::ProviderUnsupported("offline"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trait_identity_is_offline() {
        let provider = OfflineProvider::new();
        assert_eq!(provider.id(), "offline");
        assert_eq!(provider.provider(), AccountProvider::Offline);
    }

    #[test]
    fn uuid_for_is_exposed_on_the_provider() {
        assert_eq!(
            OfflineProvider::uuid_for("Notch").to_string(),
            "b50ad385-829d-3141-a216-7e7d7539ba7f"
        );
    }

    #[test]
    fn default_equals_new() {
        // через generic, иначе clippy ругается на Default::default() для unit-структуры
        fn any_default<T: Default>() -> T {
            T::default()
        }

        let provider: OfflineProvider = any_default();
        assert!(provider.create_profile("Steve").is_ok());
    }

    #[tokio::test]
    async fn authenticate_is_unsupported() {
        let error = OfflineProvider::new().authenticate().await.unwrap_err();
        assert!(matches!(error, AuthError::ProviderUnsupported("offline")));
    }

    #[tokio::test]
    async fn refresh_is_unsupported() {
        let provider = OfflineProvider::new();
        let account = provider.create_profile("Steve").unwrap();

        let error = provider
            .refresh(&account, &StoredCredentials::default())
            .await
            .unwrap_err();
        assert!(matches!(error, AuthError::ProviderUnsupported("offline")));
    }
}
