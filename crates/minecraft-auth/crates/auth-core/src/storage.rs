//! Credentials and the [`AccountStorage`] trait.
//!
//! [`StoredCredentials`] is the only struct in this crate that carries tokens, and it is
//! deliberately awkward to leak: manual `Debug`, no `Serialize`. Backends turn it into
//! bytes themselves, in their own private DTO.

use std::fmt;

use async_trait::async_trait;
use uuid::Uuid;

use crate::account::Account;
use crate::error::AuthError;
use crate::token::{MicrosoftRefreshToken, MinecraftAccessToken};

/// Tokens and hints saved for one account so it can be refreshed after a restart.
///
/// Empty for offline accounts — they have nothing to refresh.
#[derive(Clone, Default)]
pub struct StoredCredentials {
    /// Microsoft refresh token, the long-lived one.
    pub microsoft_refresh_token: Option<MicrosoftRefreshToken>,
    /// Cached Minecraft access token, if still worth keeping.
    pub minecraft_access_token: Option<MinecraftAccessToken>,
    /// Expiry of the cached Minecraft token, unix seconds.
    pub minecraft_expires_at: Option<i64>,
    /// Xbox user hash (`uhs`), needed to rebuild the identity token.
    pub xbox_user_hash: Option<String>,
}

impl fmt::Debug for StoredCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredCredentials")
            .field(
                "microsoft_refresh_token",
                &self
                    .microsoft_refresh_token
                    .as_ref()
                    .map(|_| "**redacted**"),
            )
            .field(
                "minecraft_access_token",
                &self.minecraft_access_token.as_ref().map(|_| "**redacted**"),
            )
            .field("minecraft_expires_at", &self.minecraft_expires_at)
            .field("xbox_user_hash", &self.xbox_user_hash)
            .finish()
    }
}

/// Persistence for accounts and their credentials.
///
/// Implementations must be safe to call from several tasks at once (`Send + Sync`) and
/// should keep metadata (the [`Account`] list) separate from secrets (the
/// [`StoredCredentials`]).
#[async_trait]
pub trait AccountStorage: Send + Sync {
    /// Returns every stored account.
    async fn list_accounts(&self) -> Result<Vec<Account>, AuthError>;

    /// Inserts or replaces an account by its local id.
    async fn upsert_account(&self, account: &Account) -> Result<(), AuthError>;

    /// Removes an account. Credentials are expected to be dropped separately.
    async fn remove_account(&self, id: Uuid) -> Result<(), AuthError>;

    /// Loads credentials for an account, if any are stored.
    async fn load_credentials(&self, id: Uuid) -> Result<Option<StoredCredentials>, AuthError>;

    /// Saves credentials for an account, replacing whatever was there.
    async fn save_credentials(
        &self,
        id: Uuid,
        credentials: &StoredCredentials,
    ) -> Result<(), AuthError>;

    /// Deletes credentials for an account. Succeeds if there were none.
    async fn delete_credentials(&self, id: Uuid) -> Result<(), AuthError>;

    /// Returns the id of the currently active account, if one is set.
    async fn active_account(&self) -> Result<Option<Uuid>, AuthError>;

    /// Sets (or clears, with `None`) the active account.
    async fn set_active_account(&self, id: Option<Uuid>) -> Result<(), AuthError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_debug_hides_tokens() {
        let credentials = StoredCredentials {
            microsoft_refresh_token: Some(MicrosoftRefreshToken::new("refresh-secret")),
            minecraft_access_token: Some(MinecraftAccessToken::new("minecraft-secret")),
            minecraft_expires_at: Some(1_700_000_000),
            xbox_user_hash: Some("1234567890".to_owned()),
        };

        let debug = format!("{credentials:?}");
        assert!(debug.contains("**redacted**"));
        assert!(!debug.contains("refresh-secret"));
        assert!(!debug.contains("minecraft-secret"));
    }
}
