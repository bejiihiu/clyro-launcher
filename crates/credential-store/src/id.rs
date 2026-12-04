//! Typed keys for credentials.
//!
//! A key is not free-form: the kind fixes how many parts it has, and each part has a
//! character set. That matters because the key becomes the *username* of an OS credential
//! entry. If `:` and control characters were allowed inside a part, a crafted provider or
//! account could shift the parsed kind, or write into a neighbouring entry.

use std::fmt;
use std::str::FromStr;

use crate::error::CredentialError;

const MAX_PROVIDER_LEN: usize = 64;
const MAX_ACCOUNT_LEN: usize = 128;

/// What kind of credential an id points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CredentialKind {
    /// An OAuth access token, e.g. `oauth:github:alice`.
    OAuth,
    /// A long-lived OAuth refresh token, e.g. `oauth_refresh:github:alice`.
    OAuthRefresh,
    /// A provider API key that has no account, e.g. `api_key:curseforge`.
    ApiKey,
}

impl CredentialKind {
    /// The wire spelling used in ids.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OAuth => "oauth",
            Self::OAuthRefresh => "oauth_refresh",
            Self::ApiKey => "api_key",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "oauth" => Some(Self::OAuth),
            "oauth_refresh" => Some(Self::OAuthRefresh),
            "api_key" => Some(Self::ApiKey),
            _ => None,
        }
    }
}

/// A validated, provider-scoped credential key.
///
/// Construct one with [`CredentialId::oauth`], [`CredentialId::oauth_refresh`],
/// [`CredentialId::api_key`] or [`CredentialId::parse`]. The `Display` form is the
/// canonical wire form and is what backends use as their lookup key.
///
/// The id is *not* a secret and may appear in logs, errors and metadata.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CredentialId {
    kind: CredentialKind,
    provider: String,
    account: Option<String>,
}

impl CredentialId {
    /// An OAuth access-token id: `oauth:{provider}:{account}`.
    pub fn oauth(
        provider: impl Into<String>,
        account: impl Into<String>,
    ) -> Result<Self, CredentialError> {
        Self::build(CredentialKind::OAuth, provider.into(), Some(account.into()))
    }

    /// An OAuth refresh-token id: `oauth_refresh:{provider}:{account}`.
    pub fn oauth_refresh(
        provider: impl Into<String>,
        account: impl Into<String>,
    ) -> Result<Self, CredentialError> {
        Self::build(
            CredentialKind::OAuthRefresh,
            provider.into(),
            Some(account.into()),
        )
    }

    /// A provider API-key id: `api_key:{provider}`.
    pub fn api_key(provider: impl Into<String>) -> Result<Self, CredentialError> {
        Self::build(CredentialKind::ApiKey, provider.into(), None)
    }

    /// Parses the canonical wire form.
    pub fn parse(value: &str) -> Result<Self, CredentialError> {
        let mut parts = value.split(':');
        let kind_text = parts
            .next()
            .ok_or_else(|| invalid("missing credential kind"))?;
        let kind =
            CredentialKind::parse(kind_text).ok_or_else(|| invalid("unknown credential kind"))?;

        let provider = parts
            .next()
            .ok_or_else(|| invalid("missing credential provider"))?;

        match kind {
            CredentialKind::OAuth | CredentialKind::OAuthRefresh => {
                let account = parts
                    .next()
                    .ok_or_else(|| invalid("missing credential account"))?;
                if parts.next().is_some() {
                    return Err(invalid("unexpected trailing id component"));
                }
                Self::build(kind, provider.to_owned(), Some(account.to_owned()))
            }
            CredentialKind::ApiKey => {
                if parts.next().is_some() {
                    return Err(invalid("api key ids do not take an account"));
                }
                Self::build(kind, provider.to_owned(), None)
            }
        }
    }

    fn build(
        kind: CredentialKind,
        provider: String,
        account: Option<String>,
    ) -> Result<Self, CredentialError> {
        validate_provider(&provider)?;
        if let Some(account) = &account {
            validate_account(account)?;
        }
        Ok(Self {
            kind,
            provider,
            account,
        })
    }

    /// What kind of credential this is.
    pub fn kind(&self) -> CredentialKind {
        self.kind
    }

    /// The provider slug, e.g. `github` or `curseforge`.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// The account part, when the kind has one.
    pub fn account(&self) -> Option<&str> {
        self.account.as_deref()
    }
}

impl fmt::Display for CredentialId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.kind.as_str())?;
        f.write_str(":")?;
        f.write_str(&self.provider)?;
        if let Some(account) = &self.account {
            f.write_str(":")?;
            f.write_str(account)?;
        }
        Ok(())
    }
}

impl FromStr for CredentialId {
    type Err = CredentialError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

fn validate_provider(value: &str) -> Result<(), CredentialError> {
    if value.is_empty() {
        return Err(invalid("provider is empty"));
    }
    if value.len() > MAX_PROVIDER_LEN {
        return Err(invalid("provider is too long"));
    }
    let Some(first) = value.chars().next() else {
        return Err(invalid("provider is empty"));
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(invalid(
            "provider must start with a lowercase letter or a digit",
        ));
    }
    if !value
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
    {
        return Err(invalid("provider has a forbidden character"));
    }
    Ok(())
}

fn validate_account(value: &str) -> Result<(), CredentialError> {
    if value.is_empty() {
        return Err(invalid("account is empty"));
    }
    if value.len() > MAX_ACCOUNT_LEN {
        return Err(invalid("account is too long"));
    }
    if value.trim() != value {
        return Err(invalid("account has leading or trailing whitespace"));
    }
    if value.chars().any(|c| c == ':' || c.is_control()) {
        return Err(invalid("account has a forbidden character"));
    }
    Ok(())
}

fn invalid(reason: &'static str) -> CredentialError {
    CredentialError::InvalidId { reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_round_trip() {
        let id = CredentialId::oauth("github", "alice@example.com").unwrap();
        assert_eq!(id.kind(), CredentialKind::OAuth);
        assert_eq!(id.provider(), "github");
        assert_eq!(id.account(), Some("alice@example.com"));
        assert_eq!(id.to_string(), "oauth:github:alice@example.com");
        assert_eq!(CredentialId::parse(&id.to_string()).unwrap(), id);
    }

    #[test]
    fn api_key_has_no_account() {
        let id = CredentialId::api_key("curseforge").unwrap();
        assert_eq!(id.to_string(), "api_key:curseforge");
        assert_eq!(id.account(), None);
        assert_eq!("api_key:curseforge".parse::<CredentialId>().unwrap(), id);
    }

    #[test]
    fn refresh_kind_is_distinct() {
        let access = CredentialId::oauth("github", "alice").unwrap();
        let refresh = CredentialId::oauth_refresh("github", "alice").unwrap();
        assert_ne!(access, refresh);
        assert_eq!(refresh.to_string(), "oauth_refresh:github:alice");
    }

    #[test]
    fn rejects_wrong_arity() {
        assert!(CredentialId::parse("api_key:github:alice").is_err());
        assert!(CredentialId::parse("oauth:github").is_err());
        assert!(CredentialId::parse("oauth:github:alice:extra").is_err());
        assert!(CredentialId::parse("oauth::alice").is_err());
        assert!(CredentialId::parse("oauth:github:").is_err());
        assert!(CredentialId::parse("").is_err());
        assert!(CredentialId::parse(":github").is_err());
    }

    #[test]
    fn rejects_unknown_kinds() {
        assert!(CredentialId::parse("token:github:alice").is_err());
        assert!(CredentialId::parse("OAuth:github:alice").is_err());
    }

    #[test]
    fn rejects_bad_providers() {
        assert!(CredentialId::api_key("").is_err());
        assert!(CredentialId::api_key("GitHub").is_err());
        assert!(CredentialId::api_key(".github").is_err());
        assert!(CredentialId::api_key("git hub").is_err());
        assert!(CredentialId::api_key("github:evil").is_err());
        assert!(CredentialId::api_key("a".repeat(MAX_PROVIDER_LEN + 1)).is_err());
    }

    #[test]
    fn rejects_bad_accounts() {
        assert!(CredentialId::oauth("github", "").is_err());
        assert!(CredentialId::oauth("github", " alice").is_err());
        assert!(CredentialId::oauth("github", "alice ").is_err());
        assert!(CredentialId::oauth("github", "alice:evil").is_err());
        assert!(CredentialId::oauth("github", "alice\n").is_err());
        assert!(CredentialId::oauth("github", "a".repeat(MAX_ACCOUNT_LEN + 1)).is_err());
    }

    #[test]
    fn accepts_mail_and_uuid_accounts() {
        assert!(CredentialId::oauth("github", "alice@example.com").is_ok());
        assert!(CredentialId::oauth("modrinth", "069a79f4-44e9-4726-a5be-fca90e38aaf5").is_ok());
        assert!(CredentialId::oauth("gitlab", "group/subgroup").is_ok());
    }

    #[test]
    fn the_invariant_matches_the_display_form() {
        for raw in [
            "oauth:github:alice",
            "oauth_refresh:github:alice",
            "api_key:modrinth",
        ] {
            assert_eq!(CredentialId::parse(raw).unwrap().to_string(), raw);
        }
    }
}
