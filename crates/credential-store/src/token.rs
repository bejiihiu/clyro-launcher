//! A provider token bundle: access token, optional refresh token, optional expiry.

use std::fmt;

use launcher_utils::Timestamp;

use crate::secret::Secret;

/// The three things an OAuth provider hands out, kept together but opaque.
///
/// Both tokens are [`Secret`]s, so they only leave through [`TokenBundle::access`] and
/// [`TokenBundle::refresh`]. The expiry is not a secret and is stored in the metadata
/// index so the UI can show "expires in 12 minutes" without touching the tokens.
pub struct TokenBundle {
    access: Secret,
    refresh: Option<Secret>,
    expires_at: Option<Timestamp>,
}

impl TokenBundle {
    /// Starts a bundle with the access token.
    pub fn new(access: impl Into<Secret>) -> Self {
        Self {
            access: access.into(),
            refresh: None,
            expires_at: None,
        }
    }

    /// Builds a bundle from all three parts, e.g. when reading it back from a store.
    pub fn from_parts(
        access: Secret,
        refresh: Option<Secret>,
        expires_at: Option<Timestamp>,
    ) -> Self {
        Self {
            access,
            refresh,
            expires_at,
        }
    }

    /// Adds a refresh token.
    pub fn with_refresh(mut self, refresh: impl Into<Secret>) -> Self {
        self.refresh = Some(refresh.into());
        self
    }

    /// Records when the access token expires.
    pub fn with_expires_at(mut self, expires_at: Timestamp) -> Self {
        self.expires_at = Some(expires_at);
        self
    }

    /// The access token.
    pub fn access(&self) -> &Secret {
        &self.access
    }

    /// The refresh token, if the provider issued one.
    pub fn refresh(&self) -> Option<&Secret> {
        self.refresh.as_ref()
    }

    /// The recorded expiry, if any.
    pub fn expires_at(&self) -> Option<Timestamp> {
        self.expires_at
    }

    /// Whether `now` is past the recorded expiry.
    pub fn is_expired(&self, now: Timestamp) -> bool {
        self.expires_at.is_some_and(|expiry| now >= expiry)
    }

    /// Splits the bundle into its parts, moving the secrets out.
    pub fn into_parts(self) -> (Secret, Option<Secret>, Option<Timestamp>) {
        (self.access, self.refresh, self.expires_at)
    }
}

impl From<Secret> for TokenBundle {
    fn from(access: Secret) -> Self {
        Self::new(access)
    }
}

impl fmt::Debug for TokenBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenBundle")
            .field("access", &"[REDACTED]")
            .field("refresh", &self.refresh.as_ref().map(|_| "[REDACTED]"))
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCESS: &str = "access-token-value";
    const REFRESH: &str = "refresh-token-value";

    #[test]
    fn debug_redacts_both_tokens() {
        let bundle = TokenBundle::new(ACCESS)
            .with_refresh(REFRESH)
            .with_expires_at(Timestamp::from_unix(1_000));
        let rendered = format!("{bundle:?}");
        assert!(!rendered.contains(ACCESS));
        assert!(!rendered.contains(REFRESH));
        assert!(rendered.contains("TokenBundle"));
        assert!(rendered.contains("1000"));
    }

    #[test]
    fn accessors_and_expiry() {
        let bundle = TokenBundle::new(ACCESS)
            .with_refresh(REFRESH)
            .with_expires_at(Timestamp::from_unix(1_000));
        assert_eq!(bundle.access().expose(), ACCESS);
        assert_eq!(bundle.refresh().unwrap().expose(), REFRESH);
        assert!(bundle.is_expired(Timestamp::from_unix(1_000)));
        assert!(!bundle.is_expired(Timestamp::from_unix(999)));
    }

    #[test]
    fn bundle_without_refresh_or_expiry() {
        let bundle = TokenBundle::new(ACCESS);
        assert!(bundle.refresh().is_none());
        assert!(bundle.expires_at().is_none());
        assert!(!bundle.is_expired(Timestamp::from_unix(i64::MAX)));
    }

    #[test]
    fn into_parts_keeps_the_values() {
        let bundle = TokenBundle::new(ACCESS).with_refresh(REFRESH);
        let (access, refresh, expires_at) = bundle.into_parts();
        assert_eq!(access.expose(), ACCESS);
        assert_eq!(refresh.unwrap().expose(), REFRESH);
        assert!(expires_at.is_none());
    }
}
