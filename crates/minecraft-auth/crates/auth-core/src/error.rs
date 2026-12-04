//! Errors, plus the Xbox `XErr` table.
//!
//! Every message here is meant for a human to read. None of them ever includes a token —
//! `AuthError` travels through logs and UIs, so it has to stay boring.

use uuid::Uuid;

/// Result alias used across the whole workspace.
pub type Result<T> = std::result::Result<T, AuthError>;

/// Something went wrong during authentication, storage or profile fetching.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AuthError {
    /// OAuth2 layer refused or failed the request.
    #[error("oauth error: {0}")]
    OAuth(String),

    /// Microsoft login returned an unexpected response.
    #[error("microsoft error: {0}")]
    Microsoft(String),

    /// Xbox Live user authentication failed.
    #[error("xbox live error: {0}")]
    XboxLive(String),

    /// XSTS authorization failed (often a policy issue, see [`xsts_error_from_xerr`]).
    #[error("xsts error: {0}")]
    Xsts(String),

    /// Minecraft services (login, entitlements, profile) failed.
    #[error("minecraft service error: {0}")]
    MinecraftService(String),

    /// Stored or supplied credentials are incomplete or unusable.
    #[error("invalid credentials")]
    InvalidCredentials,

    /// The profile payload is missing or malformed.
    #[error("invalid profile: {0}")]
    InvalidProfile(String),

    /// The account is fine but does not own Minecraft Java Edition.
    #[error("account does not own minecraft java edition")]
    EntitlementMissing,

    /// The token has expired and no refresh was possible.
    #[error("token expired")]
    TokenExpired,

    /// The storage backend failed.
    #[error("storage error: {0}")]
    Storage(String),

    /// No provider is registered under that id.
    #[error("unknown provider: {0}")]
    ProviderNotFound(String),

    /// The provider exists but does not do this operation.
    #[error("provider does not support this operation: {0}")]
    ProviderUnsupported(&'static str),

    /// Transport-level failure.
    #[error("network error: {0}")]
    Network(String),

    /// No account with that id is stored.
    #[error("account not found: {0}")]
    AccountNotFound(Uuid),

    /// The client is misconfigured (missing client id, unapproved Azure app, ...).
    #[error("configuration error: {0}")]
    Configuration(String),
}

/// Maps an Xbox `XErr` code to a human-readable error.
///
/// Unknown codes fall back to [`AuthError::Xsts`] with the raw code, which is still better
/// than swallowing it.
pub fn xsts_error_from_xerr(xerr: u32) -> AuthError {
    match xerr {
        2_148_916_227 | 2_148_916_233 | 2_148_916_235 | 2_148_916_236 | 2_148_916_237
        | 2_148_916_238 | 2_148_916_262 => AuthError::XboxLive(describe_xerr(xerr).to_owned()),
        _ => AuthError::Xsts(format!("Xbox Live returned XErr {xerr}")),
    }
}

/// Describes a known Xbox `XErr` code in one sentence.
///
/// Unknown codes return `"unknown Xbox Live error"`.
pub fn describe_xerr(xerr: u32) -> &'static str {
    match xerr {
        2_148_916_227 => "this account is banned from Xbox Live",
        2_148_916_233 => {
            "this Microsoft account has no Xbox profile yet; sign in once at xbox.com to create one"
        }
        2_148_916_235 => "Xbox Live is not available in this account's country",
        2_148_916_236 => "Xbox Live requires adult verification for this account (South Korea)",
        2_148_916_237 => "Xbox Live requires adult verification for this account (South Korea)",
        2_148_916_238 => {
            "this is a child account; an adult must add it to a Microsoft family group"
        }
        2_148_916_262 => "Xbox Live rejected the sign-in for an unknown reason",
        _ => "unknown Xbox Live error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banned_account_is_an_xbox_error() {
        let error = xsts_error_from_xerr(2_148_916_227);
        assert!(matches!(error, AuthError::XboxLive(message) if message.contains("banned")));
    }

    #[test]
    fn child_account_mentions_family() {
        let error = xsts_error_from_xerr(2_148_916_238);
        assert!(matches!(error, AuthError::XboxLive(message) if message.contains("family")));
    }

    #[test]
    fn every_known_code_has_a_description() {
        for code in [
            2_148_916_227,
            2_148_916_233,
            2_148_916_235,
            2_148_916_236,
            2_148_916_237,
            2_148_916_238,
            2_148_916_262,
        ] {
            assert_ne!(describe_xerr(code), "unknown Xbox Live error");
        }
    }

    #[test]
    fn unknown_code_is_reported_as_xsts_error() {
        let error = xsts_error_from_xerr(123);
        assert_eq!(describe_xerr(123), "unknown Xbox Live error");
        assert!(matches!(error, AuthError::Xsts(message) if message.contains("123")));
    }

    #[test]
    fn display_is_human_readable() {
        assert_eq!(
            AuthError::ProviderUnsupported("offline").to_string(),
            "provider does not support this operation: offline"
        );
        assert_eq!(
            AuthError::EntitlementMissing.to_string(),
            "account does not own minecraft java edition"
        );
    }
}
