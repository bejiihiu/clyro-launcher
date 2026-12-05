//! Typed errors shared by the pack model, schema, validation, migrations and IO.
//!
//! Every variant is meant to be actionable in the UI: the caller matches on the
//! variant instead of parsing a message. Messages never contain secrets and never
//! dump an entire document.

use thiserror::Error;

/// Which document a schema version complaint is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FormatKind {
    /// `pack.toml`.
    Manifest,
    /// `pack.lock.json`.
    Lock,
}

impl FormatKind {
    /// Human readable name used in error messages.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manifest => "pack manifest",
            Self::Lock => "pack lock",
        }
    }
}

/// Why a relative path was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PathViolation {
    /// The path is empty.
    Empty,
    /// The path is absolute or carries a drive/UNC prefix.
    Absolute,
    /// The path contains a `..` component.
    ParentTraversal,
    /// The path contains a `.` or an empty component.
    CurlyComponent,
    /// The path uses a backslash separator.
    Backslash,
    /// The path contains a NUL byte or a control character.
    ControlCharacter,
    /// The path contains a character Windows cannot store portably.
    InvalidCharacter,
    /// A component is a reserved Windows device name.
    ReservedName,
    /// A component ends with a dot or a space.
    TrailingDotOrSpace,
    /// The path is longer than the configured limit.
    TooLong,
    /// The path nests deeper than the configured limit.
    TooDeep,
}

/// Errors produced while reading, writing, migrating or validating pack documents.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PackError {
    /// The document declares a schema version this build cannot read.
    #[error(
        "{format} schema version {found} is not supported (this build reads {supported:?})",
        format = .format.as_str()
    )]
    UnsupportedFormatVersion {
        /// Document kind.
        format: FormatKind,
        /// Version found in the document.
        found: u32,
        /// Versions this build can read, ascending.
        supported: Vec<u32>,
    },

    /// The manifest is structurally wrong after parsing.
    #[error("invalid pack manifest: {detail}")]
    InvalidManifest {
        /// What exactly is wrong.
        detail: String,
    },

    /// The lock is structurally wrong after parsing.
    #[error("invalid pack lock: {detail}")]
    InvalidLock {
        /// What exactly is wrong.
        detail: String,
    },

    /// A relative path would escape the instance root or is not portable.
    #[error("unsafe path `{path}`: {reason:?}")]
    UnsafeArchivePath {
        /// The offending path as written in the document.
        path: String,
        /// Machine readable classification.
        reason: PathViolation,
    },

    /// The document asks for a capability this build does not implement.
    #[error("pack requires an unsupported feature: {feature}")]
    UnknownRequiredFeature {
        /// Feature identifier, for example `loader.type=rift`.
        feature: String,
    },

    /// An artifact source tag was not recognised.
    #[error("unknown artifact source type `{value}`")]
    UnknownArtifactSource {
        /// The tag as written in the lock.
        value: String,
    },

    /// An identifier is malformed.
    #[error("invalid {field} `{value}`")]
    InvalidId {
        /// Which identifier is wrong.
        field: &'static str,
        /// The value as written.
        value: String,
    },

    /// A required hash is missing.
    #[error("{item} is missing its {algorithm} hash")]
    MissingHash {
        /// Artifact or override entry.
        item: String,
        /// Hash algorithm name, lowercase.
        algorithm: &'static str,
    },

    /// A draft entry has no hash that could verify its eventual download.
    #[error(
        "{item} has no verifiable hash in a draft lock; it needs sha256 or at least one of sha1/sha512, unless a provider resolves the file"
    )]
    UnverifiableDraftHash {
        /// Artifact or override entry.
        item: String,
    },

    /// A hash is present but has the wrong shape.
    #[error("{item} has an invalid {algorithm} hash: {detail}")]
    InvalidHash {
        /// Artifact or override entry.
        item: String,
        /// Hash algorithm name, lowercase.
        algorithm: &'static str,
        /// What is wrong with it.
        detail: &'static str,
    },

    /// A hash does not match the expected value.
    #[error("{item} hash mismatch: expected {expected}, got {actual}")]
    HashMismatch {
        /// Artifact or override entry.
        item: String,
        /// Expected hex digest.
        expected: String,
        /// Actual hex digest.
        actual: String,
    },

    /// Two entries share an id.
    #[error("duplicate id `{id}` in {list}")]
    DuplicateId {
        /// List being checked.
        list: &'static str,
        /// The duplicated id.
        id: String,
    },

    /// Two entries would install to the same target.
    #[error("duplicate target `{target}` in {list}")]
    DuplicateTarget {
        /// List being checked.
        list: &'static str,
        /// The duplicated target, as written.
        target: String,
    },

    /// A list is not in the deterministic order the writer produces.
    #[error("{list} is not deterministically ordered; expected {expected:?}")]
    NonDeterministicOrdering {
        /// List being checked.
        list: &'static str,
        /// The order the canonical writer would produce.
        expected: Vec<String>,
    },

    /// A computed digest does not match the one stored in the lock.
    #[error("lock digest mismatch: expected {expected}, computed {actual}")]
    DigestMismatch {
        /// Digest stored in the document.
        expected: String,
        /// Digest computed from the document.
        actual: String,
    },

    /// A version constraint cannot be parsed.
    #[error("{field} has an invalid version constraint `{value}`")]
    InvalidVersionConstraint {
        /// Which field carried it.
        field: &'static str,
        /// The raw value.
        value: String,
    },

    /// A value that must be an exact version is floating.
    #[error("{field} must be pinned, found `{value}`")]
    FloatingVersion {
        /// Which field is floating.
        field: String,
        /// The value as written.
        value: String,
    },

    /// A dependency declares conflicting required/relation flags.
    #[error("dependency `{id}` has inconsistent relation flags: {detail}")]
    DependencyConflict {
        /// Dependency id.
        id: String,
        /// What conflicts.
        detail: String,
    },

    /// Side and required do not describe an installable entry.
    #[error("{item} is inconsistent: {detail}")]
    SideInconsistent {
        /// Artifact or dependency.
        item: String,
        /// What conflicts.
        detail: String,
    },

    /// A size is zero or implausibly large.
    #[error("{item} has an implausible size {size} (allowed 1..={max})")]
    SizeOutOfRange {
        /// Artifact or override entry.
        item: String,
        /// The size in bytes.
        size: u64,
        /// The configured upper bound.
        max: u64,
    },

    /// The manifest and lock do not describe the same pack.
    #[error("manifest and lock disagree: {detail}")]
    InconsistentPack {
        /// What disagrees.
        detail: String,
    },

    /// No migration path exists between two schema versions.
    #[error("no {format} migration path from schema version {from} to {to}", format = .format.as_str())]
    MigrationUnavailable {
        /// Document kind.
        format: FormatKind,
        /// Source version.
        from: u32,
        /// Target version.
        to: u32,
    },

    /// A TOML document failed to parse or serialize.
    #[error("pack manifest is not valid TOML: {source}")]
    Toml {
        /// Underlying parser or writer error.
        #[from]
        source: toml::de::Error,
    },

    /// A TOML value could not be written back out.
    #[error("pack manifest could not be serialized: {source}")]
    TomlSerialize {
        /// Underlying writer error.
        #[from]
        source: toml::ser::Error,
    },

    /// A JSON document failed to parse or serialize.
    #[error("pack lock is not valid JSON: {source}")]
    Json {
        /// Underlying parser or writer error.
        #[from]
        source: serde_json::Error,
    },

    /// A URL in the manifest is malformed or uses an unusable scheme.
    #[error("{field} is not an acceptable URL: {detail}")]
    InvalidUrl {
        /// Which link is wrong.
        field: &'static str,
        /// What is wrong.
        detail: String,
    },
}

impl PackError {
    /// A short machine code the UI can switch on without parsing `Display`.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedFormatVersion { .. } => "unsupported_format_version",
            Self::InvalidManifest { .. } => "invalid_manifest",
            Self::InvalidLock { .. } => "invalid_lock",
            Self::UnsafeArchivePath { .. } => "unsafe_path",
            Self::UnknownRequiredFeature { .. } => "unknown_required_feature",
            Self::UnknownArtifactSource { .. } => "unknown_artifact_source",
            Self::InvalidId { .. } => "invalid_id",
            Self::MissingHash { .. } => "missing_hash",
            Self::UnverifiableDraftHash { .. } => "unverifiable_draft_hash",
            Self::InvalidHash { .. } => "invalid_hash",
            Self::HashMismatch { .. } => "hash_mismatch",
            Self::DuplicateId { .. } => "duplicate_id",
            Self::DuplicateTarget { .. } => "duplicate_target",
            Self::NonDeterministicOrdering { .. } => "non_deterministic_ordering",
            Self::DigestMismatch { .. } => "digest_mismatch",
            Self::InvalidVersionConstraint { .. } => "invalid_version_constraint",
            Self::FloatingVersion { .. } => "floating_version",
            Self::DependencyConflict { .. } => "dependency_conflict",
            Self::SideInconsistent { .. } => "side_inconsistent",
            Self::SizeOutOfRange { .. } => "size_out_of_range",
            Self::InconsistentPack { .. } => "inconsistent_pack",
            Self::MigrationUnavailable { .. } => "migration_unavailable",
            Self::Toml { .. } => "toml",
            Self::TomlSerialize { .. } => "toml_serialize",
            Self::Json { .. } => "json",
            Self::InvalidUrl { .. } => "invalid_url",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_and_stable() {
        let samples = [
            PackError::InvalidManifest { detail: "x".into() },
            PackError::MissingHash {
                item: "a".into(),
                algorithm: "sha256",
            },
            PackError::UnknownRequiredFeature {
                feature: "x".into(),
            },
        ];
        let codes: Vec<_> = samples.iter().map(PackError::code).collect();
        assert_eq!(
            codes,
            [
                "invalid_manifest",
                "missing_hash",
                "unknown_required_feature"
            ]
        );
    }
}
