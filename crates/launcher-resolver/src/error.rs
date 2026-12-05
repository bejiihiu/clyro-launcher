//! Typed errors for dependency resolution.
//!
//! Resolution has two failure classes on purpose. Structural problems (a coordinate that does
//! not parse, a cycle, a malformed URL, a missing asset object) are [`ResolverError`] and stop
//! the resolution. Artifact-level problems (a library with no download URL, a native jar that
//! does not exist for this platform, two versions of one artifact) do not stop it: they land in
//! [`crate::conflicts`] so the installer can show every problem at once and repair what it can.

use thiserror::Error;

/// Result alias used throughout the crate.
pub type Result<T> = std::result::Result<T, ResolverError>;

/// Why resolution failed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ResolverError {
    /// A Maven coordinate was empty or violated the coordinate rules.
    #[error("invalid maven coordinate `{value}`: {reason}")]
    Coordinate {
        /// The offending value, verbatim.
        value: String,
        /// Why it was refused.
        reason: String,
    },

    /// A URL from metadata was not an absolute http(s) URL.
    #[error("invalid artifact URL `{value}`: {source}")]
    InvalidUrl {
        /// The offending value.
        value: String,
        /// URL parser error.
        #[source]
        source: url::ParseError,
    },

    /// A parsed URL used a scheme or credentials we refuse.
    #[error("unsupported URL `{value}`: {reason}")]
    UnsupportedUrl {
        /// The offending value.
        value: String,
        /// Why it was refused.
        reason: &'static str,
    },

    /// A repository-relative path from metadata was not a safe relative path.
    #[error("invalid artifact path `{path}`: {source}")]
    InvalidPath {
        /// The offending path.
        path: String,
        /// The shared path gate's reason.
        #[source]
        source: launcher_utils::UtilsError,
    },

    /// A digest in metadata did not match its algorithm.
    #[error("invalid {context} digest: {source}")]
    Hash {
        /// What was being hashed (`sha1 of org.example:lib:1`).
        context: String,
        /// The shared hash error.
        #[source]
        source: launcher_utils::UtilsError,
    },

    /// A `inheritsFrom` parent was not supplied by the caller.
    #[error("version `{requested_by}` inherits from `{id}`, which was not provided")]
    MissingParent {
        /// Missing parent id.
        id: String,
        /// Child that named it.
        requested_by: String,
    },

    /// An inheritance chain loops back to an id it already visited.
    #[error("version inheritance cycle: {chain}")]
    Cycle {
        /// Visited ids in order, ending with the repeated id.
        chain: String,
    },

    /// A loader or installer overlay targets a different version than the one it was applied to.
    #[error("overlay `{overlay}` inherits from `{actual}`, expected `{expected}`")]
    OverlayParentMismatch {
        /// Overlay id.
        overlay: String,
        /// Parent the overlay declared.
        actual: String,
        /// Parent the caller actually passed.
        expected: String,
    },

    /// The metadata parsed but cannot be merged or resolved as a coherent version.
    #[error("invalid version metadata: {message}")]
    InvalidStructure {
        /// What is inconsistent.
        message: String,
    },

    /// An asset index object could not be resolved to a safe path.
    #[error("asset `{logical}`: {source}")]
    Asset {
        /// Logical asset name from the index.
        logical: String,
        /// Metadata layer error with the hash/path reason.
        #[source]
        source: launcher_metadata::MetadataError,
    },
}

/// Coarse failure family, useful for UI copy and retry policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCategory {
    /// Bad input or bad metadata: retrying the same call cannot help.
    Input,
    /// A parent document or asset body is missing from the local metadata store.
    IncompleteMetadata,
}

impl ResolverError {
    /// Classify the failure.
    pub fn category(&self) -> ErrorCategory {
        match self {
            Self::MissingParent { .. } => ErrorCategory::IncompleteMetadata,
            Self::Coordinate { .. }
            | Self::InvalidUrl { .. }
            | Self::UnsupportedUrl { .. }
            | Self::InvalidPath { .. }
            | Self::Hash { .. }
            | Self::Cycle { .. }
            | Self::OverlayParentMismatch { .. }
            | Self::InvalidStructure { .. }
            | Self::Asset { .. } => ErrorCategory::Input,
        }
    }

    /// Whether fetching more metadata and retrying the same resolve can succeed.
    ///
    /// Only a missing parent qualifies. A cycle, a malformed document or a bad coordinate will
    /// fail identically forever.
    pub fn is_recoverable(&self) -> bool {
        matches!(self, Self::MissingParent { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_and_recoverability() {
        let missing = ResolverError::MissingParent {
            id: "1.20.1".to_owned(),
            requested_by: "fabric-loader-0.15.0-1.20.1".to_owned(),
        };
        assert_eq!(missing.category(), ErrorCategory::IncompleteMetadata);
        assert!(missing.is_recoverable());

        let cycle = ResolverError::Cycle {
            chain: "a -> b -> a".to_owned(),
        };
        assert_eq!(cycle.category(), ErrorCategory::Input);
        assert!(!cycle.is_recoverable());

        let coordinate = ResolverError::Coordinate {
            value: "g:a".to_owned(),
            reason: "missing version".to_owned(),
        };
        assert_eq!(coordinate.category(), ErrorCategory::Input);
        assert!(!coordinate.is_recoverable());
    }
}
