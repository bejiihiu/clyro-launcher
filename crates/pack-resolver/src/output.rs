//! The resolved pack and its conversion into lock-ready artifacts.
//!
//! Resolution and locking are separate steps on purpose. This module keeps the
//! provenance the resolver knows (provider project, version, every source that
//! produced the same bytes) and offers a checked conversion into
//! `pack_core::Artifact`, which is what `pack-lock`'s builder consumes.

use std::collections::BTreeSet;

use pack_core::{
    Artifact, ArtifactHashes, ArtifactId, ArtifactKind, ArtifactMetadata, ArtifactSource,
    Environment, LockStage, LockedRuntime, OverrideSet, ReleaseChannel, Side,
};
use serde::{Deserialize, Serialize};

use crate::provider::{ProjectRef, ProviderFile, ProviderId};

/// Where one resolved artifact came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// Provider that owns the project.
    pub provider: ProviderId,
    /// Provider project id.
    pub project_id: String,
    /// Exact provider version id.
    pub version_id: String,
    /// Human version string.
    pub version_number: String,
    /// Release channel.
    pub channel: ReleaseChannel,
    /// Dependency ids or edge labels that asked for it.
    #[serde(default)]
    pub requested_by: Vec<String>,
}

impl Provenance {
    /// Build provenance from provider metadata.
    pub fn from_file(file: &ProviderFile, requested_by: Vec<String>) -> Self {
        Self {
            provider: file.provider.clone(),
            project_id: file.project.project_id.clone(),
            version_id: file.version.version_id.clone(),
            version_number: file.version.version_number.clone(),
            channel: file.version.channel.clone(),
            requested_by,
        }
    }
}

/// One file that will be installed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedArtifact {
    /// Stable id inside this pack.
    pub id: ArtifactId,
    /// Content kind.
    pub kind: ArtifactKind,
    /// Instance-relative destination.
    pub target: String,
    /// Environment applicability.
    pub side: Side,
    /// Whether the pack can be installed without it.
    pub required: bool,
    /// Exact size in bytes.
    pub size: u64,
    /// Verification hashes.
    pub hashes: ArtifactHashes,
    /// Primary source written into the lock.
    pub source: ArtifactSource,
    /// Every source that produced these bytes, primary first.
    #[serde(default)]
    pub sources: Vec<ArtifactSource>,
    /// Full provider object, kept for download and provenance screens.
    pub provider_file: ProviderFile,
    /// Structured provenance.
    pub provenance: Provenance,
}

impl ResolvedArtifact {
    /// SHA-256 identity, when the provider supplied one.
    pub fn sha256(&self) -> Option<&str> {
        self.hashes.sha256.as_deref()
    }

    /// Whether the artifact is installed in `environment`.
    pub fn applies_to(&self, environment: Environment) -> bool {
        self.side.applies_to(environment)
    }

    /// Convert into the pack-core artifact the lock builder accepts.
    ///
    /// Artifacts without SHA-256 are kept as-is: `pack-core` lets a draft lock
    /// carry external hashes and fills the identity in after download. A final
    /// lock is enforced by [`crate::ResolveMode::Lock`].
    pub fn to_artifact(&self) -> Artifact {
        let metadata = ArtifactMetadata {
            name: Some(self.provider_file.project.title.clone()),
            author: author_line(&self.provider_file.project),
            license: self.provider_file.project.license.clone(),
            project_url: self.provider_file.project.project_url.clone(),
            provider_version: Some(self.provider_file.version.version_number.clone()),
        };
        Artifact {
            id: self.id.clone(),
            kind: self.kind,
            target: self.target.clone(),
            side: self.side,
            required: self.required,
            size: self.size,
            hashes: self.hashes.clone(),
            source: self.source.clone(),
            metadata: (!metadata.is_empty()).then_some(metadata),
        }
    }

    /// True when the artifact is usable as a lock entry.
    pub fn is_lockable(&self) -> bool {
        self.hashes.sha256.is_some()
    }
}

fn author_line(project: &ProjectRef) -> Option<String> {
    if project.authors.is_empty() {
        None
    } else {
        Some(project.authors.join(", "))
    }
}

/// Everything a successful resolution produces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPack {
    /// Runtime the pack was resolved against.
    pub runtime: LockedRuntime,
    /// Sorted by artifact id.
    pub artifacts: Vec<ResolvedArtifact>,
    /// Override files carried from the request.
    #[serde(default)]
    pub overrides: OverrideSet,
    /// Non-fatal findings worth showing in the install review.
    #[serde(default)]
    pub warnings: Vec<ResolutionWarning>,
}

impl ResolvedPack {
    /// Artifacts that apply to `environment`.
    pub fn artifacts_for(
        &self,
        environment: Environment,
    ) -> impl Iterator<Item = &ResolvedArtifact> {
        self.artifacts
            .iter()
            .filter(move |artifact| artifact.applies_to(environment))
    }

    /// Sum of every artifact size, including duplicates and other sides.
    pub fn total_bytes(&self) -> u64 {
        self.artifacts
            .iter()
            .fold(0u64, |total, artifact| total.saturating_add(artifact.size))
    }

    /// Sum of unique SHA-256 objects, which is what a content-addressed store
    /// actually downloads.
    pub fn unique_bytes(&self) -> u64 {
        let mut seen = BTreeSet::new();
        let mut total = 0u64;
        for artifact in &self.artifacts {
            match artifact.sha256() {
                Some(hash) => {
                    if seen.insert(hash.to_owned()) {
                        total = total.saturating_add(artifact.size);
                    }
                }
                None => total = total.saturating_add(artifact.size),
            }
        }
        total
    }

    /// True when no artifact was resolved.
    pub fn is_empty(&self) -> bool {
        self.artifacts.is_empty()
    }

    /// Convert every artifact into its lock form.
    pub fn to_artifacts(&self) -> Vec<Artifact> {
        self.artifacts
            .iter()
            .map(ResolvedArtifact::to_artifact)
            .collect()
    }

    /// Stage a lock built from this pack should use.
    ///
    /// A preview that still lacks SHA-256 is a draft; every artifact with an
    /// identity hash means the result can be finalized.
    pub fn lock_stage(&self) -> LockStage {
        if self.artifacts.iter().all(ResolvedArtifact::is_lockable) {
            LockStage::Final
        } else {
            LockStage::Draft
        }
    }

    /// Split into the three inputs `pack-lock`'s builder needs.
    ///
    /// The caller chooses [`pack_core::LockStage`]: a preview that still lacks
    /// SHA-256 produces a draft, a [`crate::ResolveMode::Lock`] run produces a
    /// final lock.
    pub fn lock_parts(&self) -> (LockedRuntime, Vec<Artifact>, OverrideSet) {
        (
            self.runtime.clone(),
            self.to_artifacts(),
            self.overrides.clone(),
        )
    }

    /// Warning codes, in order.
    pub fn warning_codes(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.warnings.iter().map(ResolutionWarning::code)
    }
}

/// A non-fatal resolution finding.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ResolutionWarning {
    /// An optional dependency was left out by policy.
    OptionalSkipped {
        /// Node label or dependency id.
        node: String,
        /// Why it was skipped.
        reason: String,
    },
    /// A dependency cycle was found; it is installable, so it does not fail.
    DependencyCycle {
        /// Sorted node labels in the cycle.
        path: Vec<String>,
    },
    /// The provider did not publish game versions, so compatibility is a guess.
    UnverifiedGameVersion {
        /// Node label.
        node: String,
    },
    /// The provider did not publish loaders, so compatibility is a guess.
    UnverifiedLoader {
        /// Node label.
        node: String,
    },
    /// An opaque provider range could not be evaluated locally.
    UnverifiedProviderRange {
        /// Node label.
        node: String,
        /// The raw range.
        constraint: String,
    },
    /// A pin overrode a version constraint.
    PinnedVersionOverride {
        /// Node label.
        node: String,
        /// The pinned version.
        pinned: String,
        /// The constraint it overrode.
        constraint: String,
    },
    /// A pin used a channel outside the requested floor.
    PinnedChannelOverride {
        /// Node label.
        node: String,
        /// The pinned version.
        pinned: String,
        /// The channel it uses.
        channel: String,
    },
    /// Two sources produced identical bytes for the same destination.
    DuplicateContent {
        /// SHA-256 of the shared object.
        sha256: String,
        /// Artifact that was kept.
        kept: String,
        /// Artifact merged into it.
        merged: String,
    },
    /// The same bytes are installed at two destinations.
    DuplicateContentDifferentTarget {
        /// SHA-256 of the shared object.
        sha256: String,
        /// First destination.
        first: String,
        /// Second destination.
        second: String,
    },
    /// A file was kept without a SHA-256 identity; a lock built from it is a
    /// draft until the bytes are downloaded and hashed.
    MissingIdentityHash {
        /// Artifact or node label.
        node: String,
    },
    /// A file was skipped because its side excludes this environment.
    SideSkipped {
        /// Node label.
        node: String,
    },
    /// A file was skipped because distribution is denied and the dependency is
    /// optional.
    DistributionSkipped {
        /// Node label.
        node: String,
    },
}

impl ResolutionWarning {
    /// Stable machine code.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::OptionalSkipped { .. } => "optional_skipped",
            Self::DependencyCycle { .. } => "dependency_cycle",
            Self::UnverifiedGameVersion { .. } => "unverified_game_version",
            Self::UnverifiedLoader { .. } => "unverified_loader",
            Self::UnverifiedProviderRange { .. } => "unverified_provider_range",
            Self::PinnedVersionOverride { .. } => "pinned_version_override",
            Self::PinnedChannelOverride { .. } => "pinned_channel_override",
            Self::DuplicateContent { .. } => "duplicate_content",
            Self::DuplicateContentDifferentTarget { .. } => "duplicate_content_different_target",
            Self::MissingIdentityHash { .. } => "missing_identity_hash",
            Self::SideSkipped { .. } => "side_skipped",
            Self::DistributionSkipped { .. } => "distribution_skipped",
        }
    }

    /// Node this warning belongs to, when it belongs to one.
    pub fn node(&self) -> Option<&str> {
        match self {
            Self::OptionalSkipped { node, .. }
            | Self::UnverifiedGameVersion { node }
            | Self::UnverifiedLoader { node }
            | Self::UnverifiedProviderRange { node, .. }
            | Self::PinnedVersionOverride { node, .. }
            | Self::PinnedChannelOverride { node, .. }
            | Self::MissingIdentityHash { node }
            | Self::SideSkipped { node }
            | Self::DistributionSkipped { node } => Some(node),
            Self::DependencyCycle { .. }
            | Self::DuplicateContent { .. }
            | Self::DuplicateContentDifferentTarget { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::VersionRef;
    use pack_core::{GameRef, LoaderRef, LoaderType, LockedRuntime, OverrideSet};

    fn provider_file(sha256: &str, size: u64) -> ProviderFile {
        ProviderFile {
            provider: ProviderId::internal("modrinth"),
            project: ProjectRef {
                project_id: "AANobbMI".into(),
                slug: Some("sodium".into()),
                title: "Sodium".into(),
                authors: vec!["jellysquid".into()],
                license: Some("LGPL-3.0".into()),
                project_url: Some("https://modrinth.com/mod/sodium".into()),
            },
            version: VersionRef {
                version_id: "ver".into(),
                version_number: "0.5.11".into(),
                channel: ReleaseChannel::Stable,
                game_versions: vec!["1.21.1".into()],
                loaders: vec![LoaderType::Fabric],
            },
            file_id: "file".into(),
            filename: "sodium.jar".into(),
            size,
            hashes: ArtifactHashes::from_sha256(sha256),
            distribution_allowed: true,
            url: Some("https://cdn.example.org/sodium.jar".into()),
            local_path: None,
            side: Side::Both,
        }
    }

    fn artifact(sha256: &str, size: u64, target: &str) -> ResolvedArtifact {
        let file = provider_file(sha256, size);
        ResolvedArtifact {
            id: ArtifactId::new("sodium").expect("id"),
            kind: ArtifactKind::Mod,
            target: target.into(),
            side: Side::Both,
            required: true,
            size,
            hashes: file.hashes.clone(),
            source: ArtifactSource::Modrinth {
                project_id: "AANobbMI".into(),
                version_id: "ver".into(),
                file_id: "file".into(),
            },
            sources: vec![ArtifactSource::Modrinth {
                project_id: "AANobbMI".into(),
                version_id: "ver".into(),
                file_id: "file".into(),
            }],
            provider_file: file,
            provenance: Provenance {
                provider: ProviderId::internal("modrinth"),
                project_id: "AANobbMI".into(),
                version_id: "ver".into(),
                version_number: "0.5.11".into(),
                channel: ReleaseChannel::Stable,
                requested_by: vec!["sodium".into()],
            },
        }
    }

    fn pack(artifacts: Vec<ResolvedArtifact>) -> ResolvedPack {
        ResolvedPack {
            runtime: LockedRuntime {
                game: GameRef::minecraft("1.21.1"),
                loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
                java: None,
            },
            artifacts,
            overrides: OverrideSet::default(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn conversion_keeps_provenance_and_hashes() {
        let artifact = artifact(&"a".repeat(64), 100, "mods/sodium.jar");
        let converted = artifact.to_artifact();
        assert_eq!(converted.id.as_str(), "sodium");
        assert_eq!(
            converted.metadata.expect("metadata").name.as_deref(),
            Some("Sodium")
        );
        assert_eq!(
            converted.hashes.sha256.as_deref(),
            Some("a".repeat(64).as_str())
        );
    }

    #[test]
    fn missing_sha256_is_kept_for_a_draft_lock() {
        let mut artifact = artifact(&"a".repeat(64), 100, "mods/sodium.jar");
        artifact.hashes.sha256 = None;
        let converted = artifact.to_artifact();
        assert!(converted.hashes.sha256.is_none());
        assert!(!artifact.is_lockable());
    }

    #[test]
    fn unique_bytes_collapse_identical_objects() {
        let pack = pack(vec![
            artifact(&"a".repeat(64), 100, "mods/a.jar"),
            artifact(&"a".repeat(64), 100, "datapacks/a.jar"),
            artifact(&"b".repeat(64), 50, "mods/b.jar"),
        ]);
        assert_eq!(pack.total_bytes(), 250);
        assert_eq!(pack.unique_bytes(), 150);
    }

    #[test]
    fn environment_filter_uses_the_side_matrix() {
        let mut client = artifact(&"a".repeat(64), 100, "mods/a.jar");
        client.side = Side::Client;
        let mut server = artifact(&"b".repeat(64), 100, "mods/b.jar");
        server.side = Side::Server;
        let pack = pack(vec![client, server]);
        assert_eq!(pack.artifacts_for(Environment::Client).count(), 1);
        assert_eq!(pack.artifacts_for(Environment::Server).count(), 1);
    }

    #[test]
    fn lock_parts_bundle_runtime_artifacts_and_overrides() {
        let pack = pack(vec![artifact(&"a".repeat(64), 100, "mods/a.jar")]);
        let (runtime, artifacts, overrides) = pack.lock_parts();
        assert_eq!(runtime.game.version, "1.21.1");
        assert_eq!(artifacts.len(), 1);
        assert!(overrides.is_empty());
    }

    #[test]
    fn lock_stage_tracks_identity_hashes() {
        let pack = pack(vec![artifact(&"a".repeat(64), 100, "mods/a.jar")]);
        assert_eq!(pack.lock_stage(), LockStage::Final);
        let mut draft = pack;
        draft.artifacts[0].hashes.sha256 = None;
        assert_eq!(draft.lock_stage(), LockStage::Draft);
    }

    #[test]
    fn warning_codes_are_stable() {
        let warning = ResolutionWarning::DependencyCycle {
            path: vec!["modrinth/a".into()],
        };
        assert_eq!(warning.code(), "dependency_cycle");
        assert!(warning.node().is_none());
    }
}
