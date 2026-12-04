//! Which environments an entry applies to, and how strongly.
//!
//! `side` and `required` are different axes: a required client-only mod and an
//! optional mod for both environments are both perfectly normal. The model keeps
//! them apart so filters never have to re-derive one from the other.

use serde::{Deserialize, Serialize};

/// A concrete game environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Environment {
    /// The player-facing client.
    Client,
    /// A dedicated server.
    Server,
}

/// How well an entry fits one environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvironmentSupport {
    /// Expected to work.
    Required,
    /// Works, but the user may keep it out.
    Optional,
    /// Cannot be used here at all.
    #[default]
    Unsupported,
}

impl EnvironmentSupport {
    /// Whether the entry can be installed in this environment at all.
    pub const fn is_usable(self) -> bool {
        !matches!(self, Self::Unsupported)
    }
}

/// Per-environment support matrix, mainly for entries that are neither a plain
/// client-only nor a plain both-sides entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EnvironmentMatrix {
    /// Client support level.
    pub client: EnvironmentSupport,
    /// Server support level.
    pub server: EnvironmentSupport,
}

impl EnvironmentMatrix {
    /// Builds a matrix from two support levels.
    pub const fn new(client: EnvironmentSupport, server: EnvironmentSupport) -> Self {
        Self { client, server }
    }

    /// Required on both sides.
    pub const fn both() -> Self {
        Self::new(EnvironmentSupport::Required, EnvironmentSupport::Required)
    }

    /// Client only, required.
    pub const fn client_only() -> Self {
        Self::new(
            EnvironmentSupport::Required,
            EnvironmentSupport::Unsupported,
        )
    }

    /// Server only, required.
    pub const fn server_only() -> Self {
        Self::new(
            EnvironmentSupport::Unsupported,
            EnvironmentSupport::Required,
        )
    }

    /// True when the entry cannot be installed anywhere, which is never useful and
    /// is rejected by validation.
    pub const fn is_empty(self) -> bool {
        !self.client.is_usable() && !self.server.is_usable()
    }

    /// Support level for `environment`.
    pub const fn support_for(self, environment: Environment) -> EnvironmentSupport {
        match environment {
            Environment::Client => self.client,
            Environment::Server => self.server,
        }
    }

    /// Whether the entry may be installed for `environment`.
    pub const fn applies_to(self, environment: Environment) -> bool {
        self.support_for(environment).is_usable()
    }
}

/// Applicability of one artifact or dependency.
///
/// The wire form is a plain string for the three common cases and a table for an
/// explicit matrix:
///
/// ```text
/// side = "client"
/// side = "both"
/// side = { optional = { client = "required", server = "unsupported" } }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    /// Client only.
    Client,
    /// Server only.
    Server,
    /// Both sides.
    Both,
    /// Explicit per-environment support levels.
    Optional(EnvironmentMatrix),
}

impl Side {
    /// Whether the entry may be installed for `environment`.
    pub const fn applies_to(self, environment: Environment) -> bool {
        self.matrix().applies_to(environment)
    }

    /// Support level the side implies for `environment`.
    pub const fn support_for(self, environment: Environment) -> EnvironmentSupport {
        self.matrix().support_for(environment)
    }

    /// True for the explicit matrix variant.
    pub const fn is_optional(self) -> bool {
        matches!(self, Self::Optional(_))
    }

    /// The environments this entry covers, as a matrix.
    pub const fn matrix(self) -> EnvironmentMatrix {
        match self {
            Self::Client => EnvironmentMatrix::client_only(),
            Self::Server => EnvironmentMatrix::server_only(),
            Self::Both => EnvironmentMatrix::both(),
            Self::Optional(matrix) => matrix,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_sides_serialize_as_strings() {
        let json = serde_json::to_string(&Side::Client).expect("serialize");
        assert_eq!(json, "\"client\"");
        let back: Side = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, Side::Client);
    }

    #[test]
    fn optional_carries_the_matrix() {
        let side = Side::Optional(EnvironmentMatrix::server_only());
        let json = serde_json::to_string(&side).expect("serialize");
        assert_eq!(
            json,
            "{\"optional\":{\"client\":\"unsupported\",\"server\":\"required\"}}"
        );
        let back: Side = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, side);
        assert!(back.applies_to(Environment::Server));
        assert!(!back.applies_to(Environment::Client));
    }

    #[test]
    fn optional_support_levels_are_preserved() {
        let matrix =
            EnvironmentMatrix::new(EnvironmentSupport::Optional, EnvironmentSupport::Required);
        let side = Side::Optional(matrix);
        assert_eq!(
            side.support_for(Environment::Client),
            EnvironmentSupport::Optional
        );
        assert_eq!(
            side.support_for(Environment::Server),
            EnvironmentSupport::Required
        );
        assert!(side.applies_to(Environment::Client));
    }

    #[test]
    fn empty_matrix_cannot_apply() {
        let matrix = EnvironmentMatrix::default();
        assert!(matrix.is_empty());
        assert!(!matrix.applies_to(Environment::Client));
        assert!(!matrix.applies_to(Environment::Server));
    }
}
