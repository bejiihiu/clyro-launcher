//! Opaque Minecraft version ids.
//!
//! Mojang mixes `1.20.1`, `26.4-rc-1`, `23w01a` and `rd-132211` in the same manifest, so the
//! id is deliberately a string newtype. Nothing here parses it as semver, strips a prefix or
//! tries to order versions — the manifest order is the only safe ordering.

use std::borrow::Borrow;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::error::{MetadataError, Result};

/// Longest id we accept. Real ids are far shorter; the cap just stops a hostile document from
/// parking megabytes in a cache key or a log line.
const MAX_ID_BYTES: usize = 256;

/// A Minecraft version id exactly as Mojang spells it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct VersionId(String);

impl VersionId {
    /// Validate and wrap a raw id.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(MetadataError::InvalidVersionId {
                value,
                reason: "id is empty or blank",
            });
        }
        if value.len() > MAX_ID_BYTES {
            return Err(MetadataError::InvalidVersionId {
                value,
                reason: "id is longer than 256 bytes",
            });
        }
        if value == "." || value == ".." {
            return Err(MetadataError::InvalidVersionId {
                value,
                reason: "id is a relative path component",
            });
        }
        if value.contains(['/', '\\']) {
            return Err(MetadataError::InvalidVersionId {
                value,
                reason: "id contains a path separator",
            });
        }
        if value.chars().any(char::is_control) {
            return Err(MetadataError::InvalidVersionId {
                value,
                reason: "id contains a control character",
            });
        }
        Ok(Self(value))
    }

    /// The id as received.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume the wrapper and return the raw string.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for VersionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for VersionId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for VersionId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for VersionId {
    type Error = MetadataError;

    fn try_from(value: &str) -> Result<Self> {
        Self::new(value)
    }
}

impl TryFrom<String> for VersionId {
    type Error = MetadataError;

    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl<'de> Deserialize<'de> for VersionId {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}
