//! Semantic diff between two locks.
//!
//! The output is intentionally boring: vectors in a fixed order, no maps with
//! random iteration, no timestamps. Feed it to the changelog renderer or to the UI
//! and the same pair of locks always produces the same result.

use std::collections::BTreeMap;

use pack_core::model::artifact::{Artifact, ArtifactKind, ArtifactMetadata};
use pack_core::model::hashes::ArtifactHashes;
use pack_core::model::ids::ArtifactId;
use pack_core::model::lock::{LockedPack, OverrideEntry, PackLock, ReleaseMetadata};
use pack_core::model::runtime::{JavaRequirement, LockedRuntime};
use pack_core::model::side::Side;
use pack_core::model::source::ArtifactSource;

/// Which override directory an entry came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OverrideScope {
    /// Shared overrides.
    Common,
    /// Client-only overrides.
    Client,
    /// Server-only overrides.
    Server,
}

impl OverrideScope {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Common => "common",
            Self::Client => "client",
            Self::Server => "server",
        }
    }
}

/// Snapshot of one artifact, small enough for a changelog entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactSnapshot {
    /// Stable id.
    pub id: ArtifactId,
    /// Content kind.
    pub kind: ArtifactKind,
    /// Instance-relative destination.
    pub target: String,
    /// Environment applicability.
    pub side: Side,
    /// Whether the file may be skipped.
    pub required: bool,
    /// Exact size.
    pub size: u64,
    /// Verification hashes.
    pub hashes: ArtifactHashes,
    /// Where the bytes come from.
    pub source: ArtifactSource,
    /// Optional descriptive metadata.
    pub metadata: Option<ArtifactMetadata>,
}

impl ArtifactSnapshot {
    fn from_artifact(artifact: &Artifact) -> Self {
        Self {
            id: artifact.id.clone(),
            kind: artifact.kind,
            target: artifact.target.clone(),
            side: artifact.side,
            required: artifact.required,
            size: artifact.size,
            hashes: artifact.hashes.clone(),
            source: artifact.source.clone(),
            metadata: artifact.metadata.clone(),
        }
    }
}

/// What differs inside one artifact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArtifactField {
    /// Kind changed.
    Kind,
    /// Target changed.
    Target,
    /// Side changed.
    Side,
    /// Required flag changed.
    Required,
    /// Size changed.
    Size,
    /// Any verification hash changed.
    Hashes,
    /// Source changed.
    Source,
    /// Descriptive metadata changed.
    Metadata,
}

impl ArtifactField {
    /// Token used in changelog lines.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Kind => "kind",
            Self::Target => "target",
            Self::Side => "side",
            Self::Required => "required",
            Self::Size => "size",
            Self::Hashes => "hashes",
            Self::Source => "source",
            Self::Metadata => "metadata",
        }
    }
}

/// One artifact present in both locks but changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactUpdate {
    /// Stable id.
    pub id: ArtifactId,
    /// Older state.
    pub before: ArtifactSnapshot,
    /// Newer state.
    pub after: ArtifactSnapshot,
    /// Fields that differ, in a fixed order.
    pub changes: Vec<ArtifactField>,
}

/// Artifact-level changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArtifactDiff {
    /// Only in the newer lock, sorted by id.
    pub added: Vec<ArtifactSnapshot>,
    /// Only in the older lock, sorted by id.
    pub removed: Vec<ArtifactSnapshot>,
    /// In both but changed, sorted by id.
    pub updated: Vec<ArtifactUpdate>,
}

impl ArtifactDiff {
    /// True when no artifact changed.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.updated.is_empty()
    }
}

/// Snapshot of one override entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideSnapshot {
    /// Which layer it belongs to.
    pub scope: OverrideScope,
    /// Instance-relative path.
    pub path: String,
    /// Exact size.
    pub size: u64,
    /// Verification hashes.
    pub hashes: ArtifactHashes,
}

/// What differs inside one override entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OverrideField {
    /// Size changed.
    Size,
    /// Hashes changed.
    Hashes,
}

impl OverrideField {
    /// Token used in changelog lines.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Size => "size",
            Self::Hashes => "hashes",
        }
    }
}

/// One override entry present in both locks but changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideUpdate {
    /// Which layer it belongs to.
    pub scope: OverrideScope,
    /// Instance-relative path.
    pub path: String,
    /// Older state.
    pub before: OverrideSnapshot,
    /// Newer state.
    pub after: OverrideSnapshot,
    /// Fields that differ, in a fixed order.
    pub changes: Vec<OverrideField>,
}

/// Override-level changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverrideDiff {
    /// Only in the newer lock, sorted by scope then path.
    pub added: Vec<OverrideSnapshot>,
    /// Only in the older lock, sorted by scope then path.
    pub removed: Vec<OverrideSnapshot>,
    /// In both but changed, sorted by scope then path.
    pub updated: Vec<OverrideUpdate>,
}

impl OverrideDiff {
    /// True when no override changed.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.updated.is_empty()
    }
}

/// Runtime field that changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuntimeField {
    /// Game id or version.
    Game,
    /// Loader family or build.
    Loader,
    /// Java requirement.
    Java,
}

impl RuntimeField {
    /// Token used in changelog lines.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::Loader => "loader",
            Self::Java => "java",
        }
    }
}

/// One runtime field change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeChange {
    /// Which field.
    pub field: RuntimeField,
    /// Older value, already formatted for display.
    pub before: String,
    /// Newer value, already formatted for display.
    pub after: String,
}

/// Pack identity field that changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PackField {
    /// Pack id.
    Id,
    /// Pack version.
    Version,
}

impl PackField {
    /// Token used in changelog lines.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Version => "version",
        }
    }
}

/// One pack identity change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackChange {
    /// Which field.
    pub field: PackField,
    /// Older value.
    pub before: String,
    /// Newer value.
    pub after: String,
}

/// Release metadata field that changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReleaseField {
    /// Release version.
    Version,
    /// Release channel.
    Channel,
    /// Git tag.
    GitTag,
    /// Canonical lock digest.
    LockDigest,
    /// Minimum launcher version.
    MinLauncherVersion,
}

impl ReleaseField {
    /// Token used in changelog lines.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Version => "version",
            Self::Channel => "channel",
            Self::GitTag => "gitTag",
            Self::LockDigest => "lockDigest",
            Self::MinLauncherVersion => "minLauncherVersion",
        }
    }
}

/// Release-level changes. `before`/`after` being `None` means the block was
/// added or removed; `changes` only lists fields when both blocks exist.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReleaseDiff {
    /// Older release block.
    pub before: Option<ReleaseMetadata>,
    /// Newer release block.
    pub after: Option<ReleaseMetadata>,
    /// Changed fields, in a fixed order.
    pub changes: Vec<ReleaseField>,
}

impl ReleaseDiff {
    /// True when the release block is identical (or absent in both).
    pub fn is_empty(&self) -> bool {
        self.before == self.after
    }
}

/// Everything that differs between two locks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LockDiff {
    /// Pack identity changes, in a fixed order.
    pub pack: Vec<PackChange>,
    /// Runtime changes, in a fixed order.
    pub runtime: Vec<RuntimeChange>,
    /// Artifact changes.
    pub artifacts: ArtifactDiff,
    /// Override changes.
    pub overrides: OverrideDiff,
    /// Release metadata changes.
    pub release: ReleaseDiff,
}

impl LockDiff {
    /// True when the two locks describe the same content and release.
    pub fn is_empty(&self) -> bool {
        self.pack.is_empty()
            && self.runtime.is_empty()
            && self.artifacts.is_empty()
            && self.overrides.is_empty()
            && self.release.is_empty()
    }

    /// Renders the diff as deterministic changelog lines.
    ///
    /// Lines are ordered: pack, runtime, artifacts, overrides, release. Empty diffs
    /// produce an empty vector, not a placeholder line.
    pub fn render_changelog(&self) -> Vec<String> {
        let mut lines = Vec::new();

        for change in &self.pack {
            lines.push(format!(
                "pack {}: {} -> {}",
                change.field.as_str(),
                change.before,
                change.after
            ));
        }
        for change in &self.runtime {
            lines.push(format!(
                "runtime {}: {} -> {}",
                change.field.as_str(),
                change.before,
                change.after
            ));
        }
        for artifact in &self.artifacts.added {
            lines.push(format!(
                "added {} `{}` at {}",
                artifact.kind, artifact.id, artifact.target
            ));
        }
        for artifact in &self.artifacts.removed {
            lines.push(format!(
                "removed {} `{}` from {}",
                artifact.kind, artifact.id, artifact.target
            ));
        }
        for update in &self.artifacts.updated {
            let fields: Vec<_> = update.changes.iter().map(|field| field.as_str()).collect();
            lines.push(format!(
                "updated `{}` at {} ({})",
                update.id,
                update.after.target,
                fields.join(", ")
            ));
        }
        for entry in &self.overrides.added {
            lines.push(format!(
                "added override `{}` to {}",
                entry.path,
                entry.scope.as_str()
            ));
        }
        for entry in &self.overrides.removed {
            lines.push(format!(
                "removed override `{}` from {}",
                entry.path,
                entry.scope.as_str()
            ));
        }
        for update in &self.overrides.updated {
            let fields: Vec<_> = update.changes.iter().map(|field| field.as_str()).collect();
            lines.push(format!(
                "updated override `{}` in {} ({})",
                update.path,
                update.scope.as_str(),
                fields.join(", ")
            ));
        }
        for field in &self.release.changes {
            if let (Some(before), Some(after)) = (&self.release.before, &self.release.after) {
                lines.push(format!(
                    "release {}: {} -> {}",
                    field.as_str(),
                    release_field_value(before, *field),
                    release_field_value(after, *field)
                ));
            }
        }
        if self.release.before.is_none()
            && let Some(after) = &self.release.after
        {
            lines.push(format!(
                "release {} added on channel {}",
                after.version, after.channel
            ));
        } else if self.release.after.is_none()
            && let Some(before) = &self.release.before
        {
            lines.push(format!(
                "release {} removed from channel {}",
                before.version, before.channel
            ));
        }

        lines
    }
}

/// Computes the semantic diff from `before` to `after`.
pub fn diff_locks(before: &PackLock, after: &PackLock) -> LockDiff {
    LockDiff {
        pack: pack_changes(&before.pack, &after.pack),
        runtime: runtime_changes(&before.runtime, &after.runtime),
        artifacts: artifact_diff(before, after),
        overrides: override_diff(before, after),
        release: release_diff(before.release.as_ref(), after.release.as_ref()),
    }
}

fn pack_changes(before: &LockedPack, after: &LockedPack) -> Vec<PackChange> {
    let mut changes = Vec::new();
    if before.id != after.id {
        changes.push(PackChange {
            field: PackField::Id,
            before: before.id.to_string(),
            after: after.id.to_string(),
        });
    }
    if before.version != after.version {
        changes.push(PackChange {
            field: PackField::Version,
            before: before.version.to_string(),
            after: after.version.to_string(),
        });
    }
    changes
}

fn runtime_changes(before: &LockedRuntime, after: &LockedRuntime) -> Vec<RuntimeChange> {
    let mut changes = Vec::new();
    if before.game != after.game {
        changes.push(RuntimeChange {
            field: RuntimeField::Game,
            before: format!("{} {}", before.game.id, before.game.version),
            after: format!("{} {}", after.game.id, after.game.version),
        });
    }
    if before.loader != after.loader {
        changes.push(RuntimeChange {
            field: RuntimeField::Loader,
            before: loader_label(before.loader.as_ref()),
            after: loader_label(after.loader.as_ref()),
        });
    }
    if before.java != after.java {
        changes.push(RuntimeChange {
            field: RuntimeField::Java,
            before: java_label(before.java),
            after: java_label(after.java),
        });
    }
    changes
}

fn loader_label(loader: Option<&pack_core::LoaderRef>) -> String {
    match loader {
        Some(loader) => format!("{} {}", loader.loader_type, loader.version),
        None => "vanilla".to_owned(),
    }
}

fn java_label(java: Option<JavaRequirement>) -> String {
    match java {
        Some(requirement) => match requirement.minimum_major {
            Some(minimum) if minimum != requirement.major => {
                format!("{} (minimum {minimum})", requirement.major)
            }
            _ => requirement.major.to_string(),
        },
        None => "unset".to_owned(),
    }
}

fn artifact_diff(before: &PackLock, after: &PackLock) -> ArtifactDiff {
    let mut before_artifacts: BTreeMap<&str, &Artifact> = BTreeMap::new();
    for artifact in &before.artifacts {
        before_artifacts.insert(artifact.id.as_str(), artifact);
    }
    let mut after_artifacts: BTreeMap<&str, &Artifact> = BTreeMap::new();
    for artifact in &after.artifacts {
        after_artifacts.insert(artifact.id.as_str(), artifact);
    }

    let mut diff = ArtifactDiff::default();
    for (id, artifact) in &after_artifacts {
        match before_artifacts.get(id) {
            Some(previous) => {
                let changes = artifact_field_changes(previous, artifact);
                if !changes.is_empty() {
                    diff.updated.push(ArtifactUpdate {
                        id: artifact.id.clone(),
                        before: ArtifactSnapshot::from_artifact(previous),
                        after: ArtifactSnapshot::from_artifact(artifact),
                        changes,
                    });
                }
            }
            None => diff.added.push(ArtifactSnapshot::from_artifact(artifact)),
        }
    }
    for (id, artifact) in &before_artifacts {
        if !after_artifacts.contains_key(id) {
            diff.removed.push(ArtifactSnapshot::from_artifact(artifact));
        }
    }
    diff
}

fn artifact_field_changes(before: &Artifact, after: &Artifact) -> Vec<ArtifactField> {
    let mut changes = Vec::new();
    if before.kind != after.kind {
        changes.push(ArtifactField::Kind);
    }
    if before.target != after.target {
        changes.push(ArtifactField::Target);
    }
    if before.side != after.side {
        changes.push(ArtifactField::Side);
    }
    if before.required != after.required {
        changes.push(ArtifactField::Required);
    }
    if before.size != after.size {
        changes.push(ArtifactField::Size);
    }
    if before.hashes != after.hashes {
        changes.push(ArtifactField::Hashes);
    }
    if before.source != after.source {
        changes.push(ArtifactField::Source);
    }
    if before.metadata != after.metadata {
        changes.push(ArtifactField::Metadata);
    }
    changes
}

fn override_entries(lock: &PackLock) -> BTreeMap<(OverrideScope, &str), &OverrideEntry> {
    let mut entries = BTreeMap::new();
    for (scope, items) in [
        (OverrideScope::Common, lock.overrides.common.as_slice()),
        (OverrideScope::Client, lock.overrides.client.as_slice()),
        (OverrideScope::Server, lock.overrides.server.as_slice()),
    ] {
        for entry in items {
            entries.insert((scope, entry.path.as_str()), entry);
        }
    }
    entries
}

fn override_diff(before: &PackLock, after: &PackLock) -> OverrideDiff {
    let before_entries = override_entries(before);
    let after_entries = override_entries(after);
    let mut diff = OverrideDiff::default();

    for (key, entry) in &after_entries {
        match before_entries.get(key) {
            Some(previous) => {
                let mut changes = Vec::new();
                if previous.size != entry.size {
                    changes.push(OverrideField::Size);
                }
                if previous.hashes != entry.hashes {
                    changes.push(OverrideField::Hashes);
                }
                if !changes.is_empty() {
                    diff.updated.push(OverrideUpdate {
                        scope: key.0,
                        path: key.1.to_owned(),
                        before: override_snapshot(key.0, previous),
                        after: override_snapshot(key.0, entry),
                        changes,
                    });
                }
            }
            None => diff.added.push(override_snapshot(key.0, entry)),
        }
    }
    for (key, entry) in &before_entries {
        if !after_entries.contains_key(key) {
            diff.removed.push(override_snapshot(key.0, entry));
        }
    }
    diff
}

fn override_snapshot(scope: OverrideScope, entry: &OverrideEntry) -> OverrideSnapshot {
    OverrideSnapshot {
        scope,
        path: entry.path.clone(),
        size: entry.size,
        hashes: entry.hashes.clone(),
    }
}

fn release_diff(before: Option<&ReleaseMetadata>, after: Option<&ReleaseMetadata>) -> ReleaseDiff {
    let mut diff = ReleaseDiff {
        before: before.cloned(),
        after: after.cloned(),
        changes: Vec::new(),
    };
    let (Some(before), Some(after)) = (before, after) else {
        return diff;
    };

    if before.version != after.version {
        diff.changes.push(ReleaseField::Version);
    }
    if before.channel != after.channel {
        diff.changes.push(ReleaseField::Channel);
    }
    if before.git_tag != after.git_tag {
        diff.changes.push(ReleaseField::GitTag);
    }
    if before.lock_digest != after.lock_digest {
        diff.changes.push(ReleaseField::LockDigest);
    }
    if before.min_launcher_version != after.min_launcher_version {
        diff.changes.push(ReleaseField::MinLauncherVersion);
    }
    diff
}

fn release_field_value(release: &ReleaseMetadata, field: ReleaseField) -> String {
    match field {
        ReleaseField::Version => release.version.to_string(),
        ReleaseField::Channel => release.channel.to_string(),
        ReleaseField::GitTag => release
            .git_tag
            .clone()
            .unwrap_or_else(|| "unset".to_owned()),
        ReleaseField::LockDigest => release
            .lock_digest
            .as_ref()
            .map_or_else(|| "unset".to_owned(), |digest| digest.to_string()),
        ReleaseField::MinLauncherVersion => release
            .min_launcher_version
            .as_ref()
            .map_or_else(|| "unset".to_owned(), |version| version.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{artifact, lock_with, sha};
    use pack_core::{ReleaseChannel, ReleaseMetadata};
    use semver::Version;

    fn base() -> PackLock {
        lock_with(vec![
            artifact("alpha", "mods/alpha.jar", &sha(1)),
            artifact("beta", "mods/beta.jar", &sha(2)),
        ])
    }

    #[test]
    fn empty_diff_for_identical_locks() {
        let lock = base();
        let diff = diff_locks(&lock, &lock);
        assert!(diff.is_empty());
        assert!(diff.render_changelog().is_empty());
    }

    #[test]
    fn artifact_add_remove_update_and_source_change_are_reported() {
        let before = base();
        let mut after = base();
        after.artifacts.remove(0); // alpha removed
        let mut beta = artifact("beta", "mods/beta.jar", &sha(9));
        beta.source = pack_core::ArtifactSource::Direct {
            url: "https://cdn.example.org/beta.jar".to_owned(),
        };
        beta.size = 500;
        after.artifacts[0] = beta;
        after
            .artifacts
            .push(artifact("gamma", "mods/gamma.jar", &sha(3)));
        after
            .artifacts
            .sort_by(|left, right| left.id.cmp(&right.id));

        let diff = diff_locks(&before, &after);
        assert_eq!(diff.artifacts.added.len(), 1);
        assert_eq!(diff.artifacts.added[0].id.as_str(), "gamma");
        assert_eq!(diff.artifacts.removed.len(), 1);
        assert_eq!(diff.artifacts.removed[0].id.as_str(), "alpha");
        assert_eq!(diff.artifacts.updated.len(), 1);
        let update = &diff.artifacts.updated[0];
        assert_eq!(update.id.as_str(), "beta");
        assert_eq!(
            update.changes,
            [
                ArtifactField::Size,
                ArtifactField::Hashes,
                ArtifactField::Source
            ]
        );
        let lines = diff.render_changelog();
        assert!(lines.iter().any(|line| line.contains("source")));
    }

    #[test]
    fn runtime_and_pack_changes_are_ordered() {
        let before = base();
        let mut after = base();
        after.pack.version = Version::new(2, 0, 0);
        after.runtime.game = pack_core::GameRef::minecraft("1.21.2");
        after.runtime.loader = Some(pack_core::LoaderRef::new(
            pack_core::LoaderType::Quilt,
            "0.24.0",
        ));
        after.runtime.java = Some(JavaRequirement::exact(22));

        let diff = diff_locks(&before, &after);
        assert_eq!(diff.pack.len(), 1);
        assert_eq!(diff.pack[0].field, PackField::Version);
        let fields: Vec<_> = diff.runtime.iter().map(|change| change.field).collect();
        assert_eq!(
            fields,
            [RuntimeField::Game, RuntimeField::Loader, RuntimeField::Java]
        );
        assert_eq!(diff.runtime[2].before, "21");
        assert_eq!(diff.runtime[2].after, "22");
    }

    #[test]
    fn override_add_remove_and_update_are_reported() {
        let mut before = base();
        before.overrides.common.push(pack_core::OverrideEntry {
            path: "config/a.json".to_owned(),
            size: 10,
            hashes: pack_core::ArtifactHashes::from_sha256(sha(4)),
        });
        before.overrides.client.push(pack_core::OverrideEntry {
            path: "options.txt".to_owned(),
            size: 20,
            hashes: pack_core::ArtifactHashes::from_sha256(sha(5)),
        });

        let mut after = base();
        after.overrides.server.push(pack_core::OverrideEntry {
            path: "server.properties".to_owned(),
            size: 30,
            hashes: pack_core::ArtifactHashes::from_sha256(sha(6)),
        });
        after.overrides.client.push(pack_core::OverrideEntry {
            path: "options.txt".to_owned(),
            size: 21,
            hashes: pack_core::ArtifactHashes::from_sha256(sha(7)),
        });

        let diff = diff_locks(&before, &after);
        assert_eq!(diff.overrides.added.len(), 1);
        assert_eq!(diff.overrides.added[0].scope, OverrideScope::Server);
        assert_eq!(diff.overrides.removed.len(), 1);
        assert_eq!(diff.overrides.removed[0].scope, OverrideScope::Common);
        assert_eq!(diff.overrides.updated.len(), 1);
        assert_eq!(
            diff.overrides.updated[0].changes,
            [OverrideField::Size, OverrideField::Hashes]
        );
        let lines = diff.render_changelog();
        assert!(lines.iter().any(|line| line.contains("options.txt")));
    }

    #[test]
    fn release_changes_include_channel_and_digest() {
        let mut before = base();
        before.release = Some(ReleaseMetadata::draft(
            Version::new(1, 0, 0),
            ReleaseChannel::Stable,
        ));
        let mut after = before.clone();
        let release = after.release.as_mut().expect("release");
        release.channel = ReleaseChannel::Beta;
        release.git_tag = Some("v1.0.0".to_owned());
        release.lock_digest = Some("a".repeat(64).parse().expect("digest"));

        let diff = diff_locks(&before, &after);
        assert_eq!(
            diff.release.changes,
            [
                ReleaseField::Channel,
                ReleaseField::GitTag,
                ReleaseField::LockDigest
            ]
        );
        let lines = diff.render_changelog();
        assert!(lines.iter().any(|line| line.contains("release channel")));
    }

    #[test]
    fn release_added_and_removed_are_not_field_changes() {
        let before = base();
        let mut after = base();
        after.release = Some(ReleaseMetadata::draft(
            Version::new(1, 0, 0),
            ReleaseChannel::Stable,
        ));
        let diff = diff_locks(&before, &after);
        assert!(diff.release.changes.is_empty());
        assert!(diff.release.before.is_none());
        assert!(diff.release.after.is_some());
        assert!(!diff.release.is_empty());
    }

    #[test]
    fn output_is_deterministic_when_inputs_are_shuffled() {
        let mut before = base();
        before.artifacts.reverse();
        let mut after = base();
        after
            .artifacts
            .push(artifact("gamma", "mods/gamma.jar", &sha(3)));
        after.artifacts.reverse();

        let first = diff_locks(&before, &after);
        before.artifacts.reverse();
        after.artifacts.reverse();
        let second = diff_locks(&before, &after);
        assert_eq!(first, second);
        assert_eq!(first.render_changelog(), second.render_changelog());
    }
}
