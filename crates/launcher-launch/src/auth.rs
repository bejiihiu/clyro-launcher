//! Authentication values that go into the game arguments.
//!
//! The access token is needed in argv because Minecraft itself expects it, but
//! it must never survive in `Debug`, an event, a ring-buffer line or a log
//! file. [`LaunchAuth`] keeps it in a [`SecretString`] and hands out only the
//! redaction map a log writer needs. Offline sessions carry no token at all,
//! which is a property of the account, not an error.

use std::fmt;

use auth_core::{AccountProvider, AuthSession};
use secrecy::{ExposeSecret, SecretString};
use uuid::Uuid;

use crate::error::LaunchError;

/// Shortest secret value the redactor will scrub.
///
/// Every non-empty token is scrubbed. Minecraft access tokens are long
/// JWT-like strings; refusing to scrub a short one would leak it.
pub const MIN_REDACT_LEN: usize = 1;

/// Which identity chain produced the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UserType {
    /// Microsoft account through Xbox Live.
    Msa,
    /// Legacy Mojang account (kept for old versions and imported profiles).
    Legacy,
    /// Local offline profile.
    Offline,
}

impl UserType {
    /// Value written to `--userType`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Msa => "msa",
            Self::Legacy => "legacy",
            Self::Offline => "offline",
        }
    }
}

impl fmt::Display for UserType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Everything the game arguments need to know about the player.
#[derive(Clone)]
pub struct LaunchAuth {
    username: String,
    uuid: Uuid,
    access_token: Option<SecretString>,
    user_type: UserType,
    xuid: Option<String>,
}

impl LaunchAuth {
    /// Build a validated identity.
    ///
    /// The username is a display string that ends up in argv, so it may not be
    /// empty or contain control characters. The UUID is stored as a value and
    /// rendered without dashes, which is what Minecraft expects.
    pub fn new(
        username: impl Into<String>,
        uuid: Uuid,
        access_token: Option<SecretString>,
        user_type: UserType,
        xuid: Option<String>,
    ) -> Result<Self, LaunchError> {
        let username = username.into();
        if username.trim().is_empty() {
            return Err(LaunchError::invalid_field(
                "auth.username",
                "must not be empty",
            ));
        }
        if username.chars().any(char::is_control) {
            return Err(LaunchError::invalid_field(
                "auth.username",
                "must not contain control characters",
            ));
        }
        if username.chars().count() > 64 {
            return Err(LaunchError::invalid_field(
                "auth.username",
                "must be at most 64 characters",
            ));
        }

        if user_type == UserType::Offline && access_token.is_some() {
            return Err(LaunchError::invalid_field(
                "auth.accessToken",
                "an offline identity must not carry a token",
            ));
        }

        if let Some(xuid) = &xuid
            && (xuid.is_empty() || xuid.chars().any(|c| !c.is_ascii_digit()))
        {
            return Err(LaunchError::invalid_field(
                "auth.xuid",
                "must be a non-empty decimal string when present",
            ));
        }

        Ok(Self {
            username,
            uuid,
            access_token,
            user_type,
            xuid,
        })
    }

    /// Local offline identity. It has no token by construction.
    pub fn offline(username: impl Into<String>, uuid: Uuid) -> Result<Self, LaunchError> {
        Self::new(username, uuid, None, UserType::Offline, None)
    }

    /// Build from an authenticated session without ever formatting its token.
    ///
    /// An offline session is turned into an offline identity and its token, if
    /// a bug ever put one there, is dropped. Xbox user hashes are not the
    /// numeric `xuid` the game wants, so `xuid` stays `None` here; call
    /// [`with_xuid`] when the account layer has the real value.
    ///
    /// [`with_xuid`]: LaunchAuth::with_xuid
    pub fn from_session(session: &AuthSession) -> Result<Self, LaunchError> {
        let offline = matches!(session.account.provider, AccountProvider::Offline);
        let user_type = if offline {
            UserType::Offline
        } else {
            UserType::Msa
        };
        let token = if offline {
            None
        } else {
            session
                .minecraft_access_token
                .clone()
                .map(auth_core::MinecraftAccessToken::into_secret)
        };

        Self::new(
            session.account.profile.username.clone(),
            session.account.profile.uuid,
            token,
            user_type,
            None,
        )
    }

    /// Attach the numeric Xbox user id.
    #[must_use]
    pub fn with_xuid(mut self, xuid: Option<String>) -> Self {
        self.xuid = xuid.filter(|value| !value.is_empty());
        self
    }

    /// In-game name.
    pub fn username(&self) -> &str {
        &self.username
    }

    /// Profile UUID.
    pub const fn uuid(&self) -> Uuid {
        self.uuid
    }

    /// UUID without dashes, as Minecraft expects it in `--uuid`.
    pub fn uuid_hex(&self) -> String {
        self.uuid.simple().to_string()
    }

    /// Raw token, for the one place that builds argv.
    pub fn access_token(&self) -> Option<&str> {
        self.access_token.as_ref().map(SecretString::expose_secret)
    }

    /// Identity chain.
    pub const fn user_type(&self) -> UserType {
        self.user_type
    }

    /// Numeric Xbox user id, when known.
    pub fn xuid(&self) -> Option<&str> {
        self.xuid.as_deref()
    }

    /// Values a log writer must scrub from captured lines.
    pub fn redaction_map(&self) -> AuthRedactionMap {
        let mut secrets = Vec::new();
        if let Some(token) = &self.access_token {
            secrets.push(token.clone());
        }
        AuthRedactionMap::new(secrets)
    }
}

impl fmt::Debug for LaunchAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LaunchAuth")
            .field("username", &self.username)
            .field("uuid", &self.uuid)
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "**redacted**"),
            )
            .field("user_type", &self.user_type)
            .field("xuid", &self.xuid)
            .finish()
    }
}

/// Secret values to replace in captured output and log headers.
///
/// The map deliberately exposes only a `redact` operation and a redacted
/// `Debug`; there is no iterator over the raw values.
#[derive(Clone, Default)]
pub struct AuthRedactionMap {
    secrets: Vec<SecretString>,
}

impl AuthRedactionMap {
    /// Build a map from candidate secrets.
    ///
    /// Empty values are skipped (see [`MIN_REDACT_LEN`]); duplicates are
    /// removed so a line is not scanned twice for the same token.
    pub fn new(secrets: impl IntoIterator<Item = SecretString>) -> Self {
        let mut values = Vec::new();
        for secret in secrets {
            let raw = secret.expose_secret();
            if raw.len() < MIN_REDACT_LEN
                || values
                    .iter()
                    .any(|value: &SecretString| value.expose_secret() == raw)
            {
                continue;
            }
            values.push(secret);
        }
        // longest first: a shorter prefix of a longer token must not split it
        values.sort_by_key(|secret| std::cmp::Reverse(secret.expose_secret().len()));
        Self { secrets: values }
    }

    /// True when there is nothing to scrub.
    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }

    /// Number of tracked secrets.
    pub fn len(&self) -> usize {
        self.secrets.len()
    }

    /// Replace every tracked secret in `text`.
    pub fn redact(&self, text: &str) -> String {
        let mut output = text.to_owned();
        for secret in &self.secrets {
            output = output.replace(secret.expose_secret(), "***");
        }
        output
    }
}

impl fmt::Debug for AuthRedactionMap {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthRedactionMap")
            .field("secrets", &self.secrets.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuid() -> Uuid {
        Uuid::parse_str("069a79f4-44e9-4726-a5be-fca90e38aaf5").expect("uuid")
    }

    #[test]
    fn debug_redacts_the_token() {
        let auth = LaunchAuth::new(
            "Steve",
            uuid(),
            Some(SecretString::from("super-secret-token-value")),
            UserType::Msa,
            Some("1234567890".to_owned()),
        )
        .expect("auth");
        let debug = format!("{auth:?}");
        assert!(debug.contains("Steve"));
        assert!(debug.contains("**redacted**"));
        assert!(!debug.contains("super-secret"));
        assert!(debug.contains("Msa"));
    }

    #[test]
    fn offline_has_no_token_and_rejects_one() {
        let auth = LaunchAuth::offline("Alex", uuid()).expect("offline");
        assert_eq!(auth.user_type(), UserType::Offline);
        assert!(auth.access_token().is_none());
        assert!(auth.redaction_map().is_empty());

        let error = LaunchAuth::new(
            "Alex",
            uuid(),
            Some(SecretString::from("token")),
            UserType::Offline,
            None,
        )
        .expect_err("offline token must be rejected");
        assert_eq!(
            error.category(),
            crate::error::LaunchErrorCategory::Validation
        );
    }

    #[test]
    fn uuid_is_rendered_without_dashes() {
        let auth = LaunchAuth::offline("Alex", uuid()).expect("offline");
        assert_eq!(auth.uuid_hex(), "069a79f444e94726a5befca90e38aaf5");
    }

    #[test]
    fn redaction_replaces_longest_secret_first() {
        let map = AuthRedactionMap::new([
            SecretString::from("token-abc-123"),
            SecretString::from("token-abc"),
        ]);
        assert_eq!(map.len(), 2);
        let text = map.redact("before token-abc-123 after");
        assert_eq!(text, "before *** after");
        assert!(!text.contains("token-abc"));
    }

    #[test]
    fn empty_secrets_are_ignored() {
        let map = AuthRedactionMap::new([SecretString::from("")]);
        assert!(map.is_empty());
        assert_eq!(map.redact("nothing to redact"), "nothing to redact");
    }

    #[test]
    fn sessions_become_launch_auth_without_leaking() {
        let session = AuthSession {
            account: auth_core::Account::new(
                AccountProvider::Offline,
                auth_core::MinecraftProfile {
                    uuid: uuid(),
                    username: "Alex".to_owned(),
                    skin: None,
                },
            ),
            minecraft_access_token: None,
            expires_at: 0,
            credentials: auth_core::StoredCredentials::default(),
            license: auth_core::LicenseStatus::Offline,
        };
        let auth = LaunchAuth::from_session(&session).expect("session");
        assert_eq!(auth.user_type(), UserType::Offline);
        assert_eq!(auth.username(), "Alex");
        assert!(auth.access_token().is_none());
    }
}
