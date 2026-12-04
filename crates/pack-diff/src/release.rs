//! Release-to-release diffing.
//!
//! A [`ReleaseSnapshot`] is everything the launcher knows about one published
//! release: its manifest, lock, override bytes and the small release metadata block
//! that is not part of the lock. [`diff_releases`] compares two of them.
//!
//! The artifact, runtime and override path diff comes from
//! [`pack_lock::diff_locks`]. This module adds manifest and release metadata,
//! breaking-change classification, distribution warnings and optional text
//! previews of override bytes.

use std::collections::{BTreeMap, BTreeSet};

use pack_core::{
    ArtifactId, ArtifactKind, ArtifactSource, Environment, EnvironmentMatrix, EnvironmentSupport,
    JavaRequirement, LoaderRef, LoaderType, OverrideEntry, PackId, PackLock, PackManifest,
    ReleaseChannel, Side,
};
use pack_lock::diff::{
    ArtifactDiff, ArtifactField, ArtifactSnapshot, OverrideDiff, OverrideScope, PackChange,
    RuntimeChange,
};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::content::{ContentDiff, ContentLimits, diff_bytes};
use crate::instance::side_narrows;

/// One override file, including the bytes when the caller already has them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideFile {
    /// Which override layer the file came from.
    pub scope: OverrideScope,
    /// Instance-relative path.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256, lowercase hex.
    pub sha256: String,
    /// Content for a preview, when available. Large blobs are normally omitted.
    pub bytes: Option<Vec<u8>>,
}

impl OverrideFile {
    /// Builds an entry from a lock override record.
    pub fn from_entry(scope: OverrideScope, entry: &OverrideEntry, bytes: Option<Vec<u8>>) -> Self {
        Self {
            scope,
            path: entry.path.clone(),
            size: entry.size,
            sha256: entry.hashes.sha256.clone().unwrap_or_default(),
            bytes,
        }
    }
}

/// Release facts that live outside `pack.toml` and `pack.lock.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    /// Pack license, when the release declares one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Where the release was assembled from. Compared as a set.
    #[serde(default)]
    pub sources: Vec<String>,
    /// Channel this release was published to.
    pub channel: ReleaseChannel,
    /// Git tag, when published from git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_tag: Option<String>,
    /// Oldest launcher that understands the release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_launcher_version: Option<Version>,
}

impl ReleaseInfo {
    /// Release facts with only a channel set.
    pub fn new(channel: ReleaseChannel) -> Self {
        Self {
            license: None,
            sources: Vec::new(),
            channel,
            git_tag: None,
            min_launcher_version: None,
        }
    }
}

/// Everything needed to diff one release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseSnapshot {
    /// Declared intent.
    pub manifest: PackManifest,
    /// Resolved content.
    pub lock: PackLock,
    /// Override files, normally mirrored from [`PackLock::overrides`].
    pub overrides: Vec<OverrideFile>,
    /// Publication facts.
    pub info: ReleaseInfo,
}

/// A field of [`ReleaseInfo`] that changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MetadataField {
    /// License changed.
    License,
    /// The source set changed.
    Sources,
    /// Channel changed.
    Channel,
    /// Git tag changed.
    GitTag,
    /// Minimum launcher version changed.
    MinLauncherVersion,
}

impl MetadataField {
    /// Token used in changelog lines.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::License => "license",
            Self::Sources => "sources",
            Self::Channel => "channel",
            Self::GitTag => "gitTag",
            Self::MinLauncherVersion => "minLauncherVersion",
        }
    }
}

/// Release metadata changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataDiff {
    /// Older block.
    pub before: ReleaseInfo,
    /// Newer block.
    pub after: ReleaseInfo,
    /// Changed fields, in a fixed order.
    pub changes: Vec<MetadataField>,
}

impl MetadataDiff {
    /// True when the metadata is identical.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

/// A change that can stop an existing instance from working.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BreakingChange {
    /// Minecraft moved to a different compatibility line.
    MinecraftLine {
        /// Old game version.
        before: String,
        /// New game version.
        after: String,
    },
    /// The loader family changed, including vanilla to modded and back.
    LoaderFamily {
        /// Old loader label.
        before: String,
        /// New loader label.
        after: String,
    },
    /// Same loader family, different compatibility line.
    LoaderLine {
        /// Old loader label.
        before: String,
        /// New loader label.
        after: String,
    },
    /// The Java floor went up.
    JavaMajorIncrease {
        /// Old floor, `0` when the release had no requirement.
        before: u32,
        /// New floor.
        after: u32,
    },
    /// A required mod was removed.
    RemovedRequiredMod {
        /// Removed artifact id.
        id: ArtifactId,
        /// Removed target.
        target: String,
    },
    /// An artifact no longer supports an environment it used to support.
    SideNarrowed {
        /// Artifact id.
        id: ArtifactId,
        /// Old side.
        before: Side,
        /// New side.
        after: Side,
    },
    /// An override disappeared and nothing replaces it at the same path.
    RemovedOverride {
        /// Override layer.
        scope: OverrideScope,
        /// Removed path.
        path: String,
    },
}

impl BreakingChange {
    fn order_key(&self) -> (u8, String) {
        match self {
            Self::MinecraftLine { before, after } => (0, format!("{before}->{after}")),
            Self::LoaderFamily { before, after } => (1, format!("{before}->{after}")),
            Self::LoaderLine { before, after } => (2, format!("{before}->{after}")),
            Self::JavaMajorIncrease { before, after } => (3, format!("{before}->{after}")),
            Self::RemovedRequiredMod { id, target } => (4, format!("{id}@{target}")),
            Self::SideNarrowed { id, before, after } => (5, format!("{id}:{before:?}->{after:?}")),
            Self::RemovedOverride { scope, path } => (6, format!("{}:{path}", scope.as_str())),
        }
    }
}

/// A distribution concern that is not necessarily a break.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DistributionWarning {
    /// The pack level license changed.
    PackLicenseChanged {
        /// Old license.
        before: Option<String>,
        /// New license.
        after: Option<String>,
    },
    /// One artifact's reported license changed.
    ArtifactLicenseChanged {
        /// Artifact id.
        id: ArtifactId,
        /// Old license.
        before: Option<String>,
        /// New license.
        after: Option<String>,
    },
    /// Provenance moved to a different kind of source.
    ArtifactSourceChanged {
        /// Artifact id.
        id: ArtifactId,
        /// Old source tag.
        before: String,
        /// New source tag.
        after: String,
    },
    /// A newly added content file does not declare a license.
    AddedArtifactWithoutLicense {
        /// Artifact id.
        id: ArtifactId,
        /// Destination.
        target: String,
    },
}

impl DistributionWarning {
    fn order_key(&self) -> (u8, String) {
        match self {
            Self::PackLicenseChanged { before, after } => (
                0,
                format!(
                    "{}->{}",
                    before.as_deref().unwrap_or("none"),
                    after.as_deref().unwrap_or("none")
                ),
            ),
            Self::ArtifactLicenseChanged { id, .. } => (1, id.to_string()),
            Self::ArtifactSourceChanged { id, .. } => (2, id.to_string()),
            Self::AddedArtifactWithoutLicense { id, target } => (3, format!("{id}@{target}")),
        }
    }
}

/// An override whose bytes changed, with a preview when both sides were provided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideContentChange {
    /// Override layer.
    pub scope: OverrideScope,
    /// Instance-relative path.
    pub path: String,
    /// Text, binary or skipped comparison.
    pub diff: ContentDiff,
}

/// Full release comparison.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseDiff {
    /// Pack id from the newer manifest.
    pub pack_id: PackId,
    /// Pack name from the newer manifest.
    pub pack_name: String,
    /// Older pack version.
    pub base_version: Version,
    /// Newer pack version.
    pub remote_version: Version,
    /// Pack identity changes.
    pub pack: Vec<PackChange>,
    /// Runtime changes.
    pub runtime: Vec<RuntimeChange>,
    /// Artifact changes.
    pub artifacts: ArtifactDiff,
    /// Override path changes.
    pub overrides: OverrideDiff,
    /// Release metadata changes.
    pub metadata: MetadataDiff,
    /// Override previews for files whose bytes were supplied.
    pub override_contents: Vec<OverrideContentChange>,
    /// Breaking changes, sorted by kind then detail.
    pub breaking: Vec<BreakingChange>,
    /// Distribution warnings, sorted by kind then id.
    pub warnings: Vec<DistributionWarning>,
}

/// Counters shown next to a changelog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSummary {
    /// Artifacts only in the newer release.
    pub artifacts_added: usize,
    /// Artifacts only in the older release.
    pub artifacts_removed: usize,
    /// Artifacts changed in place.
    pub artifacts_updated: usize,
    /// Overrides only in the newer release.
    pub overrides_added: usize,
    /// Overrides only in the older release.
    pub overrides_removed: usize,
    /// Overrides changed in place.
    pub overrides_updated: usize,
    /// Runtime fields that changed.
    pub runtime_changes: usize,
    /// Release metadata fields that changed.
    pub metadata_changes: usize,
    /// Override content previews.
    pub content_changes: usize,
    /// Pack identity fields that changed.
    pub pack_changes: usize,
    /// Breaking changes.
    pub breaking_changes: usize,
    /// Distribution warnings.
    pub distribution_warnings: usize,
    /// Sum of sizes the update has to download.
    pub download_bytes: u64,
}

impl ReleaseDiff {
    /// True when the two releases are identical in every captured dimension.
    pub fn is_empty(&self) -> bool {
        self.pack.is_empty()
            && self.runtime.is_empty()
            && self.artifacts.is_empty()
            && self.overrides.is_empty()
            && self.metadata.is_empty()
            && self.override_contents.is_empty()
            && self.breaking.is_empty()
            && self.warnings.is_empty()
    }

    /// Counters for the summary line and the UI.
    pub fn summary(&self) -> ReleaseSummary {
        let download_bytes = self
            .artifacts
            .added
            .iter()
            .map(|artifact| artifact.size)
            .chain(
                self.artifacts
                    .updated
                    .iter()
                    .filter(|update| {
                        update.changes.contains(&ArtifactField::Hashes)
                            || update.changes.contains(&ArtifactField::Size)
                    })
                    .map(|update| update.after.size),
            )
            .chain(self.overrides.added.iter().map(|entry| entry.size))
            .chain(
                self.overrides
                    .updated
                    .iter()
                    .map(|update| update.after.size),
            )
            .fold(0u64, u64::saturating_add);

        ReleaseSummary {
            artifacts_added: self.artifacts.added.len(),
            artifacts_removed: self.artifacts.removed.len(),
            artifacts_updated: self.artifacts.updated.len(),
            overrides_added: self.overrides.added.len(),
            overrides_removed: self.overrides.removed.len(),
            overrides_updated: self.overrides.updated.len(),
            runtime_changes: self.runtime.len(),
            metadata_changes: self.metadata.changes.len(),
            content_changes: self.override_contents.len(),
            pack_changes: self.pack.len(),
            breaking_changes: self.breaking.len(),
            distribution_warnings: self.warnings.len(),
            download_bytes,
        }
    }

    /// True when the update is expected to break existing installs.
    pub fn has_breaking_changes(&self) -> bool {
        !self.breaking.is_empty()
    }
}

/// Compares `base` to `remote`.
pub fn diff_releases(base: ReleaseSnapshot, remote: ReleaseSnapshot) -> ReleaseDiff {
    let lock_diff = pack_lock::diff_locks(&base.lock, &remote.lock);
    let metadata = metadata_diff(&base.info, &remote.info);
    let override_contents = override_content_changes(&base.overrides, &remote.overrides);
    let warnings = distribution_warnings(&base.manifest, &remote.manifest, &lock_diff.artifacts);
    let mut breaking = breaking_changes(
        &base.lock,
        &remote.lock,
        &lock_diff.artifacts,
        &lock_diff.overrides,
    );
    breaking.sort_by_key(BreakingChange::order_key);

    ReleaseDiff {
        pack_id: remote.manifest.id.clone(),
        pack_name: remote.manifest.name.clone(),
        base_version: base.manifest.version.clone(),
        remote_version: remote.manifest.version.clone(),
        pack: lock_diff.pack,
        runtime: lock_diff.runtime,
        artifacts: lock_diff.artifacts,
        overrides: lock_diff.overrides,
        metadata,
        override_contents,
        breaking,
        warnings,
    }
}

fn metadata_diff(before: &ReleaseInfo, after: &ReleaseInfo) -> MetadataDiff {
    let mut changes = Vec::new();
    let before_sources = normalized_sources(&before.sources);
    let after_sources = normalized_sources(&after.sources);
    if before.license != after.license {
        changes.push(MetadataField::License);
    }
    if before_sources != after_sources {
        changes.push(MetadataField::Sources);
    }
    if before.channel != after.channel {
        changes.push(MetadataField::Channel);
    }
    if before.git_tag != after.git_tag {
        changes.push(MetadataField::GitTag);
    }
    if before.min_launcher_version != after.min_launcher_version {
        changes.push(MetadataField::MinLauncherVersion);
    }
    let mut before = before.clone();
    before.sources = before_sources;
    let mut after = after.clone();
    after.sources = after_sources;
    MetadataDiff {
        before,
        after,
        changes,
    }
}

fn normalized_sources(sources: &[String]) -> Vec<String> {
    let mut normalized = sources.to_vec();
    normalized.sort();
    normalized.dedup();
    normalized
}

fn override_content_changes(
    base: &[OverrideFile],
    remote: &[OverrideFile],
) -> Vec<OverrideContentChange> {
    let base_map = override_map(base);
    let remote_map = override_map(remote);
    let mut changes = Vec::new();
    for (key, after) in &remote_map {
        let Some(before) = base_map.get(key) else {
            continue;
        };
        if !before.sha256.is_empty() && before.sha256 == after.sha256 {
            continue;
        }
        let (Some(old_bytes), Some(new_bytes)) = (&before.bytes, &after.bytes) else {
            continue;
        };
        let diff = diff_bytes(old_bytes, new_bytes, &ContentLimits::default());
        if diff.is_equal() {
            continue;
        }
        changes.push(OverrideContentChange {
            scope: key.0,
            path: key.1.clone(),
            diff,
        });
    }
    changes.sort_by(|left, right| (left.scope, &left.path).cmp(&(right.scope, &right.path)));
    changes
}

fn override_map(files: &[OverrideFile]) -> BTreeMap<(OverrideScope, String), &OverrideFile> {
    files
        .iter()
        .map(|file| ((file.scope, file.path.clone()), file))
        .collect()
}

fn breaking_changes(
    base: &PackLock,
    remote: &PackLock,
    artifacts: &ArtifactDiff,
    overrides: &OverrideDiff,
) -> Vec<BreakingChange> {
    let mut changes = Vec::new();

    if let Some(change) = game_change(&base.runtime.game, &remote.runtime.game) {
        changes.push(change);
    }
    if let Some(change) =
        loader_change(base.runtime.loader.as_ref(), remote.runtime.loader.as_ref())
    {
        changes.push(change);
    }
    if let Some(change) = java_change(base.runtime.java, remote.runtime.java) {
        changes.push(change);
    }

    for removed in &artifacts.removed {
        if removed.kind == ArtifactKind::Mod && removed.required {
            changes.push(BreakingChange::RemovedRequiredMod {
                id: removed.id.clone(),
                target: removed.target.clone(),
            });
        }
    }

    for update in &artifacts.updated {
        if update
            .changes
            .contains(&pack_lock::diff::ArtifactField::Side)
            && side_narrows(update.before.side, update.after.side)
        {
            changes.push(BreakingChange::SideNarrowed {
                id: update.id.clone(),
                before: update.before.side,
                after: update.after.side,
            });
        }
    }

    let remote_paths = lock_paths(remote);
    for removed in &overrides.removed {
        if !remote_paths.contains(removed.path.as_str()) {
            changes.push(BreakingChange::RemovedOverride {
                scope: removed.scope,
                path: removed.path.clone(),
            });
        }
    }

    changes
}

fn game_change(before: &pack_core::GameRef, after: &pack_core::GameRef) -> Option<BreakingChange> {
    if before.id != after.id {
        return Some(BreakingChange::MinecraftLine {
            before: format!("{} {}", before.id, before.version),
            after: format!("{} {}", after.id, after.version),
        });
    }
    if before.version == after.version {
        return None;
    }
    match (
        minecraft_line(&before.version),
        minecraft_line(&after.version),
    ) {
        (Some(before_line), Some(after_line)) if before_line == after_line => None,
        _ => Some(BreakingChange::MinecraftLine {
            before: before.version.clone(),
            after: after.version.clone(),
        }),
    }
}

fn loader_change(before: Option<&LoaderRef>, after: Option<&LoaderRef>) -> Option<BreakingChange> {
    let before = effective_loader(before);
    let after = effective_loader(after);
    match (before, after) {
        (None, None) => None,
        (Some(before), Some(after)) if before.loader_type == after.loader_type => {
            if before.version == after.version {
                return None;
            }
            match (loader_line(&before.version), loader_line(&after.version)) {
                (Some(before_line), Some(after_line)) if before_line == after_line => None,
                _ => Some(BreakingChange::LoaderLine {
                    before: loader_label(Some(before)),
                    after: loader_label(Some(after)),
                }),
            }
        }
        _ => Some(BreakingChange::LoaderFamily {
            before: loader_label(before),
            after: loader_label(after),
        }),
    }
}

fn java_change(
    before: Option<JavaRequirement>,
    after: Option<JavaRequirement>,
) -> Option<BreakingChange> {
    let before = before.map_or(0, JavaRequirement::floor);
    let after = after.map_or(0, JavaRequirement::floor);
    (after > before).then_some(BreakingChange::JavaMajorIncrease { before, after })
}

fn minecraft_line(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

fn loader_line(version: &str) -> Option<(u64, u64)> {
    let parsed = Version::parse(version).ok()?;
    Some(if parsed.major == 0 {
        (0, parsed.minor)
    } else {
        (parsed.major, 0)
    })
}

fn loader_label(loader: Option<&LoaderRef>) -> String {
    match loader {
        Some(loader) => format!("{} {}", loader.loader_type, loader.version),
        None => "vanilla".to_owned(),
    }
}

/// `LoaderType::Vanilla` and `None` mean the same thing, so treat them alike.
fn effective_loader(loader: Option<&LoaderRef>) -> Option<&LoaderRef> {
    loader.filter(|loader| loader.loader_type != LoaderType::Vanilla)
}

fn lock_paths(lock: &PackLock) -> BTreeSet<&str> {
    lock.artifacts
        .iter()
        .map(|artifact| artifact.target.as_str())
        .chain(
            lock.overrides
                .common
                .iter()
                .chain(lock.overrides.client.iter())
                .chain(lock.overrides.server.iter())
                .map(|entry| entry.path.as_str()),
        )
        .collect()
}

fn distribution_warnings(
    base_manifest: &PackManifest,
    remote_manifest: &PackManifest,
    artifacts: &ArtifactDiff,
) -> Vec<DistributionWarning> {
    let mut warnings = Vec::new();
    if base_manifest.license != remote_manifest.license {
        warnings.push(DistributionWarning::PackLicenseChanged {
            before: base_manifest.license.clone(),
            after: remote_manifest.license.clone(),
        });
    }

    for added in &artifacts.added {
        if needs_license(added.kind) && license_of(added).is_none() {
            warnings.push(DistributionWarning::AddedArtifactWithoutLicense {
                id: added.id.clone(),
                target: added.target.clone(),
            });
        }
    }

    for update in &artifacts.updated {
        let before_license = license_of(&update.before);
        let after_license = license_of(&update.after);
        if before_license != after_license {
            warnings.push(DistributionWarning::ArtifactLicenseChanged {
                id: update.id.clone(),
                before: before_license.map(ToOwned::to_owned),
                after: after_license.map(ToOwned::to_owned),
            });
        }
        let before_source = update.before.source.kind_tag();
        let after_source = update.after.source.kind_tag();
        if before_source != after_source {
            warnings.push(DistributionWarning::ArtifactSourceChanged {
                id: update.id.clone(),
                before: before_source.to_owned(),
                after: after_source.to_owned(),
            });
        }
    }

    warnings.sort_by_key(DistributionWarning::order_key);
    warnings
}

fn license_of(artifact: &ArtifactSnapshot) -> Option<&str> {
    artifact
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.license.as_deref())
}

fn needs_license(kind: ArtifactKind) -> bool {
    matches!(
        kind,
        ArtifactKind::Mod
            | ArtifactKind::File
            | ArtifactKind::ResourcePack
            | ArtifactKind::ShaderPack
            | ArtifactKind::Datapack
    )
}

/// Label for a source kind without leaking URLs or credentials.
pub fn source_label(source: &ArtifactSource) -> String {
    match source {
        ArtifactSource::Modrinth { project_id, .. } => format!("modrinth:{}", project_id),
        ArtifactSource::CurseForge { project_id, .. } => format!("curseforge:{}", project_id),
        ArtifactSource::Direct { .. } => "direct".to_owned(),
        ArtifactSource::Git { .. } => "git".to_owned(),
        ArtifactSource::ArtifactStore { store, .. } => format!("artifact-store:{store}"),
        ArtifactSource::Embedded { .. } => "embedded".to_owned(),
    }
}

/// Matrix used by tests and renderers to describe a side value.
pub fn side_label(side: Side) -> String {
    match side {
        Side::Client => "client".to_owned(),
        Side::Server => "server".to_owned(),
        Side::Both => "both".to_owned(),
        Side::Optional(matrix) => format!(
            "client:{} server:{}",
            support_label(matrix, Environment::Client),
            support_label(matrix, Environment::Server)
        ),
    }
}

fn support_label(matrix: EnvironmentMatrix, environment: Environment) -> &'static str {
    match matrix.support_for(environment) {
        EnvironmentSupport::Required => "required",
        EnvironmentSupport::Optional => "optional",
        EnvironmentSupport::Unsupported => "unsupported",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pack_core::{
        Artifact, ArtifactHashes, ArtifactMetadata, LockStage, LockedPack, LockedRuntime,
        OverrideSet,
    };

    fn artifact(id: &str, target: &str, kind: ArtifactKind) -> Artifact {
        Artifact {
            id: ArtifactId::new(id).expect("id"),
            kind,
            target: target.to_owned(),
            side: Side::Both,
            required: true,
            size: 100,
            hashes: ArtifactHashes::from_sha256(format!("{:0>64}", id)),
            source: ArtifactSource::Modrinth {
                project_id: id.to_owned(),
                version_id: "v1".to_owned(),
                file_id: "f1".to_owned(),
            },
            metadata: Some(ArtifactMetadata {
                name: Some(id.to_owned()),
                license: Some("MIT".to_owned()),
                ..ArtifactMetadata::default()
            }),
        }
    }

    fn manifest(version: &str, license: Option<&str>) -> PackManifest {
        PackManifest {
            schema_version: 1,
            id: PackId::new("com.example.pack").expect("id"),
            name: "Example Pack".to_owned(),
            version: Version::parse(version).expect("version"),
            summary: None,
            description: None,
            authors: Vec::new(),
            license: license.map(ToOwned::to_owned),
            links: pack_core::Links::default(),
            game: pack_core::GameRef::minecraft("1.21.1"),
            loader: None,
            java: None,
            distribution: pack_core::Distribution::default(),
            requires: Vec::new(),
            dependencies: Vec::new(),
            overrides: pack_core::OverrideLayout::default(),
            icon: None,
            screenshots: Vec::new(),
        }
    }

    fn lock(version: &str, artifacts: Vec<Artifact>, overrides: OverrideSet) -> PackLock {
        PackLock {
            schema_version: 1,
            stage: LockStage::Final,
            pack: LockedPack {
                id: PackId::new("com.example.pack").expect("id"),
                version: Version::parse(version).expect("version"),
            },
            runtime: LockedRuntime {
                game: pack_core::GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts,
            overrides,
            release: None,
        }
    }

    fn snapshot(
        version: &str,
        license: Option<&str>,
        artifacts: Vec<Artifact>,
        overrides: OverrideSet,
        info: ReleaseInfo,
    ) -> ReleaseSnapshot {
        ReleaseSnapshot {
            manifest: manifest(version, license),
            lock: lock(version, artifacts, overrides),
            overrides: Vec::new(),
            info,
        }
    }

    fn plain(version: &str) -> ReleaseSnapshot {
        snapshot(
            version,
            Some("MIT"),
            Vec::new(),
            OverrideSet::default(),
            ReleaseInfo::new(ReleaseChannel::Stable),
        )
    }

    #[test]
    fn empty_diff_for_identical_releases() {
        let base = plain("1.0.0");
        let diff = diff_releases(base.clone(), base);
        assert!(diff.is_empty());
        assert!(!diff.has_breaking_changes());
        let summary = diff.summary();
        assert_eq!(summary.download_bytes, 0);
        assert_eq!(summary.breaking_changes, 0);
        assert_eq!(summary.artifacts_added, 0);
    }

    #[test]
    fn artifacts_are_added_removed_updated_and_renamed() {
        let mut beta = artifact("beta", "mods/beta.jar", ArtifactKind::Mod);
        beta.metadata = Some(ArtifactMetadata {
            name: Some("Beta".to_owned()),
            license: Some("MIT".to_owned()),
            ..ArtifactMetadata::default()
        });
        let base = snapshot(
            "1.0.0",
            Some("MIT"),
            vec![
                artifact("alpha", "mods/alpha.jar", ArtifactKind::Mod),
                beta,
                artifact("gamma", "config/gamma.toml", ArtifactKind::Config),
            ],
            OverrideSet::default(),
            ReleaseInfo::new(ReleaseChannel::Stable),
        );

        let mut beta_moved = artifact("beta", "mods/beta-2.jar", ArtifactKind::Mod);
        beta_moved.hashes = ArtifactHashes::from_sha256("b".repeat(64));
        beta_moved.size = 200;
        let mut gamma = artifact("gamma", "config/gamma.toml", ArtifactKind::Config);
        gamma.source = ArtifactSource::Direct {
            url: "https://example.org/gamma.toml".to_owned(),
        };
        gamma.metadata = None;
        let mut delta = artifact("delta", "mods/delta.jar", ArtifactKind::Mod);
        delta.metadata = None;
        let remote = snapshot(
            "1.1.0",
            Some("MIT"),
            vec![
                beta_moved,
                gamma,
                delta,
                artifact("epsilon", "mods/epsilon.jar", ArtifactKind::Mod),
            ],
            OverrideSet::default(),
            ReleaseInfo::new(ReleaseChannel::Stable),
        );

        let diff = diff_releases(base, remote);
        assert_eq!(diff.artifacts.added.len(), 2);
        let added: Vec<&str> = diff
            .artifacts
            .added
            .iter()
            .map(|artifact| artifact.id.as_str())
            .collect();
        assert_eq!(added, ["delta", "epsilon"]);
        assert_eq!(diff.artifacts.removed.len(), 1);
        assert_eq!(diff.artifacts.removed[0].id.as_str(), "alpha");
        assert_eq!(diff.artifacts.updated.len(), 2);

        let beta = diff
            .artifacts
            .updated
            .iter()
            .find(|update| update.id.as_str() == "beta")
            .expect("beta update");
        assert!(beta.changes.contains(&ArtifactField::Target));
        assert!(beta.changes.contains(&ArtifactField::Hashes));
        assert!(beta.changes.contains(&ArtifactField::Size));

        assert!(diff.breaking.iter().any(|change| matches!(
            change,
            BreakingChange::RemovedRequiredMod { id, .. } if id.as_str() == "alpha"
        )));
        assert!(diff.warnings.iter().any(|warning| matches!(
            warning,
            DistributionWarning::AddedArtifactWithoutLicense { id, .. } if id.as_str() == "delta"
        )));
        assert!(diff.warnings.iter().any(|warning| matches!(
            warning,
            DistributionWarning::ArtifactSourceChanged { id, .. } if id.as_str() == "gamma"
        )));
    }

    #[test]
    fn side_narrowing_is_breaking() {
        let gamma = artifact("gamma", "mods/gamma.jar", ArtifactKind::Mod);
        let base = snapshot(
            "1.0.0",
            Some("MIT"),
            vec![gamma.clone()],
            OverrideSet::default(),
            ReleaseInfo::new(ReleaseChannel::Stable),
        );
        let mut narrowed = gamma;
        narrowed.side = Side::Client;
        let remote = snapshot(
            "2.0.0",
            Some("MIT"),
            vec![narrowed],
            OverrideSet::default(),
            ReleaseInfo::new(ReleaseChannel::Stable),
        );

        let diff = diff_releases(base, remote);
        assert!(diff.breaking.iter().any(|change| matches!(
            change,
            BreakingChange::SideNarrowed { id, .. } if id.as_str() == "gamma"
        )));
        assert_eq!(diff.summary().breaking_changes, 1);
    }

    #[test]
    fn runtime_lines_drive_breaking_flags() {
        let mut base = plain("1.0.0");
        base.lock.runtime.game = pack_core::GameRef::minecraft("1.20.1");
        base.lock.runtime.loader = Some(LoaderRef::new(pack_core::LoaderType::Fabric, "0.16.9"));
        base.lock.runtime.java = Some(JavaRequirement::exact(17));

        let mut remote = plain("2.0.0");
        remote.lock.runtime.game = pack_core::GameRef::minecraft("1.21.1");
        remote.lock.runtime.loader = Some(LoaderRef::new(pack_core::LoaderType::Quilt, "0.24.0"));
        remote.lock.runtime.java = Some(JavaRequirement::exact(21));

        let diff = diff_releases(base, remote);
        assert!(
            diff.breaking
                .iter()
                .any(|change| matches!(change, BreakingChange::MinecraftLine { .. }))
        );
        assert!(
            diff.breaking
                .iter()
                .any(|change| matches!(change, BreakingChange::LoaderFamily { .. }))
        );
        assert!(diff.breaking.iter().any(|change| matches!(
            change,
            BreakingChange::JavaMajorIncrease {
                before: 17,
                after: 21
            }
        )));
    }

    #[test]
    fn patches_and_loader_builds_are_not_breaking() {
        let mut base = plain("1.0.0");
        base.lock.runtime.game = pack_core::GameRef::minecraft("1.21.1");
        base.lock.runtime.loader = Some(LoaderRef::new(pack_core::LoaderType::Fabric, "0.16.9"));
        base.lock.runtime.java = Some(JavaRequirement::exact(21));

        let mut remote = plain("1.0.1");
        remote.lock.runtime.game = pack_core::GameRef::minecraft("1.21.2");
        remote.lock.runtime.loader = Some(LoaderRef::new(pack_core::LoaderType::Fabric, "0.16.10"));
        remote.lock.runtime.java = Some(JavaRequirement::exact(21));

        let diff = diff_releases(base, remote);
        assert_eq!(diff.runtime.len(), 2);
        assert!(diff.breaking.is_empty(), "{:?}", diff.breaking);
    }

    #[test]
    fn vanilla_loader_representations_do_not_break() {
        let mut base = plain("1.0.0");
        base.lock.runtime.loader = Some(LoaderRef::new(pack_core::LoaderType::Vanilla, "1.0"));
        let remote = plain("1.0.0");
        let diff = diff_releases(base, remote);
        assert!(diff.breaking.is_empty(), "{:?}", diff.breaking);
    }

    #[test]
    fn removed_override_breaks_only_without_a_replacement() {
        let mut base_overrides = OverrideSet::default();
        base_overrides.common.push(OverrideEntry {
            path: "config/a.toml".to_owned(),
            size: 10,
            hashes: ArtifactHashes::from_sha256("a".repeat(64)),
        });
        base_overrides.client.push(OverrideEntry {
            path: "options.txt".to_owned(),
            size: 10,
            hashes: ArtifactHashes::from_sha256("b".repeat(64)),
        });
        base_overrides.server.push(OverrideEntry {
            path: "server.properties".to_owned(),
            size: 10,
            hashes: ArtifactHashes::from_sha256("c".repeat(64)),
        });

        let mut remote_overrides = OverrideSet::default();
        remote_overrides.common.push(OverrideEntry {
            path: "options.txt".to_owned(),
            size: 10,
            hashes: ArtifactHashes::from_sha256("b".repeat(64)),
        });

        let base = snapshot(
            "1.0.0",
            Some("MIT"),
            Vec::new(),
            base_overrides,
            ReleaseInfo::new(ReleaseChannel::Stable),
        );
        let remote = snapshot(
            "2.0.0",
            Some("MIT"),
            Vec::new(),
            remote_overrides,
            ReleaseInfo::new(ReleaseChannel::Stable),
        );

        let diff = diff_releases(base, remote);
        let removed: Vec<_> = diff
            .breaking
            .iter()
            .filter_map(|change| match change {
                BreakingChange::RemovedOverride { path, .. } => Some(path.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(removed, ["config/a.toml", "server.properties"]);
    }

    #[test]
    fn override_replaced_by_artifact_is_not_breaking() {
        let mut base_overrides = OverrideSet::default();
        base_overrides.common.push(OverrideEntry {
            path: "config/a.toml".to_owned(),
            size: 10,
            hashes: ArtifactHashes::from_sha256("a".repeat(64)),
        });
        let base = snapshot(
            "1.0.0",
            Some("MIT"),
            Vec::new(),
            base_overrides,
            ReleaseInfo::new(ReleaseChannel::Stable),
        );
        let remote = snapshot(
            "2.0.0",
            Some("MIT"),
            vec![artifact("a", "config/a.toml", ArtifactKind::Config)],
            OverrideSet::default(),
            ReleaseInfo::new(ReleaseChannel::Stable),
        );

        let diff = diff_releases(base, remote);
        assert!(diff.breaking.is_empty(), "{:?}", diff.breaking);
    }

    #[test]
    fn metadata_changes_are_reported_as_a_set() {
        let base = plain("1.0.0");
        let mut remote = plain("1.0.0");
        remote.manifest.license = Some("Apache-2.0".to_owned());
        remote.info.license = Some("Apache-2.0".to_owned());
        remote.info.channel = ReleaseChannel::Beta;
        remote.info.sources = vec![
            "https://b.example".to_owned(),
            "https://a.example".to_owned(),
        ];
        remote.info.git_tag = Some("v1.0.0".to_owned());
        remote.info.min_launcher_version = Some(Version::new(0, 2, 0));

        let diff = diff_releases(base, remote);
        assert_eq!(
            diff.metadata.changes,
            [
                MetadataField::License,
                MetadataField::Sources,
                MetadataField::Channel,
                MetadataField::GitTag,
                MetadataField::MinLauncherVersion
            ]
        );
        assert!(
            diff.warnings
                .iter()
                .any(|warning| matches!(warning, DistributionWarning::PackLicenseChanged { .. }))
        );
    }

    #[test]
    fn source_order_alone_is_not_a_change() {
        let mut base = plain("1.0.0");
        base.info.sources = vec![
            "https://a.example".to_owned(),
            "https://b.example".to_owned(),
        ];
        let mut remote = plain("1.0.0");
        remote.info.sources = vec![
            "https://b.example".to_owned(),
            "https://a.example".to_owned(),
        ];
        let diff = diff_releases(base, remote);
        assert!(diff.metadata.is_empty());
    }

    #[test]
    fn override_bytes_produce_a_redacted_preview() {
        let make_entry = |sha: &str, size: u64| OverrideEntry {
            path: "config/secrets.toml".to_owned(),
            size,
            hashes: ArtifactHashes::from_sha256(sha.to_owned()),
        };
        let mut base_lock_overrides = OverrideSet::default();
        base_lock_overrides
            .common
            .push(make_entry(&"a".repeat(64), 18));
        let mut remote_lock_overrides = OverrideSet::default();
        remote_lock_overrides
            .common
            .push(make_entry(&"b".repeat(64), 18));

        let mut base = snapshot(
            "1.0.0",
            Some("MIT"),
            Vec::new(),
            base_lock_overrides,
            ReleaseInfo::new(ReleaseChannel::Stable),
        );
        base.overrides = vec![OverrideFile {
            scope: OverrideScope::Common,
            path: "config/secrets.toml".to_owned(),
            size: 18,
            sha256: "a".repeat(64),
            bytes: Some(b"password = old123\n".to_vec()),
        }];
        let mut remote = snapshot(
            "1.1.0",
            Some("MIT"),
            Vec::new(),
            remote_lock_overrides,
            ReleaseInfo::new(ReleaseChannel::Stable),
        );
        remote.overrides = vec![OverrideFile {
            scope: OverrideScope::Common,
            path: "config/secrets.toml".to_owned(),
            size: 18,
            sha256: "b".repeat(64),
            bytes: Some(b"password = new456\n".to_vec()),
        }];

        let diff = diff_releases(base, remote);
        assert_eq!(diff.override_contents.len(), 1);
        let view = diff.override_contents[0]
            .diff
            .as_text()
            .expect("text preview");
        assert!(view.redacted);
        let rendered = format!("{:?}", diff.override_contents[0]);
        assert!(!rendered.contains("old123"));
        assert!(!rendered.contains("new456"));
    }

    #[test]
    fn output_is_deterministic_when_inputs_are_shuffled() {
        let mut artifacts = vec![
            artifact("a", "mods/a.jar", ArtifactKind::Mod),
            artifact("b", "mods/b.jar", ArtifactKind::Mod),
            artifact("c", "mods/c.jar", ArtifactKind::Mod),
        ];
        let base = snapshot(
            "1.0.0",
            Some("MIT"),
            artifacts.clone(),
            OverrideSet::default(),
            ReleaseInfo::new(ReleaseChannel::Stable),
        );
        artifacts.reverse();
        let mut remote = snapshot(
            "2.0.0",
            Some("MIT"),
            artifacts,
            OverrideSet::default(),
            ReleaseInfo::new(ReleaseChannel::Stable),
        );
        remote.info.sources = vec![
            "https://b.example".to_owned(),
            "https://a.example".to_owned(),
        ];
        let mut shuffled = remote.clone();
        shuffled.info.sources.reverse();

        let first = diff_releases(base.clone(), remote);
        let second = diff_releases(base, shuffled);
        assert_eq!(first, second);
    }

    #[test]
    fn summary_counts_what_has_to_be_downloaded() {
        let mut base = plain("1.0.0");
        base.lock
            .artifacts
            .push(artifact("a", "mods/a.jar", ArtifactKind::Mod));
        base.lock
            .artifacts
            .push(artifact("c", "mods/c.jar", ArtifactKind::Mod));
        let mut remote = plain("1.1.0");
        let mut updated = artifact("a", "mods/a.jar", ArtifactKind::Mod);
        updated.size = 250;
        remote.lock.artifacts.push(updated);
        remote
            .lock
            .artifacts
            .push(artifact("b", "mods/b.jar", ArtifactKind::Mod));
        let mut metadata_only = artifact("c", "mods/c.jar", ArtifactKind::Mod);
        metadata_only.metadata = Some(ArtifactMetadata {
            name: Some("C".to_owned()),
            license: Some("Apache-2.0".to_owned()),
            ..ArtifactMetadata::default()
        });
        remote.lock.artifacts.push(metadata_only);

        let diff = diff_releases(base, remote);
        let summary = diff.summary();
        assert_eq!(summary.artifacts_added, 1);
        assert_eq!(summary.artifacts_updated, 2);
        assert_eq!(summary.download_bytes, 350);
    }
}
