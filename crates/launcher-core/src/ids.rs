//! Validated identifiers for instances, installations and transactions.
//!
//! The instance id doubles as the instance directory name, so it gets the
//! strictest treatment: lowercase ASCII slug, no traversal, no Windows device
//! names. Installation and transaction ids are UUIDs — they never touch a path.

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use launcher_utils::paths::validate_relative_path;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Longest instance id accepted, in bytes.
pub const MAX_INSTANCE_ID_LEN: usize = 64;

/// Why an identifier was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IdError {
    /// The value was empty.
    #[error("identifier is empty")]
    Empty,

    /// The value was longer than the allowed limit.
    #[error("identifier is {len} bytes, the limit is {max}")]
    TooLong {
        /// Actual byte length.
        len: usize,
        /// Maximum accepted length.
        max: usize,
    },

    /// The first character was not a lowercase ASCII letter or digit.
    #[error("identifier must start with a lowercase letter or digit, found `{0}`")]
    InvalidFirstCharacter(char),

    /// A character outside `[a-z0-9._-]` was present.
    #[error("identifier contains an invalid character `{0}`")]
    InvalidCharacter(char),

    /// The value is a Windows device name or otherwise unsafe as a file name.
    #[error("identifier is not portable: {0}")]
    NotPortable(String),

    /// A UUID string did not parse.
    #[error("invalid uuid: {0}")]
    InvalidUuid(String),
}

/// Stable instance id, also used as the directory name under `instances/`.
///
/// # Rules
///
/// - 1 to 64 bytes, ASCII only.
/// - First byte is `a-z` or `0-9`; later bytes are `a-z`, `0-9`, `.`, `_`, `-`.
/// - `.` and `..` are not valid ids (the first-character rule already blocks
///   them, but the check stays for clarity).
/// - Windows device names (`CON`, `NUL`, `COM1`, ...) are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct InstanceId(String);

impl InstanceId {
    /// Validate a string as an instance id.
    pub fn parse(value: &str) -> Result<Self, IdError> {
        if value.is_empty() {
            return Err(IdError::Empty);
        }
        if value.len() > MAX_INSTANCE_ID_LEN {
            return Err(IdError::TooLong {
                len: value.len(),
                max: MAX_INSTANCE_ID_LEN,
            });
        }
        if !value.is_ascii() {
            return Err(IdError::InvalidCharacter(
                value.chars().find(|c| !c.is_ascii()).unwrap_or('?'),
            ));
        }

        let mut chars = value.char_indices();
        let (_, first) = chars.next().ok_or(IdError::Empty)?;
        if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
            return Err(IdError::InvalidFirstCharacter(first));
        }
        for (_, character) in chars {
            if !(character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '.' | '_' | '-'))
            {
                return Err(IdError::InvalidCharacter(character));
            }
        }

        // the generic path gate catches reserved device names and trailing dots
        if let Err(error) = validate_relative_path(Path::new(value)) {
            return Err(IdError::NotPortable(error.to_string()));
        }

        // these are impossible after the checks above, but keep the contract local
        if value == "." || value == ".." {
            return Err(IdError::NotPortable("dot names are not allowed".to_owned()));
        }

        Ok(Self(value.to_owned()))
    }

    /// Borrow the id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume the id and return the inner string.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for InstanceId {
    type Err = IdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl TryFrom<&str> for InstanceId {
    type Error = IdError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl TryFrom<String> for InstanceId {
    type Error = IdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<InstanceId> for String {
    fn from(value: InstanceId) -> Self {
        value.0
    }
}

impl AsRef<str> for InstanceId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

macro_rules! uuid_id {
    ($name:ident, $label:literal) => {
        #[doc = concat!("Opaque ", $label, " identifier.")]
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// Generate a fresh random (v4) identifier.
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }

            /// Wrap an existing UUID.
            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            /// Access the inner UUID.
            pub const fn as_uuid(self) -> Uuid {
                self.0
            }

            /// Parse a UUID string.
            pub fn parse(value: &str) -> Result<Self, IdError> {
                Uuid::parse_str(value)
                    .map(Self)
                    .map_err(|error| IdError::InvalidUuid(error.to_string()))
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::parse(value)
            }
        }

        impl From<Uuid> for $name {
            fn from(value: Uuid) -> Self {
                Self(value)
            }
        }
    };
}

uuid_id!(InstallationId, "installation");
uuid_id!(TransactionId, "transaction");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_portable_slugs() {
        for value in [
            "a",
            "survival",
            "fabric-test",
            "1.21.1-test",
            "a_b.c-d",
            &"a".repeat(64),
        ] {
            assert!(
                InstanceId::parse(value).is_ok(),
                "expected `{value}` to pass"
            );
        }
    }

    #[test]
    fn rejects_hostile_or_unportable_ids() {
        for value in [
            "",
            "Survival",
            " survival",
            "-leading-dash",
            ".hidden",
            "..",
            "a/b",
            "a\\b",
            "a b",
            "a:b",
            "nul",
            "con",
            "com1",
            "lpt9.log",
            "trailing.",
            "a\0b",
            "caf\u{00e9}",
        ] {
            assert!(
                InstanceId::parse(value).is_err(),
                "expected `{value}` to be rejected"
            );
        }
        assert!(matches!(
            InstanceId::parse(&"a".repeat(65)),
            Err(IdError::TooLong { .. })
        ));
    }

    #[test]
    fn serde_rejects_invalid_ids() {
        assert!(serde_json::from_str::<InstanceId>("\"survival\"").is_ok());
        assert!(serde_json::from_str::<InstanceId>("\"../evil\"").is_err());
        assert!(serde_json::from_str::<InstanceId>("\"CON\"").is_err());

        let id = InstanceId::parse("survival").expect("valid");
        assert_eq!(
            serde_json::to_string(&id).expect("serialize"),
            "\"survival\""
        );
    }

    #[test]
    fn uuid_ids_round_trip() {
        let installation = InstallationId::new();
        let text = installation.to_string();
        assert_eq!(InstallationId::parse(&text).expect("parse"), installation);
        assert_eq!(
            serde_json::from_str::<InstallationId>(&format!("\"{text}\"")).expect("serde"),
            installation
        );

        let transaction = TransactionId::new();
        assert_ne!(transaction, TransactionId::new());
    }
}
