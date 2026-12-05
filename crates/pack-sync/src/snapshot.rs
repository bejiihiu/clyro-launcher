//! Instance snapshots.
//!
//! A snapshot is the comparable form of one side of the sync: the files that
//! exist, their sizes and SHA-256, where they came from, and which lock the
//! release side was built from. The planner only ever looks at snapshots, never
//! at the filesystem, so a plan is reproducible and can be stored for review.
//!
//! The local builder is the security-sensitive half. It never follows symlinks
//! (a link out of the instance is simply skipped), refuses paths that the shared
//! path gate would reject, and stops at explicit count, depth, per-file and
//! total-size bounds instead of walking a hostile tree forever.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use launcher_utils::{HashAlgorithm, hash_file, validate_relative_path};
use pack_core::{Environment, OverrideEntry, PackLock};
use pack_diff::{FileFingerprint, InstanceFile};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::error::SyncError;
use crate::policy::ExclusionRules;

/// Default number of files one snapshot may contain.
pub const DEFAULT_MAX_FILES: usize = 100_000;
/// Default directory depth.
pub const DEFAULT_MAX_DEPTH: usize = 64;
/// Default size of a single file: 8 GiB, the same ceiling the pack model uses.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Default total size of a snapshot: 256 GiB.
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024 * 1024;

/// Where one file came from in a release snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotFileKind {
    /// A resolved artifact from the lock.
    Artifact,
    /// A file shipped in one of the override layers.
    Override,
    /// A file discovered on disk in the instance.
    Local,
}

impl SnapshotFileKind {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Artifact => "artifact",
            Self::Override => "override",
            Self::Local => "local",
        }
    }
}

/// Which override layer a file belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverrideScope {
    /// Applied everywhere.
    Common,
    /// Applied on top of `common` for clients.
    Client,
    /// Applied on top of `common` for servers.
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

    /// Layers that apply to an environment, in apply order.
    pub const fn layers_for(environment: Environment) -> &'static [Self] {
        match environment {
            Environment::Client => &[Self::Common, Self::Client],
            Environment::Server => &[Self::Common, Self::Server],
        }
    }
}

/// One file in a snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotFile {
    /// Instance-relative path with forward slashes.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 when the snapshot was built with hashing enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Provenance of this entry.
    pub kind: SnapshotFileKind,
    /// Resolved source for an artifact, so the executor knows where to fetch it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<pack_core::ArtifactSource>,
    /// Override layer for an override entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_scope: Option<OverrideScope>,
}

impl SnapshotFile {
    /// Size and hash as the planner's comparison type.
    pub fn fingerprint(&self) -> FileFingerprint {
        FileFingerprint::new(self.size, self.sha256.clone())
    }
}

/// One override entry with its layer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotOverride {
    /// Instance-relative path.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Layer it came from.
    pub scope: OverrideScope,
}

/// Everything one side of the sync contains.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceSnapshot {
    /// Files, sorted by path.
    #[serde(default)]
    pub files: Vec<SnapshotFile>,
    /// Override entries that contributed to this snapshot, sorted by path.
    #[serde(default)]
    pub overrides: Vec<SnapshotOverride>,
    /// Canonical digest of the lock this snapshot was built from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_lock_digest: Option<String>,
}

impl InstanceSnapshot {
    /// True when no file was recorded.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Look one path up. The files are sorted, so this is a plain search.
    pub fn file(&self, path: &str) -> Option<&SnapshotFile> {
        self.files
            .binary_search_by(|file| file.path.as_str().cmp(path))
            .ok()
            .map(|index| &self.files[index])
    }

    /// The plain view `pack-diff` expects. Useful for cross-checking the matrix
    /// and for reusing the instance renderer.
    pub fn as_diff_snapshot(&self) -> pack_diff::InstanceSnapshot {
        pack_diff::InstanceSnapshot {
            files: self
                .files
                .iter()
                .map(|file| InstanceFile {
                    path: file.path.clone(),
                    size: file.size,
                    sha256: file.sha256.clone(),
                })
                .collect(),
        }
    }

    /// Build the side described by a release lock.
    ///
    /// Artifacts are filtered by the environment; override layers are folded in
    /// order (`common`, then the environment-specific one) and win against an
    /// artifact with the same path. The canonical lock digest is recorded so a
    /// later install can prove which base a plan was made from.
    pub fn from_lock(lock: &PackLock, environment: Environment) -> Result<Self, SyncError> {
        let mut files: BTreeMap<String, SnapshotFile> = BTreeMap::new();
        for artifact in lock.artifacts_for(environment) {
            let path = checked_path(&artifact.target)?;
            let file = SnapshotFile {
                path: path.clone(),
                size: artifact.size,
                sha256: artifact.hashes.sha256.clone(),
                kind: SnapshotFileKind::Artifact,
                source: Some(artifact.source.clone()),
                override_scope: None,
            };
            if files.insert(path.clone(), file).is_some() {
                return Err(SyncError::DuplicatePath { path });
            }
        }

        let mut overrides: BTreeMap<String, SnapshotOverride> = BTreeMap::new();
        for scope in OverrideScope::layers_for(environment) {
            let entries = override_layer(lock, *scope);
            for entry in entries {
                let path = checked_path(&entry.path)?;
                let file = SnapshotFile {
                    path: path.clone(),
                    size: entry.size,
                    sha256: entry.hashes.sha256.clone(),
                    kind: SnapshotFileKind::Override,
                    source: None,
                    override_scope: Some(*scope),
                };
                // an override replaces an artifact target with the same path
                files.insert(path.clone(), file);
                overrides.insert(
                    path.clone(),
                    SnapshotOverride {
                        path,
                        size: entry.size,
                        sha256: entry.hashes.sha256.clone(),
                        scope: *scope,
                    },
                );
            }
        }

        let digest = match lock
            .release
            .as_ref()
            .and_then(|release| release.lock_digest.as_ref())
        {
            Some(digest) => digest.prefixed(),
            None => pack_lock::digest::compute(lock)
                .map_err(|error| SyncError::LockDigest {
                    message: error.to_string(),
                })?
                .prefixed(),
        };

        Ok(Self {
            files: files.into_values().collect(),
            overrides: overrides.into_values().collect(),
            base_lock_digest: Some(digest),
        })
    }

    /// Scan an instance directory with the default bounds.
    pub fn from_directory(root: impl AsRef<Path>) -> Result<Self, SyncError> {
        Ok(Self::scan_directory(root, &SnapshotOptions::default())?.snapshot)
    }

    /// Scan an instance directory with explicit bounds and exclusions.
    pub fn scan_directory(
        root: impl AsRef<Path>,
        options: &SnapshotOptions,
    ) -> Result<SnapshotBuild, SyncError> {
        let root = root.as_ref();
        if !root.is_dir() {
            return Err(SyncError::Io {
                path: root.to_path_buf(),
                source: std::io::Error::from(std::io::ErrorKind::NotFound),
            });
        }
        let exclusions = options.exclusions.compile()?;
        let mut files = Vec::new();
        let mut total_bytes = 0u64;
        let mut stats = SnapshotStats::default();

        let walker = WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 || !entry.file_type().is_dir() {
                    return true;
                }
                match relative_key(root, entry.path()) {
                    Some(key) => !exclusions.is_excluded(&key),
                    None => false,
                }
            });

        for entry in walker {
            let entry = entry.map_err(|error| SyncError::Walk {
                path: error
                    .path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| root.display().to_string()),
                message: error.to_string(),
            })?;
            if entry.depth() > options.limits.max_depth {
                return Err(SyncError::MaxDepthReached {
                    limit: options.limits.max_depth,
                });
            }
            if entry.depth() == 0 {
                continue;
            }
            let file_type = entry.file_type();
            if file_type.is_symlink() {
                // never follow, never hash: a link outside the instance is just
                // not part of the snapshot
                stats.skipped_symlinks += 1;
                continue;
            }
            if !file_type.is_file() {
                if !file_type.is_dir() {
                    stats.skipped_other += 1;
                }
                continue;
            }

            let Some(key) = relative_key(root, entry.path()) else {
                return Err(SyncError::NonUnicodePath {
                    path: entry.path().display().to_string(),
                });
            };
            if exclusions.is_excluded(&key) {
                stats.skipped_excluded += 1;
                continue;
            }
            let path = checked_path(&key)?;

            let metadata = entry.metadata().map_err(|error| SyncError::Walk {
                path: path.clone(),
                message: error.to_string(),
            })?;
            let size = metadata.len();
            if size > options.limits.max_file_bytes {
                return Err(SyncError::FileTooLarge {
                    path,
                    size,
                    limit: options.limits.max_file_bytes,
                });
            }
            total_bytes = total_bytes.saturating_add(size);
            if total_bytes > options.limits.max_total_bytes {
                return Err(SyncError::TotalTooLarge {
                    limit: options.limits.max_total_bytes,
                });
            }
            if files.len() >= options.limits.max_files {
                return Err(SyncError::TooManyFiles {
                    limit: options.limits.max_files,
                });
            }

            let sha256 = if options.hash {
                Some(hash_file(HashAlgorithm::Sha256, entry.path())?)
            } else {
                None
            };
            files.push(SnapshotFile {
                path,
                size,
                sha256,
                kind: SnapshotFileKind::Local,
                source: None,
                override_scope: None,
            });
        }

        files.sort_by(|left, right| left.path.cmp(&right.path));
        stats.files = files.len();
        stats.bytes = total_bytes;
        Ok(SnapshotBuild {
            snapshot: Self {
                files,
                overrides: Vec::new(),
                base_lock_digest: None,
            },
            stats,
        })
    }

    /// Reject a snapshot with duplicate or unsafe paths.
    pub fn validate(&self) -> Result<(), SyncError> {
        let mut seen = std::collections::BTreeSet::new();
        for file in &self.files {
            checked_path(&file.path)?;
            if !seen.insert(file.path.as_str()) {
                return Err(SyncError::DuplicatePath {
                    path: file.path.clone(),
                });
            }
        }
        Ok(())
    }
}

fn override_layer(lock: &PackLock, scope: OverrideScope) -> &[OverrideEntry] {
    match scope {
        OverrideScope::Common => &lock.overrides.common,
        OverrideScope::Client => &lock.overrides.client,
        OverrideScope::Server => &lock.overrides.server,
    }
}

/// Bounds applied while walking a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotLimits {
    /// Maximum number of files.
    pub max_files: usize,
    /// Maximum directory depth.
    pub max_depth: usize,
    /// Maximum size of one file.
    pub max_file_bytes: u64,
    /// Maximum total size.
    pub max_total_bytes: u64,
}

impl Default for SnapshotLimits {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_FILES,
            max_depth: DEFAULT_MAX_DEPTH,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

/// Options for a local snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotOptions {
    /// Walk bounds.
    pub limits: SnapshotLimits,
    /// Paths to leave out. Logs, crash reports and temp files are excluded by
    /// default.
    pub exclusions: ExclusionRules,
    /// Hash every file. Turning this off is only useful for quick size-only
    /// comparisons; a plan built without hashes cannot detect equal-size edits.
    pub hash: bool,
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        Self {
            limits: SnapshotLimits::default(),
            exclusions: ExclusionRules::default(),
            hash: true,
        }
    }
}

impl SnapshotOptions {
    /// Defaults with hashing on.
    pub fn hashed() -> Self {
        Self::default()
    }
}

/// Result of a directory scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotBuild {
    /// The snapshot itself.
    pub snapshot: InstanceSnapshot,
    /// What the walk saw and skipped.
    pub stats: SnapshotStats,
}

/// Counters from a directory scan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotStats {
    /// Files recorded.
    pub files: usize,
    /// Total bytes recorded.
    pub bytes: u64,
    /// Symlinks skipped.
    pub skipped_symlinks: usize,
    /// Files skipped by the exclusion list.
    pub skipped_excluded: usize,
    /// Entries that are neither files, directories nor symlinks.
    pub skipped_other: usize,
}

/// Convert a platform path below `root` into a forward-slash relative key.
fn relative_key(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => parts.push(name.to_str()?.to_owned()),
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Run a path through the shared gate and keep the canonical text form.
fn checked_path(path: &str) -> Result<String, SyncError> {
    let normalized = path.replace('\\', "/");
    validate_relative_path(Path::new(&normalized)).map_err(|error| SyncError::InvalidPath {
        path: normalized.clone(),
        reason: error.to_string(),
    })?;
    Ok(normalized)
}

/// Snapshot a directory with hashing and the default exclusions.
pub fn snapshot_directory(root: impl AsRef<Path>) -> Result<InstanceSnapshot, SyncError> {
    InstanceSnapshot::from_directory(root)
}

/// Convenience alias used by callers that only want the file map.
pub fn fingerprint_map(snapshot: &InstanceSnapshot) -> BTreeMap<String, FileFingerprint> {
    snapshot
        .files
        .iter()
        .map(|file| (file.path.clone(), file.fingerprint()))
        .collect()
}

/// Root path plus relative path, with the shared safety gate applied first.
pub fn snapshot_path(root: impl AsRef<Path>, relative: &str) -> Result<PathBuf, SyncError> {
    launcher_utils::safe_join(root, relative).map_err(SyncError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pack_core::{Artifact, ArtifactHashes, ArtifactId, ArtifactKind, PackId, Side};
    use std::fs;

    fn touch(root: &Path, path: &str, bytes: &[u8]) {
        let full = root.join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(full, bytes).expect("write");
    }

    fn artifact(id: &str, target: &str, side: Side) -> Artifact {
        Artifact {
            id: ArtifactId::new(id).expect("id"),
            kind: ArtifactKind::Mod,
            target: target.to_owned(),
            side,
            required: true,
            size: 3,
            hashes: ArtifactHashes::from_sha256("a".repeat(64)),
            source: pack_core::ArtifactSource::Direct {
                url: "https://example.org/a.jar".to_owned(),
            },
            metadata: None,
        }
    }

    fn lock() -> PackLock {
        PackLock {
            schema_version: 1,
            stage: pack_core::LockStage::Final,
            pack: pack_core::LockedPack {
                id: PackId::new("com.example.pack").expect("id"),
                version: semver::Version::new(1, 0, 0),
            },
            runtime: pack_core::LockedRuntime {
                game: pack_core::GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts: vec![
                artifact("client", "mods/client.jar", Side::Client),
                artifact("server", "mods/server.jar", Side::Server),
            ],
            overrides: pack_core::OverrideSet {
                common: vec![OverrideEntry {
                    path: "config/common.toml".to_owned(),
                    size: 4,
                    hashes: ArtifactHashes::from_sha256("b".repeat(64)),
                }],
                client: vec![OverrideEntry {
                    path: "options.txt".to_owned(),
                    size: 5,
                    hashes: ArtifactHashes::from_sha256("c".repeat(64)),
                }],
                server: Vec::new(),
            },
            release: None,
        }
    }

    #[test]
    fn directory_snapshot_hashes_sorts_and_ignores_noise() {
        let dir = tempfile::tempdir().expect("tempdir");
        touch(dir.path(), "mods/b.jar", b"bb");
        touch(dir.path(), "mods/a.jar", b"a");
        touch(dir.path(), "config/settings.toml", b"cfg");
        touch(dir.path(), "logs/latest.log", b"noise");
        touch(dir.path(), "crash-reports/crash.txt", b"noise");
        touch(dir.path(), "mods/leftover.tmp", b"noise");

        let options = SnapshotOptions {
            hash: true,
            ..SnapshotOptions::default()
        };
        let build = InstanceSnapshot::scan_directory(dir.path(), &options).expect("scan");
        let paths: Vec<&str> = build
            .snapshot
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(paths, ["config/settings.toml", "mods/a.jar", "mods/b.jar"]);
        assert_eq!(build.snapshot.files[1].size, 1);
        assert_eq!(
            build.snapshot.files[1].sha256.as_deref().map(str::len),
            Some(64)
        );
        assert_eq!(build.stats.skipped_excluded, 1);
        assert_eq!(build.stats.files, 3);
        assert_eq!(build.snapshot.base_lock_digest, None);
    }

    #[test]
    fn per_file_size_limit_is_enforced() {
        let dir = tempfile::tempdir().expect("tempdir");
        touch(dir.path(), "mods/big.jar", &[0u8; 32]);
        let options = SnapshotOptions {
            limits: SnapshotLimits {
                max_file_bytes: 16,
                ..SnapshotLimits::default()
            },
            hash: true,
            ..SnapshotOptions::default()
        };
        let error = InstanceSnapshot::scan_directory(dir.path(), &options).expect_err("too big");
        assert!(matches!(error, SyncError::FileTooLarge { .. }));
    }

    #[test]
    fn file_count_and_depth_are_bounded() {
        let dir = tempfile::tempdir().expect("tempdir");
        touch(dir.path(), "a", b"a");
        touch(dir.path(), "b", b"b");
        let options = SnapshotOptions {
            limits: SnapshotLimits {
                max_files: 1,
                ..SnapshotLimits::default()
            },
            hash: false,
            ..SnapshotOptions::default()
        };
        let error = InstanceSnapshot::scan_directory(dir.path(), &options).expect_err("count");
        assert!(matches!(error, SyncError::TooManyFiles { limit: 1 }));

        let deep = dir.path().join("one/two/three/four");
        fs::create_dir_all(&deep).expect("deep");
        fs::write(deep.join("f"), b"x").expect("write");
        let options = SnapshotOptions {
            limits: SnapshotLimits {
                max_depth: 2,
                ..SnapshotLimits::default()
            },
            hash: false,
            ..SnapshotOptions::default()
        };
        let error = InstanceSnapshot::scan_directory(dir.path(), &options).expect_err("depth");
        assert!(matches!(error, SyncError::MaxDepthReached { limit: 2 }));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_skipped_not_followed() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().expect("outside");
        fs::write(outside.path().join("secret"), b"secret").expect("secret");
        let dir = tempfile::tempdir().expect("tempdir");
        symlink(
            outside.path().join("secret"),
            dir.path().join("mods/escape.jar"),
        )
        .expect("symlink");
        let options = SnapshotOptions {
            hash: true,
            ..SnapshotOptions::default()
        };
        let build = InstanceSnapshot::scan_directory(dir.path(), &options).expect("scan");
        assert!(build.snapshot.is_empty());
        assert_eq!(build.stats.skipped_symlinks, 1);
    }

    #[test]
    fn lock_snapshot_filters_environment_and_keeps_overrides() {
        let snapshot = InstanceSnapshot::from_lock(&lock(), Environment::Client).expect("snapshot");
        let paths: Vec<&str> = snapshot
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            paths,
            ["config/common.toml", "mods/client.jar", "options.txt"]
        );
        assert_eq!(
            snapshot.file("config/common.toml").expect("file").kind,
            SnapshotFileKind::Override
        );
        assert_eq!(
            snapshot.file("mods/client.jar").expect("file").kind,
            SnapshotFileKind::Artifact
        );
        assert!(
            snapshot
                .base_lock_digest
                .expect("digest")
                .starts_with("sha256:")
        );
        assert_eq!(snapshot.overrides.len(), 2);
        assert_eq!(snapshot.overrides[1].scope, OverrideScope::Client);
    }

    #[test]
    fn duplicate_lock_targets_are_rejected() {
        let mut lock = lock();
        lock.artifacts
            .push(artifact("client-2", "mods/client.jar", Side::Client));
        let error = InstanceSnapshot::from_lock(&lock, Environment::Client).expect_err("duplicate");
        assert!(matches!(error, SyncError::DuplicatePath { .. }));
    }

    #[test]
    fn validation_rejects_parent_traversal() {
        let snapshot = InstanceSnapshot {
            files: vec![SnapshotFile {
                path: "../escape".to_owned(),
                size: 1,
                sha256: None,
                kind: SnapshotFileKind::Local,
                source: None,
                override_scope: None,
            }],
            overrides: Vec::new(),
            base_lock_digest: None,
        };
        assert!(snapshot.validate().is_err());
    }

    #[test]
    fn diff_view_matches_the_file_list() {
        let snapshot = InstanceSnapshot {
            files: vec![SnapshotFile {
                path: "mods/a.jar".to_owned(),
                size: 7,
                sha256: Some("d".repeat(64)),
                kind: SnapshotFileKind::Local,
                source: None,
                override_scope: None,
            }],
            overrides: Vec::new(),
            base_lock_digest: None,
        };
        let view = snapshot.as_diff_snapshot();
        assert_eq!(view.files.len(), 1);
        assert_eq!(view.files[0].path, "mods/a.jar");
        assert_eq!(view.files[0].size, 7);
    }
}
