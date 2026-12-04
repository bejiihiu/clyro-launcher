//! Sessions: what a provider hands back after a successful login.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::account::Account;
use crate::storage::StoredCredentials;
use crate::token::MinecraftAccessToken;

/// How much a session can be trusted, licensing-wise.
///
/// This exists so an offline session can never be mistaken for a licensed one. The
/// launcher can show "offline mode" honestly instead of inventing a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LicenseStatus {
    /// The account owns Minecraft Java Edition (Microsoft chain said so).
    Licensed,
    /// No license was checked because there is no real login behind this session.
    Offline,
    /// The provider could not tell; treat it as unlicensed until proven otherwise.
    Unknown,
}

/// Everything needed to launch the game for one account.
#[derive(Debug, Clone)]
pub struct AuthSession {
    /// The account this session belongs to.
    pub account: Account,
    /// Minecraft access token. `None` for offline sessions, which have no token at all.
    pub minecraft_access_token: Option<MinecraftAccessToken>,
    /// Expiry of the session, unix seconds.
    pub expires_at: i64,
    /// Credentials worth persisting so the session can be refreshed later.
    pub credentials: StoredCredentials,
    /// License verdict for this session.
    pub license: LicenseStatus,
}

impl AuthSession {
    /// Safety margin: a token that expires within a minute is already considered dead.
    const EXPIRY_MARGIN_SECS: i64 = 60;

    /// Returns `true` when `now` is at or past `expires_at` minus the safety margin.
    ///
    /// The margin keeps a request from dying in flight because the token expired between
    /// the check and the actual call.
    pub fn is_expired_at(&self, now: i64) -> bool {
        now >= self.expires_at.saturating_sub(Self::EXPIRY_MARGIN_SECS)
    }

    /// Seconds left until `expires_at` (negative once it has passed).
    pub fn expires_in(&self, now: i64) -> i64 {
        self.expires_at.saturating_sub(now)
    }
}

/// Device-code flow prompt: what to show the user while they log in in a browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCodePrompt {
    /// Page the user should open.
    pub verification_uri: String,
    /// Short code the user types on that page.
    pub user_code: String,
    /// How long the code stays valid.
    pub expires_in: Duration,
    /// Ready-to-show instructions from Microsoft.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(expires_at: i64) -> AuthSession {
        AuthSession {
            account: Account::new(
                crate::AccountProvider::Offline,
                crate::MinecraftProfile {
                    uuid: uuid::Uuid::nil(),
                    username: "Steve".to_owned(),
                    skin: None,
                },
            ),
            minecraft_access_token: None,
            expires_at,
            credentials: StoredCredentials::default(),
            license: LicenseStatus::Offline,
        }
    }

    #[test]
    fn expiry_keeps_a_one_minute_margin() {
        let session = session(1_000);

        assert!(!session.is_expired_at(939));
        assert!(session.is_expired_at(940));
        assert!(session.is_expired_at(1_000));
        assert!(session.is_expired_at(5_000));
    }

    #[test]
    fn expiry_is_safe_at_the_extremes() {
        let session = session(i64::MAX);
        assert!(!session.is_expired_at(0));
        assert_eq!(session.expires_in(0), i64::MAX);
    }

    #[test]
    fn expires_in_counts_down() {
        let session = session(1_000);
        assert_eq!(session.expires_in(400), 600);
        assert_eq!(session.expires_in(1_200), -200);
    }
}
