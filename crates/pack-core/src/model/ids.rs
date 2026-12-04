//! Validated identifier newtypes used across the manifest and the lock.
//!
//! Identifiers are slugs: lowercase ASCII letters and digits, with `-`, `_` and
//! `.` allowed between alphanumeric runs. Keeping them narrow means they are safe
//! in paths, SQLite keys, filenames and log fields without further escaping.

use std::borrow::Borrow;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::PackError;

/// Longest accepted pack id.
pub const MAX_PACK_ID_LEN: usize = 128;
/// Longest accepted artifact or dependency id.
pub const MAX_ENTRY_ID_LEN: usize = 64;

fn is_separator(byte: u8) -> bool {
    matches!(byte, b'-' | b'_' | b'.')
}

fn is_slug(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || is_separator(byte)
}

/// Checks the shared slug shape: alphanumeric on both ends, separators only
/// between alphanumeric runs, ASCII lowercase only.
fn check_slug(value: &str, field: &'static str, max_len: usize) -> Result<(), PackError> {
    let invalid = || PackError::InvalidId {
        field,
        value: value.to_owned(),
    };

    if value.is_empty() || value.len() > max_len {
        return Err(invalid());
    }

    let bytes = value.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return Err(invalid());
    }

    let mut previous_separator = false;
    for &byte in bytes {
        if byte.is_ascii_uppercase() {
            return Err(invalid());
        }
        if !is_slug(byte) {
            return Err(invalid());
        }
        if is_separator(byte) {
            if previous_separator {
                return Err(invalid());
            }
            previous_separator = true;
        } else {
            previous_separator = false;
        }
    }
    Ok(())
}

/// Reverse-DNS style pack identifier, for example `com.example.adventure-pack`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PackId(String);

impl PackId {
    /// Validates and wraps a pack id.
    pub fn new(value: impl Into<String>) -> Result<Self, PackError> {
        let value = value.into();
        check_slug(&value, "pack id", MAX_PACK_ID_LEN)?;
        Ok(Self(value))
    }

    /// Borrows the underlying string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Stable identifier of an installed content entry, for example `sodium`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ArtifactId(String);

impl ArtifactId {
    /// Validates and wraps an artifact id.
    pub fn new(value: impl Into<String>) -> Result<Self, PackError> {
        let value = value.into();
        check_slug(&value, "artifact id", MAX_ENTRY_ID_LEN)?;
        Ok(Self(value))
    }

    /// Borrows the underlying string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Identifier of a declared dependency, for example `sodium`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DependencyId(String);

impl DependencyId {
    /// Validates and wraps a dependency id.
    pub fn new(value: impl Into<String>) -> Result<Self, PackError> {
        let value = value.into();
        check_slug(&value, "dependency id", MAX_ENTRY_ID_LEN)?;
        Ok(Self(value))
    }

    /// Borrows the underlying string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

macro_rules! id_impls {
    ($name:ident) => {
        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl Borrow<str> for $name {
            fn borrow(&self) -> &str {
                self.as_str()
            }
        }

        impl FromStr for $name {
            type Err = PackError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::new(value)
            }
        }

        impl TryFrom<String> for $name {
            type Error = PackError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.as_str() == other
            }
        }
    };
}

id_impls!(PackId);
id_impls!(ArtifactId);
id_impls!(DependencyId);

/// Validates a custom release channel name. Known channels have their own tokens
/// but custom ones still have to be safe as a filename and a git ref fragment.
pub fn validate_channel_name(value: &str) -> Result<(), PackError> {
    if value.is_empty() || value.len() > 32 {
        return Err(PackError::InvalidId {
            field: "channel",
            value: value.to_owned(),
        });
    }
    let bytes = value.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return Err(PackError::InvalidId {
            field: "channel",
            value: value.to_owned(),
        });
    }
    if bytes.iter().any(|&byte| {
        !(byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'.'))
    }) {
        return Err(PackError::InvalidId {
            field: "channel",
            value: value.to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_dotted_pack_ids() {
        let id = PackId::new("com.example.adventure-pack").expect("valid");
        assert_eq!(id.as_str(), "com.example.adventure-pack");
    }

    #[test]
    fn rejects_uppercase_and_edges() {
        for value in [
            "Com.example",
            "com..example",
            "-leading",
            "trailing-",
            "",
            "com example",
        ] {
            assert!(PackId::new(value).is_err(), "{value} should be rejected");
        }
    }

    #[test]
    fn artifact_ids_are_stricter_about_length() {
        assert!(ArtifactId::new("a".repeat(MAX_ENTRY_ID_LEN)).is_ok());
        assert!(ArtifactId::new("a".repeat(MAX_ENTRY_ID_LEN + 1)).is_err());
    }

    #[test]
    fn channel_names_are_slugs() {
        assert!(validate_channel_name("snapshot-2024").is_ok());
        assert!(validate_channel_name("Snapshot").is_err());
        assert!(validate_channel_name("a b").is_err());
        assert!(validate_channel_name("").is_err());
    }
}
