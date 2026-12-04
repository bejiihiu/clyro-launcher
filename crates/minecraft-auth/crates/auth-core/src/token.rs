//! Secret token newtypes.
//!
//! Every stage of the Microsoft chain has its own token type, so a function can ask for
//! "an XSTS token" and the compiler keeps you from passing a Minecraft token there. All of
//! them hold their value in a [`SecretString`]: no `Debug`, no `Display`, no `Serialize` —
//! the only way out is [`MicrosoftAccessToken::expose`] and friends.

use secrecy::{ExposeSecret, SecretString};

macro_rules! secret_token {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone)]
        pub struct $name(SecretString);

        impl $name {
            /// Wraps a raw token value.
            pub fn new(value: impl Into<String>) -> Self {
                Self(SecretString::from(value.into()))
            }

            /// Returns the raw token. Only call this when you are about to send it to the
            /// service that issued it.
            pub fn expose(&self) -> &str {
                self.0.expose_secret()
            }

            /// Unwraps the token into a [`SecretString`] without exposing it.
            pub fn into_secret(self) -> SecretString {
                self.0
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(concat!(stringify!($name), "(**redacted**)"))
            }
        }
    };
}

secret_token! {
    /// Microsoft OAuth2 access token from the `consumers` tenant.
    ///
    /// Short-lived. It is the input for the Xbox Live user authentication step and is
    /// useless to anyone else once it expires.
    MicrosoftAccessToken
}

secret_token! {
    /// Microsoft OAuth2 refresh token.
    ///
    /// Long-lived and the most sensitive thing this crate stores: it can mint fresh access
    /// tokens without the user. Goes to the OS secret store, never to a JSON file.
    MicrosoftRefreshToken
}

secret_token! {
    /// Xbox Live user token (the `Token` field of `user.auth.xboxlive.com/user/authenticate`).
    XboxLiveToken
}

secret_token! {
    /// Minecraft access token from `api.minecraftservices.com/authentication/login_with_xbox`.
    ///
    /// This is what goes into `Authorization: Bearer ...` when talking to Mojang.
    MinecraftAccessToken
}

/// XSTS token plus the user hash that must travel with it.
///
/// The identity token Mojang wants looks like `XBL3.0 x=<user_hash>;<token>`, so both
/// halves live in one type and [`XstsToken::identity_token`] builds the header value.
#[derive(Clone)]
pub struct XstsToken {
    token: SecretString,
    user_hash: String,
}

impl XstsToken {
    /// Creates a token from the XSTS `Token` and the `uhs` claim of its display claims.
    pub fn new(token: impl Into<String>, user_hash: impl Into<String>) -> Self {
        Self {
            token: SecretString::from(token.into()),
            user_hash: user_hash.into(),
        }
    }

    /// Returns the raw XSTS token.
    pub fn expose(&self) -> &str {
        self.token.expose_secret()
    }

    /// Returns the user hash (`uhs`) that belongs to this token.
    pub fn user_hash(&self) -> &str {
        &self.user_hash
    }

    /// Builds the `identityToken` value for the Minecraft login request:
    /// `XBL3.0 x=<user_hash>;<token>`.
    pub fn identity_token(&self) -> SecretString {
        SecretString::from(format!("XBL3.0 x={};{}", self.user_hash, self.expose()))
    }

    /// Unwraps the raw XSTS token into a [`SecretString`].
    pub fn into_secret(self) -> SecretString {
        self.token
    }
}

impl std::fmt::Debug for XstsToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("XstsToken(**redacted**)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_the_secret() {
        let token = MicrosoftRefreshToken::new("M.R3_BAY.super-secret-refresh");

        let debug = format!("{token:?}");
        assert_eq!(debug, "MicrosoftRefreshToken(**redacted**)");
        assert!(!debug.contains("super-secret"));

        assert_eq!(
            format!("{:?}", MicrosoftAccessToken::new("ms-access")),
            "MicrosoftAccessToken(**redacted**)"
        );
        assert_eq!(
            format!("{:?}", XboxLiveToken::new("xbl")),
            "XboxLiveToken(**redacted**)"
        );
        assert_eq!(
            format!("{:?}", MinecraftAccessToken::new("mc")),
            "MinecraftAccessToken(**redacted**)"
        );
        assert_eq!(
            format!("{:?}", XstsToken::new("xsts", "uhs")),
            "XstsToken(**redacted**)"
        );
    }

    #[test]
    fn xsts_token_exposes_parts_separately() {
        let token = XstsToken::new("the-token", "the-hash");

        assert_eq!(token.expose(), "the-token");
        assert_eq!(token.user_hash(), "the-hash");
        assert_eq!(
            token.identity_token().expose_secret(),
            "XBL3.0 x=the-hash;the-token"
        );
    }

    #[test]
    fn into_secret_keeps_the_value() {
        let secret = MinecraftAccessToken::new("mc-token").into_secret();
        assert_eq!(secret.expose_secret(), "mc-token");

        let secret = XstsToken::new("xsts-token", "hash").into_secret();
        assert_eq!(secret.expose_secret(), "xsts-token");
    }
}
