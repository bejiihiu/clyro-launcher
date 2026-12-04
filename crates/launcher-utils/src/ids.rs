//! Typed identifiers for operations and traces.
//!
//! A bare `Uuid` is easy to mix with any other `Uuid`; the newtype makes the
//! log field unambiguous and gives us a short form for UI rows.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Result, UtilsError};

/// Identifier for one long-running operation (install, download, repair, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OperationId(
    /// Raw UUID. Public for literal construction at call sites.
    pub Uuid,
);

impl OperationId {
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
    pub fn parse(value: &str) -> Result<Self> {
        Uuid::parse_str(value)
            .map(Self)
            .map_err(|error| UtilsError::OutOfRange(format!("invalid operation id: {error}")))
    }

    /// First eight hex characters, for compact logs and table rows.
    pub fn short(self) -> String {
        format!("{:08x}", self.0.as_u128() >> 96)
    }
}

impl Default for OperationId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for OperationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for OperationId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Uuid::parse_str(value).map(Self)
    }
}

impl From<Uuid> for OperationId {
    fn from(value: Uuid) -> Self {
        Self(value)
    }
}

impl From<OperationId> for Uuid {
    fn from(value: OperationId) -> Self {
        value.0
    }
}

/// Alias used on spans that want a trace id rather than an operation id.
///
/// They are the same type on purpose: one operation is one trace for our
/// purposes, and a separate UUID type would just invite conversion code.
pub type TraceId = OperationId;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_ids_are_unique_and_short_is_eight_chars() {
        let a = OperationId::new();
        let b = OperationId::new();
        assert_ne!(a, b);
        assert_eq!(a.short().len(), 8);
        assert!(a.short().chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(&a.to_string()[..8], a.short());
    }

    #[test]
    fn parse_and_round_trip() {
        let id = OperationId::new();
        assert_eq!(OperationId::parse(&id.to_string()).unwrap(), id);
        assert_eq!(id.to_string().parse::<OperationId>().unwrap(), id);
        assert!(OperationId::parse("not-a-uuid").is_err());
    }

    #[test]
    fn serde_is_transparent() {
        let id = OperationId::new();
        let text = serde_json::to_string(&id).unwrap();
        assert_eq!(text, format!("\"{id}\""));
        let back: OperationId = serde_json::from_str(&text).unwrap();
        assert_eq!(back, id);
    }
}
