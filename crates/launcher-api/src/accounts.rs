//! Account commands over `minecraft-auth`.
//!
//! Tokens never cross this boundary. The facade hands the UI account metadata and
//! session facts only; the launch engine receives the token directly from the auth
//! crate through [`launcher_launch::LaunchAuth`].

use launcher_launch::LaunchAuth;
use launcher_utils::OperationId;
use minecraft_auth::{Account, AccountProvider, DeviceCodePrompt, LicenseStatus};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{ApiError, ApiErrorCode};
use crate::events::{AccountEvent, LauncherEvent};
use crate::launcher::Launcher;

/// Non-secret account metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountInfo {
    /// Local account id.
    pub id: Uuid,
    /// In-game name.
    pub username: String,
    /// Minecraft profile UUID.
    pub uuid: Uuid,
    /// `microsoft` or `offline`.
    pub provider: String,
    /// Whether this is the active account.
    pub active: bool,
    /// Last use, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
}

impl AccountInfo {
    fn new(account: &Account, active: bool) -> Self {
        Self {
            id: account.id,
            username: account.profile.username.clone(),
            uuid: account.profile.uuid,
            provider: provider_label(account.provider).to_owned(),
            active,
            last_used_at: account.last_used_at,
        }
    }
}

/// What the launch would use, without the token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    /// Local account id.
    pub account_id: Uuid,
    /// In-game name.
    pub username: String,
    /// Minecraft profile UUID.
    pub uuid: Uuid,
    /// `licensed`, `offline` or `unknown`.
    pub license: String,
    /// Unix expiry of the access token.
    pub expires_at: i64,
}

impl SessionInfo {
    fn new(session: &minecraft_auth::AuthSession) -> Self {
        Self {
            account_id: session.account.id,
            username: session.account.profile.username.clone(),
            uuid: session.account.profile.uuid,
            license: license_label(session.license).to_owned(),
            expires_at: session.expires_at,
        }
    }
}

impl Launcher {
    /// Every stored account.
    pub async fn accounts(&self) -> Result<Vec<AccountInfo>, ApiError> {
        let active = self.inner.auth.get_active_account().await?.map(|a| a.id);
        Ok(self
            .inner
            .auth
            .get_accounts()
            .await?
            .iter()
            .map(|account| AccountInfo::new(account, Some(account.id) == active))
            .collect())
    }

    /// Run the Microsoft device-code flow with a UI callback.
    pub async fn add_microsoft_account<F>(&self, on_prompt: F) -> Result<AccountInfo, ApiError>
    where
        F: Fn(DeviceCodePrompt) + Send + Sync + 'static,
    {
        if self.inner.config.client_id.is_none() {
            return Err(ApiError::new(
                ApiErrorCode::MicrosoftNotConfigured,
                "a Microsoft client id must be configured before signing in",
            ));
        }
        self.require_online()?;
        let operation = OperationId::new();
        let account = self.inner.auth.add_microsoft_with_prompt(on_prompt).await?;
        self.emit(LauncherEvent::Account {
            operation,
            event: AccountEvent::Added {
                account_id: account.id,
                provider: provider_label(account.provider).to_owned(),
            },
        });
        Ok(AccountInfo::new(&account, false))
    }

    /// Create an offline profile.
    pub async fn add_offline_account(&self, username: &str) -> Result<AccountInfo, ApiError> {
        let operation = OperationId::new();
        let account = self.inner.auth.add_offline(username).await?;
        self.emit(LauncherEvent::Account {
            operation,
            event: AccountEvent::Added {
                account_id: account.id,
                provider: provider_label(account.provider).to_owned(),
            },
        });
        Ok(AccountInfo::new(&account, false))
    }

    /// Remove an account and its credentials.
    pub async fn remove_account(&self, account_id: Uuid) -> Result<(), ApiError> {
        let operation = OperationId::new();
        self.inner.auth.remove(account_id).await?;
        self.emit(LauncherEvent::Account {
            operation,
            event: AccountEvent::Removed { account_id },
        });
        Ok(())
    }

    /// Set or clear the active account.
    pub async fn set_active_account(&self, account_id: Option<Uuid>) -> Result<(), ApiError> {
        let operation = OperationId::new();
        self.inner.auth.set_active_account(account_id).await?;
        self.emit(LauncherEvent::Account {
            operation,
            event: AccountEvent::ActiveChanged { account_id },
        });
        Ok(())
    }

    /// Refresh one account through its provider.
    pub async fn refresh_account(&self, account_id: Uuid) -> Result<AccountInfo, ApiError> {
        let operation = OperationId::new();
        let account = self.inner.auth.refresh(account_id).await?;
        let session = self.inner.auth.get_session(account_id).await?;
        self.emit(LauncherEvent::Account {
            operation,
            event: AccountEvent::Refreshed {
                account_id,
                expires_at: session.expires_at,
            },
        });
        let active = self.inner.auth.get_active_account().await?.map(|a| a.id);
        Ok(AccountInfo::new(&account, Some(account.id) == active))
    }

    /// Session facts for the active account, never the token.
    pub async fn active_session(&self) -> Result<Option<SessionInfo>, ApiError> {
        let Some(account) = self.inner.auth.get_active_account().await? else {
            return Ok(None);
        };
        let session = self.inner.auth.get_session(account.id).await?;
        Ok(Some(SessionInfo::new(&session)))
    }

    /// Session facts for one account, never the token.
    pub async fn session_for(&self, account_id: Uuid) -> Result<SessionInfo, ApiError> {
        let session = self.inner.auth.get_session(account_id).await?;
        Ok(SessionInfo::new(&session))
    }

    /// Build the launch identity from the active account.
    pub(crate) async fn active_launch_auth(&self) -> Result<LaunchAuth, ApiError> {
        let account = self.inner.auth.get_active_account().await?.ok_or_else(|| {
            ApiError::new(
                ApiErrorCode::Authentication,
                "no active account; add one before launching",
            )
        })?;
        let session = self.inner.auth.get_session(account.id).await?;
        Ok(LaunchAuth::from_session(&session)?)
    }
}

fn provider_label(provider: AccountProvider) -> &'static str {
    match provider {
        AccountProvider::Microsoft => "microsoft",
        AccountProvider::Offline => "offline",
        _ => "unknown",
    }
}

fn license_label(license: LicenseStatus) -> &'static str {
    match license {
        LicenseStatus::Licensed => "licensed",
        LicenseStatus::Offline => "offline",
        LicenseStatus::Unknown => "unknown",
        _ => "unknown",
    }
}
