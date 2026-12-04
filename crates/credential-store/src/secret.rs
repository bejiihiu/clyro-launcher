//! The one type a secret value is allowed to live in.

use std::fmt;

use secrecy::{ExposeSecret, SecretString};

/// A credential value (OAuth access/refresh token, API key, anything else).
///
/// The string is held in a [`secrecy::SecretString`], which zeroises the buffer when the
/// value is dropped. There is deliberately no `Display`, no `Serialize` and no `Clone`:
/// the only way to read the value is [`Secret::expose`], and the only things that should
/// call it are the transport that sends the token and the storage backend that writes it.
///
/// Debug output is a fixed marker, so a stray `{:?}` in a log or an error message cannot
/// print the value.
pub struct Secret(SecretString);

impl Secret {
    /// Wraps a raw value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(SecretString::from(value.into()))
    }

    /// Returns the raw value.
    ///
    /// Call this only where the value actually has to leave the process, such as an
    /// `Authorization` header or a write to the OS credential store.
    pub fn expose(&self) -> &str {
        self.0.expose_secret()
    }

    /// Whether the secret has zero length.
    ///
    /// Length is not sensitive; the value still is.
    pub fn is_empty(&self) -> bool {
        self.expose().is_empty()
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALUE: &str = "s3cr3t-value-that-must-not-print";

    #[test]
    fn debug_is_redacted() {
        let secret = Secret::new(VALUE);
        let rendered = format!("{secret:?}");
        assert_eq!(rendered, "Secret([REDACTED])");
        assert!(!rendered.contains(VALUE));
    }

    #[test]
    fn debug_of_a_containing_struct_is_redacted() {
        #[derive(Debug)]
        struct Wrapper {
            secret: Secret,
        }

        let wrapper = Wrapper {
            secret: Secret::new(VALUE),
        };
        let rendered = format!("{wrapper:?}");
        assert!(!rendered.contains(VALUE));
        assert!(rendered.contains("[REDACTED]"));
        assert_eq!(wrapper.secret.expose(), VALUE);
    }

    #[test]
    fn expose_returns_the_value() {
        let secret = Secret::from(VALUE);
        assert_eq!(secret.expose(), VALUE);
        assert!(!secret.is_empty());
        assert!(Secret::new("").is_empty());
    }
}
