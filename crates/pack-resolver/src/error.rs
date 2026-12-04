//! Typed errors and the structured conflict report.
//!
//! The resolver never returns a boolean and never asks the caller to parse a
//! message. Provider failures keep their category, resolution failures keep the
//! node and the constraints that produced them, and every code is stable enough
//! for the UI to switch on.

use std::fmt;

use pack_core::{Environment, PackError, Side};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Failures reported by a [`crate::ContentProvider`].
///
/// A provider owns its transport, so this is the only network-shaped error the
/// resolver ever sees. Variants are deliberately coarse: the UI needs to know
/// whether to open a login, back off, hide a file, or retry, not which HTTP status
/// line produced it.
#[derive(Clone, Debug, PartialEq, Eq, Error, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ProviderError {
    /// The provider needs a token before it will answer.
    #[error("provider `{provider}` requires authentication")]
    AuthRequired {
        /// Provider id.
        provider: String,
    },
    /// The provider asked the caller to slow down.
    #[error("provider `{provider}` rate limited the request")]
    RateLimited {
        /// Provider id.
        provider: String,
        /// Server-provided delay, when it sent one.
        retry_after_secs: Option<u64>,
    },
    /// The project, version or file does not exist.
    #[error("provider `{provider}` does not know {kind} `{id}`")]
    NotFound {
        /// Provider id.
        provider: String,
        /// What kind of thing was missing.
        kind: &'static str,
        /// Identifier that was looked up.
        id: String,
    },
    /// The project forbids third-party distribution of the file.
    #[error("provider `{provider}` forbids distribution of `{project}` file `{file}`")]
    DistributionDenied {
        /// Provider id.
        provider: String,
        /// Project id.
        project: String,
        /// File id.
        file: String,
    },
    /// A transport failure: DNS, TLS, timeout, reset, redirect budget.
    #[error("provider `{provider}` network failure: {message}")]
    Network {
        /// Provider id.
        provider: String,
        /// Redacted transport description. Never contains a token.
        message: String,
    },
    /// The provider answered, but the payload did not match its contract.
    #[error("provider `{provider}` returned an invalid response: {message}")]
    InvalidResponse {
        /// Provider id.
        provider: String,
        /// What was wrong with the response.
        message: String,
    },
    /// The provider does not implement an operation the resolver needs.
    #[error("provider `{provider}` does not support {capability}")]
    Unsupported {
        /// Provider id.
        provider: String,
        /// Operation name.
        capability: &'static str,
    },
}

impl ProviderError {
    /// Stable machine code for the UI.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::AuthRequired { .. } => "provider_auth_required",
            Self::RateLimited { .. } => "provider_rate_limited",
            Self::NotFound { .. } => "provider_not_found",
            Self::DistributionDenied { .. } => "distribution_denied",
            Self::Network { .. } => "provider_network",
            Self::InvalidResponse { .. } => "provider_invalid_response",
            Self::Unsupported { .. } => "provider_unsupported",
        }
    }

    /// Delay the provider asked for, when it was rate limiting.
    pub const fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::RateLimited {
                retry_after_secs, ..
            } => *retry_after_secs,
            _ => None,
        }
    }
}

/// Registry configuration failures.
#[derive(Clone, Debug, PartialEq, Eq, Error, Serialize, Deserialize)]
#[non_exhaustive]
pub enum RegistryError {
    /// Two providers claimed the same id.
    #[error("provider `{id}` is already registered")]
    DuplicateProvider {
        /// The duplicated provider id.
        id: String,
    },
    /// A provider id is not a valid slug.
    #[error("`{value}` is not a valid provider id")]
    InvalidProviderId {
        /// The rejected value.
        value: String,
    },
}

/// One reason a resolution cannot proceed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConflictKind {
    /// The provider knows the project but no version exists at all.
    NoCompatibleVersion {
        /// Constraints that were in force.
        constraints: Vec<String>,
    },
    /// Several requesters asked for versions whose intersection is empty.
    ConstraintUnsatisfiable {
        /// Every constraint, rendered with its requester.
        constraints: Vec<String>,
    },
    /// An incompatible-dependency declaration names an included project.
    Incompatible {
        /// Who declared the incompatibility.
        declared_by: String,
    },
    /// The candidate targets another game version or loader.
    RuntimeMismatch {
        /// What the pack asked for.
        expected: String,
        /// What the candidate offers.
        candidate: String,
    },
    /// The available Java is older than the pack requires.
    JavaIncompatible {
        /// Minimum Java major required by the pack.
        required: u32,
        /// Java major available to the launcher.
        available: u32,
    },
    /// The author disabled third-party distribution of the file.
    DistributionDenied {
        /// Provider id.
        provider: String,
        /// Project id.
        project: String,
        /// File id.
        file: String,
    },
    /// The file is not usable in the requested environment.
    SideUnsupported {
        /// Side the file declares.
        side: Side,
        /// Environment being resolved for.
        environment: Environment,
    },
    /// A lock/preview pass found a floating version token.
    FloatingVersion {
        /// The offending value.
        value: String,
    },
    /// The source has no registered provider.
    MissingProvider {
        /// Provider id.
        provider: String,
    },
    /// A resolved file carries no hash at all.
    MissingHash {
        /// Artifact label.
        id: String,
    },
    /// A network source did not produce a download URL.
    MissingDownloadUrl {
        /// Artifact label.
        id: String,
    },
    /// A pin pointed at a version the provider does not have.
    PinNotFound {
        /// The pinned selector, rendered for humans.
        pin: String,
    },
    /// Two artifacts claim the same destination with different content.
    TargetCollision {
        /// Instance-relative destination.
        target: String,
        /// First artifact.
        first: String,
        /// Second artifact.
        second: String,
    },
    /// Two requesters want the same project at different destinations.
    AmbiguousTarget {
        /// First destination.
        first: String,
        /// Second destination.
        second: String,
    },
    /// A resolved file has size zero.
    InvalidSize {
        /// Artifact label.
        id: String,
    },
    /// Two requesters disagree about what kind of content the project is.
    KindMismatch {
        /// First kind.
        first: String,
        /// Second kind.
        second: String,
    },
    /// Two requesters reached the same project through different source kinds.
    OriginMismatch {
        /// First origin.
        first: String,
        /// Second origin.
        second: String,
    },
    /// A provider failed while resolving this node.
    Provider {
        /// Stable provider error code.
        code: String,
        /// Redacted message.
        message: String,
    },
    /// The origin has no representation in the lock model.
    UnsupportedOrigin {
        /// Origin tag.
        origin: String,
    },
    /// A resolved destination failed the shared path guard.
    InvalidTarget {
        /// Destination as written.
        target: String,
        /// Why it was rejected.
        reason: String,
    },
    /// A candidate version exposed no usable file.
    NoFiles {
        /// Version id.
        version: String,
    },
    /// The fixed-point loop stopped changing but did not converge.
    ResolutionUnstable {
        /// What kept moving.
        detail: String,
    },
}

impl ConflictKind {
    /// Stable machine code for the UI.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoCompatibleVersion { .. } => "no_compatible_version",
            Self::ConstraintUnsatisfiable { .. } => "constraint_unsatisfiable",
            Self::Incompatible { .. } => "incompatible_dependency",
            Self::RuntimeMismatch { .. } => "runtime_mismatch",
            Self::JavaIncompatible { .. } => "java_incompatible",
            Self::DistributionDenied { .. } => "distribution_denied",
            Self::SideUnsupported { .. } => "side_unsupported",
            Self::FloatingVersion { .. } => "floating_version",
            Self::MissingProvider { .. } => "missing_provider",
            Self::MissingHash { .. } => "missing_hash",
            Self::MissingDownloadUrl { .. } => "missing_download_url",
            Self::PinNotFound { .. } => "pin_not_found",
            Self::TargetCollision { .. } => "target_collision",
            Self::AmbiguousTarget { .. } => "ambiguous_target",
            Self::InvalidSize { .. } => "invalid_size",
            Self::KindMismatch { .. } => "kind_mismatch",
            Self::OriginMismatch { .. } => "origin_mismatch",
            Self::Provider { .. } => "provider_error",
            Self::UnsupportedOrigin { .. } => "unsupported_origin",
            Self::InvalidTarget { .. } => "invalid_target",
            Self::NoFiles { .. } => "no_files",
            Self::ResolutionUnstable { .. } => "resolution_unstable",
        }
    }
}

/// One actionable resolution conflict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    /// Node the conflict belongs to, when it belongs to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Structured reason.
    pub kind: ConflictKind,
    /// Human sentence that names the fix, not the symptom.
    pub detail: String,
}

impl Conflict {
    /// Builds a conflict for an optional node.
    pub fn new(node: Option<String>, kind: ConflictKind, detail: impl Into<String>) -> Self {
        Self {
            node,
            kind,
            detail: detail.into(),
        }
    }

    /// Stable machine code.
    pub const fn code(&self) -> &'static str {
        self.kind.code()
    }
}

impl fmt::Display for Conflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.node {
            Some(node) => write!(formatter, "{node}: {}", self.detail),
            None => formatter.write_str(&self.detail),
        }
    }
}

/// Every conflict found in one pass.
///
/// The resolver keeps walking independent branches after a failure, so this is
/// usually more than one entry. It is returned as a unit so the install review can
/// show the whole picture before anything is downloaded.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictReport {
    conflicts: Vec<Conflict>,
}

impl ConflictReport {
    /// Builds a sorted, de-duplicated report.
    pub fn new(mut conflicts: Vec<Conflict>) -> Self {
        conflicts.sort_by(|left, right| {
            left.node
                .as_deref()
                .unwrap_or_default()
                .cmp(right.node.as_deref().unwrap_or_default())
                .then_with(|| left.code().cmp(right.code()))
                .then_with(|| left.detail.cmp(&right.detail))
        });
        conflicts.dedup();
        Self { conflicts }
    }

    /// True when no conflict was recorded.
    pub fn is_empty(&self) -> bool {
        self.conflicts.is_empty()
    }

    /// Number of conflicts.
    pub fn len(&self) -> usize {
        self.conflicts.len()
    }

    /// Borrow the conflicts in report order.
    pub fn conflicts(&self) -> &[Conflict] {
        &self.conflicts
    }

    /// Consume the report and return its conflicts.
    pub fn into_conflicts(self) -> Vec<Conflict> {
        self.conflicts
    }

    /// Stable codes, in report order.
    pub fn codes(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.conflicts.iter().map(Conflict::code)
    }
}

impl fmt::Display for ConflictReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} dependency conflict{}",
            self.conflicts.len(),
            if self.conflicts.len() == 1 { "" } else { "s" }
        )?;
        for conflict in self.conflicts.iter().take(3) {
            write!(formatter, "; {conflict}")?;
        }
        if self.conflicts.len() > 3 {
            write!(formatter, "; and {} more", self.conflicts.len() - 3)?;
        }
        Ok(())
    }
}

/// Why a resolution could not produce a pack.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ResolutionError {
    /// The input manifest failed pack-core validation.
    #[error("pack manifest is invalid: {0}")]
    Manifest(#[source] Box<PackError>),

    /// No provider is registered for a source that must be fetched.
    #[error("no provider is registered for `{provider}`")]
    MissingProvider {
        /// Provider id.
        provider: String,
    },

    /// A provider failed. Transport-level failures are not collected.
    #[error(transparent)]
    Provider(#[from] ProviderError),

    /// The graph is resolvable in parts but not as a whole.
    #[error("{0}")]
    Conflicts(ConflictReport),

    /// The fixed-point loop hit its bound.
    #[error("resolution did not converge: {detail}")]
    Unstable {
        /// What kept changing.
        detail: String,
    },

    /// The request is internally inconsistent before any provider call.
    #[error("invalid resolve request: {detail}")]
    InvalidRequest {
        /// What is wrong.
        detail: String,
    },
}

impl ResolutionError {
    /// Wraps a pack-core validation error without flattening it.
    pub fn manifest(error: PackError) -> Self {
        Self::Manifest(Box::new(error))
    }

    /// Stable machine code for the UI.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Manifest(error) => error.code(),
            Self::MissingProvider { .. } => "missing_provider",
            Self::Provider(error) => error.code(),
            Self::Conflicts(_) => "dependency_conflict",
            Self::Unstable { .. } => "resolution_unstable",
            Self::InvalidRequest { .. } => "invalid_request",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_codes_are_stable_and_specific() {
        let samples = [
            ProviderError::AuthRequired {
                provider: "modrinth".into(),
            },
            ProviderError::RateLimited {
                provider: "curseforge".into(),
                retry_after_secs: Some(30),
            },
            ProviderError::DistributionDenied {
                provider: "curseforge".into(),
                project: "1".into(),
                file: "2".into(),
            },
        ];
        assert_eq!(
            samples.iter().map(ProviderError::code).collect::<Vec<_>>(),
            [
                "provider_auth_required",
                "provider_rate_limited",
                "distribution_denied"
            ]
        );
        assert_eq!(samples[1].retry_after_secs(), Some(30));
    }

    #[test]
    fn report_is_sorted_and_deduplicated() {
        let report = ConflictReport::new(vec![
            Conflict::new(
                Some("b".into()),
                ConflictKind::MissingHash { id: "b".into() },
                "b",
            ),
            Conflict::new(
                Some("a".into()),
                ConflictKind::MissingHash { id: "a".into() },
                "a",
            ),
            Conflict::new(
                Some("a".into()),
                ConflictKind::MissingHash { id: "a".into() },
                "a",
            ),
        ]);
        assert_eq!(report.len(), 2);
        let nodes: Vec<_> = report
            .conflicts()
            .iter()
            .map(|conflict| conflict.node.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(nodes, ["a", "b"]);
        assert_eq!(
            report.codes().collect::<Vec<_>>(),
            ["missing_hash", "missing_hash"]
        );
    }

    #[test]
    fn report_display_mentions_the_count() {
        let report = ConflictReport::new(vec![Conflict::new(
            None,
            ConflictKind::JavaIncompatible {
                required: 21,
                available: 17,
            },
            "Java 21 required",
        )]);
        let text = report.to_string();
        assert!(text.contains("1 dependency conflict"));
        assert!(text.contains("Java 21 required"));
    }
}
