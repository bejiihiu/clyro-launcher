#![forbid(unsafe_code)]
//! Core types for `minecraft-auth`.
//!
//! This crate holds everything the providers and the facade agree on: accounts,
//! profiles, secret token newtypes, sessions, the storage trait, the provider trait and
//! the shared error type. It has no network code and no filesystem code, which makes it
//! the easy place to write tests against.
//!
//! ```
//! use auth_core::{Account, AccountProvider, MinecraftProfile, validate_username};
//!
//! validate_username("Steve").unwrap();
//! let account = Account::new(
//!     AccountProvider::Offline,
//!     MinecraftProfile {
//!         uuid: uuid::Uuid::nil(),
//!         username: "Steve".to_owned(),
//!         skin: None,
//!     },
//! );
//! assert!(account.is_offline());
//! ```

pub mod account;
pub mod error;
pub mod profile;
pub mod provider;
pub mod session;
pub mod storage;
pub mod token;

use std::time::{SystemTime, UNIX_EPOCH};

pub use account::{Account, AccountProvider, MinecraftProfile};
pub use error::{AuthError, Result, describe_xerr, xsts_error_from_xerr};
pub use profile::{
    InvalidUsername, USERNAME_MAX_LEN, USERNAME_MIN_LEN, sanitize_username, validate_username,
};
pub use provider::AuthProvider;
pub use session::{AuthSession, DeviceCodePrompt, LicenseStatus};
pub use storage::{AccountStorage, StoredCredentials};
pub use token::{
    MicrosoftAccessToken, MicrosoftRefreshToken, MinecraftAccessToken, XboxLiveToken, XstsToken,
};

/// Current unix timestamp in seconds.
///
/// Falls back to `0` if the system clock is set before the epoch. A zero timestamp makes
/// every session look expired, which is a safe failure mode for an auth library.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_is_plausible() {
        // 2024-01-01, sanity floor so a broken clock does not slip through.
        assert!(now_unix() > 1_704_067_200);
    }

    #[test]
    fn account_serde_has_no_tokens_and_roundtrips() {
        let mut account = Account::new(
            AccountProvider::Microsoft,
            MinecraftProfile {
                uuid: uuid::Uuid::nil(),
                username: "Steve".to_owned(),
                skin: Some("https://textures.minecraft.net/texture/abc".to_owned()),
            },
        );
        account.touch(1_700_000_000);

        let json = serde_json::to_string(&account).unwrap();
        assert!(!json.contains("token"));
        assert!(json.contains("\"provider\":\"microsoft\""));

        let parsed: Account = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, account);
    }

    #[test]
    fn account_touch_sets_last_used() {
        let mut account = Account::new(
            AccountProvider::Offline,
            MinecraftProfile {
                uuid: uuid::Uuid::nil(),
                username: "Steve".to_owned(),
                skin: None,
            },
        );
        assert!(account.last_used_at.is_none());
        account.touch(42);
        assert_eq!(account.last_used_at, Some(42));
    }
}
