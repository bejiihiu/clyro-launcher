//! The provider abstraction implemented by `auth-offline` and `auth-microsoft`.

use async_trait::async_trait;

use crate::account::{Account, AccountProvider};
use crate::error::AuthError;
use crate::session::{AuthSession, DeviceCodePrompt};
use crate::storage::StoredCredentials;

/// One way of turning a user into an [`AuthSession`].
///
/// Providers are cheap to clone behind an `Arc` and are called from async code, hence
/// `Send + Sync`.
#[async_trait]
pub trait AuthProvider: Send + Sync {
    /// Stable provider id, e.g. `"microsoft"` or `"offline"`.
    fn id(&self) -> &'static str;

    /// Which [`AccountProvider`] this implementation creates.
    fn provider(&self) -> AccountProvider;

    /// Runs a full interactive login.
    ///
    /// Providers that have no interactive flow (offline) return
    /// [`AuthError::ProviderUnsupported`].
    async fn authenticate(&self) -> Result<AuthSession, AuthError>;

    /// Refreshes a session from previously stored credentials.
    async fn refresh(
        &self,
        account: &Account,
        credentials: &StoredCredentials,
    ) -> Result<AuthSession, AuthError>;

    /// Same as [`AuthProvider::authenticate`], but with a callback that receives the
    /// device-code prompt as soon as it is available.
    ///
    /// The default implementation ignores the callback and just calls `authenticate()`,
    /// which is what offline and third-party providers need.
    async fn authenticate_with_prompt(
        &self,
        _on_prompt: &(dyn Fn(DeviceCodePrompt) + Send + Sync),
    ) -> Result<AuthSession, AuthError> {
        self.authenticate().await
    }
}
