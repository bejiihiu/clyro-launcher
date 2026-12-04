//! Shared bits: the private credentials DTO and the key naming scheme.
//!
//! `StoredCredentials` deliberately does not implement `Serialize`; this module is the
//! only place that knows how to turn it into bytes and back.

use auth_core::{AuthError, MicrosoftRefreshToken, MinecraftAccessToken, StoredCredentials};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Secret-store key for one account's credentials.
pub(crate) fn credentials_key(account_id: Uuid) -> String {
    format!("account:{account_id}:credentials")
}

/// Wire format for credentials. Tokens leave their wrapper types only here.
///
/// No `Debug` on purpose — a stray `{:?}` should not be able to print a refresh token.
#[derive(Serialize, Deserialize)]
pub(crate) struct StoredCredentialsDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    microsoft_refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    minecraft_access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    minecraft_expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    xbox_user_hash: Option<String>,
}

impl StoredCredentialsDto {
    pub(crate) fn from_credentials(credentials: &StoredCredentials) -> Self {
        Self {
            microsoft_refresh_token: credentials
                .microsoft_refresh_token
                .as_ref()
                .map(|token| token.expose().to_owned()),
            minecraft_access_token: credentials
                .minecraft_access_token
                .as_ref()
                .map(|token| token.expose().to_owned()),
            minecraft_expires_at: credentials.minecraft_expires_at,
            xbox_user_hash: credentials.xbox_user_hash.clone(),
        }
    }

    pub(crate) fn into_credentials(self) -> StoredCredentials {
        StoredCredentials {
            microsoft_refresh_token: self.microsoft_refresh_token.map(MicrosoftRefreshToken::new),
            minecraft_access_token: self.minecraft_access_token.map(MinecraftAccessToken::new),
            minecraft_expires_at: self.minecraft_expires_at,
            xbox_user_hash: self.xbox_user_hash,
        }
    }
}

/// Serialize credentials for a secret store. Errors stay vague on purpose.
pub(crate) fn credentials_to_json(credentials: &StoredCredentials) -> Result<String, AuthError> {
    serde_json::to_string(&StoredCredentialsDto::from_credentials(credentials))
        .map_err(|_| AuthError::Storage("failed to serialize credentials".to_owned()))
}

/// Parse credentials coming back from a secret store.
pub(crate) fn credentials_from_json(raw: &str) -> Result<StoredCredentials, AuthError> {
    serde_json::from_str::<StoredCredentialsDto>(raw)
        .map(StoredCredentialsDto::into_credentials)
        .map_err(|_| AuthError::Storage("stored credentials are malformed".to_owned()))
}
