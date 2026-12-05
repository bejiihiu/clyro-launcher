//! Portable instance export.
//!
//! Two modes share one archive shape:
//!
//! - `SelfContained` ships the manifest and every selected user file, so it can
//!   be imported on a machine that has nothing but the launcher.
//! - `Portable` ships the manifest, small/user files and a hash + content-address
//!   reference for every omitted jar. The receiver can restore the jars through
//!   the storage/download layer. The omitted list is also a loss report, so
//!   nothing disappears silently.
//!
//! Neither mode records the source machine's storage paths. The embedded
//! instance manifest is copied with a relative game directory and a managed
//! runtime; an absolute custom Java path is replaced and reported.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use launcher_core::InstanceManifest;
use launcher_utils::paths::validate_relative_path;
use launcher_utils::{ContentHash, HashAlgorithm, parse_timestamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::debug;

use crate::archive::{
    ArchiveFile, BackupObserver, BackupPhase, ZipBuilder, copy_hashing, read_json_entry,
};
use crate::error::{BackupError, Result};
use crate::scope::{BackupScope, ScopeRules, SkipReason, select_files};

/// Member holding the export manifest.
pub const EXPORT_MANIFEST_FILE: &str = "instance-export.json";

/// Export manifest schema.
pub const EXPORT_SCHEMA_VERSION: u32 = 1;

/// Largest accepted export manifest.
pub const MAX_EXPORT_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;

/// Whether the archive carries the big jars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportMode {
    /// Everything the scope selects is in the archive.
    SelfContained,
    /// User files and the manifest are in the archive; jars are referenced by hash.
    Portable,
}

/// How an omitted artifact can be classified by the receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    /// `mods/*.jar`.
    Mod,
    /// `resourcepacks/*`.
    ResourcePack,
    /// `shaderpacks/*`.
    ShaderPack,
    /// `datapacks/*`.
    Datapack,
    /// Any other jar.
    Other,
}

/// Why a file is not inside the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LossReason {
    /// A jar omitted by `Portable`; its hash is in `artifacts`.
    NotIncludedInPortable,
    /// A hard exclude (logs, caches, session files, ...).
    ExcludedByPolicy,
    /// Not matched by the export scope.
    NotInScope,
    /// A symlink, which the format never ships.
    Symlink,
    /// An absolute host path (custom Java) that was replaced.
    LocalPathReplaced,
}

/// One file left out of the archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportLoss {
    /// Instance-relative path, or a field marker for non-file losses.
    pub path: String,
    /// Size when known.
    pub size: u64,
    /// SHA-256 when the bytes were readable, even though they were not shipped.
    pub sha256: Option<String>,
    /// Why it is not there.
    pub reason: LossReason,
}

/// A jar that `Portable` references instead of shipping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportArtifact {
    /// Instance-relative path.
    pub path: String,
    /// Uncompressed size.
    pub size: u64,
    /// Lowercase SHA-256.
    pub sha256: String,
    /// What kind of artifact it is.
    pub kind: ArtifactKind,
    /// Resolver hint: `sha256:<digest>`, resolvable through the content-addressed store.
    pub source: String,
}

impl ExportArtifact {
    fn validate(&self) -> Result<()> {
        validate_relative_path(Path::new(&self.path)).map_err(|error| {
            BackupError::UnsafeEntry {
                entry: self.path.clone(),
                reason: error.to_string(),
            }
        })?;
        ContentHash::new(HashAlgorithm::Sha256, &self.sha256).map_err(|error| {
            BackupError::InvalidExport {
                reason: format!("artifact `{}` has an invalid sha256: {error}", self.path),
            }
        })?;
        if self.source != format!("sha256:{}", self.sha256) {
            return Err(BackupError::InvalidExport {
                reason: format!("artifact `{}` source does not match its hash", self.path),
            });
        }
        Ok(())
    }
}

/// The document stored as `instance-export.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceExport {
    /// Schema version.
    pub schema_version: u32,
    /// Export mode.
    pub mode: ExportMode,
    /// RFC 3339 creation time.
    pub created_at: String,
    /// Launcher version string.
    pub launcher_version: String,
    /// Portable instance manifest (no host storage paths).
    pub instance: InstanceManifest,
    /// Included payload files, sorted by path.
    pub files: Vec<ArchiveFile>,
    /// Omitted artifacts with their content-address references.
    pub artifacts: Vec<ExportArtifact>,
    /// Explicit list of everything not included.
    pub loss: Vec<ExportLoss>,
    /// Sum of included file sizes.
    pub total_bytes: u64,
}

impl InstanceExport {
    /// Validate the manifest, file list and artifact references.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != EXPORT_SCHEMA_VERSION {
            return Err(BackupError::UnsupportedSchema {
                found: self.schema_version,
                supported: EXPORT_SCHEMA_VERSION,
            });
        }
        parse_timestamp(&self.created_at).map_err(|error| BackupError::InvalidExport {
            reason: format!("createdAt is not RFC 3339: {error}"),
        })?;
        if self.launcher_version.trim().is_empty() {
            return Err(BackupError::InvalidExport {
                reason: "launcher version is empty".to_owned(),
            });
        }
        self.instance.validate()?;

        let mut seen = BTreeSet::new();
        let mut total = 0u64;
        let mut previous: Option<&str> = None;
        for file in &self.files {
            file.validate()?;
            if let Some(previous) = previous
                && previous > file.path.as_str()
            {
                return Err(BackupError::InvalidExport {
                    reason: "export files are not sorted by path".to_owned(),
                });
            }
            previous = Some(&file.path);
            if !seen.insert(file.path.as_str()) {
                return Err(BackupError::InvalidExport {
                    reason: format!("export lists `{}` twice", file.path),
                });
            }
            total = total.saturating_add(file.size);
        }
        if total != self.total_bytes {
            return Err(BackupError::InvalidExport {
                reason: format!(
                    "totalBytes is {}, the file list sums to {total}",
                    self.total_bytes
                ),
            });
        }

        let mut artifacts = BTreeSet::new();
        for artifact in &self.artifacts {
            artifact.validate()?;
            if !artifacts.insert(artifact.path.as_str()) {
                return Err(BackupError::InvalidExport {
                    reason: format!("artifact `{}` is listed twice", artifact.path),
                });
            }
        }
        if matches!(self.mode, ExportMode::SelfContained) && !self.artifacts.is_empty() {
            return Err(BackupError::InvalidExport {
                reason: "a self-contained export cannot have omitted artifacts".to_owned(),
            });
        }
        Ok(())
    }
}

/// Input for one export.
pub struct ExportRequest<'a> {
    /// Final archive path.
    pub destination: &'a Path,
    /// Instance root.
    pub instance_root: &'a Path,
    /// Instance manifest.
    pub instance: &'a InstanceManifest,
    /// Export mode.
    pub mode: ExportMode,
    /// RFC 3339 creation time.
    pub created_at: String,
    /// Launcher version string.
    pub launcher_version: String,
    /// Replace an existing destination.
    pub overwrite: bool,
}

/// Result of an export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportReport {
    /// Archive path.
    pub path: PathBuf,
    /// Embedded export document.
    pub manifest: InstanceExport,
}

/// Export an instance as a ZIP with `instance-export.json`.
pub fn export_instance(
    request: ExportRequest<'_>,
    observer: &dyn BackupObserver,
) -> Result<ExportReport> {
    request.instance.validate()?;
    let rules = ScopeRules::new(&BackupScope::Full, &request.instance.paths.game_directory)?;
    let selection = select_files(request.instance_root, &rules)?;

    let mut changed_runtime = false;
    let portable_instance = portable_manifest(request.instance, &mut changed_runtime);
    portable_instance.validate()?;

    let mut payload_total = 0u64;
    for file in &selection.files {
        if file.relative == "instance.json" {
            continue;
        }
        if matches!(request.mode, ExportMode::Portable)
            && is_artifact_path(&file.relative, &portable_instance.paths.game_directory)
        {
            continue;
        }
        payload_total = payload_total.saturating_add(file.size);
    }
    let manifest_bytes = portable_instance.to_json_vec()?;
    payload_total = payload_total.saturating_add(manifest_bytes.len() as u64);

    let mut builder = ZipBuilder::new(request.destination, request.overwrite, payload_total)?;
    let mut files = Vec::new();
    let mut artifacts = Vec::new();
    let mut loss = Vec::new();

    for file in &selection.files {
        if file.relative == "instance.json" {
            continue;
        }
        if matches!(request.mode, ExportMode::Portable)
            && is_artifact_path(&file.relative, &portable_instance.paths.game_directory)
        {
            let (bytes, sha256) = hash_file(&file.absolute, observer, file.size, &file.relative)?;
            let kind = artifact_kind(&file.relative, &portable_instance.paths.game_directory);
            artifacts.push(ExportArtifact {
                path: file.relative.clone(),
                size: bytes,
                sha256: sha256.clone(),
                kind,
                source: format!("sha256:{sha256}"),
            });
            loss.push(ExportLoss {
                path: file.relative.clone(),
                size: bytes,
                sha256: Some(sha256),
                reason: LossReason::NotIncludedInPortable,
            });
        } else {
            files.push(builder.add_file(file, observer, BackupPhase::Writing)?);
        }
    }

    let manifest_sha = sha256_bytes(&manifest_bytes);
    files.push(ArchiveFile {
        path: "instance.json".to_owned(),
        size: manifest_bytes.len() as u64,
        sha256: manifest_sha,
    });
    builder.add_bytes("instance.json", &manifest_bytes)?;

    for skipped in &selection.skipped {
        loss.push(ExportLoss {
            path: skipped.path.clone(),
            size: 0,
            sha256: None,
            reason: match skipped.reason {
                SkipReason::Excluded => LossReason::ExcludedByPolicy,
                SkipReason::NotInScope => LossReason::NotInScope,
                SkipReason::Symlink => LossReason::Symlink,
                SkipReason::SpecialFile | SkipReason::NonUnicode => LossReason::ExcludedByPolicy,
            },
        });
    }
    if changed_runtime {
        loss.push(ExportLoss {
            path: "runtime.customPath".to_owned(),
            size: 0,
            sha256: None,
            reason: LossReason::LocalPathReplaced,
        });
    }

    files.sort_by(|left, right| left.path.cmp(&right.path));
    artifacts.sort_by(|left, right| left.path.cmp(&right.path));
    loss.sort_by(|left, right| left.path.cmp(&right.path));
    let total_bytes = files.iter().map(|file| file.size).sum();
    let export = InstanceExport {
        schema_version: EXPORT_SCHEMA_VERSION,
        mode: request.mode,
        created_at: request.created_at,
        launcher_version: request.launcher_version,
        instance: portable_instance,
        files,
        artifacts,
        loss,
        total_bytes,
    };
    export.validate()?;
    builder.add_bytes(EXPORT_MANIFEST_FILE, &serde_json::to_vec_pretty(&export)?)?;
    builder.finish()?;

    debug!(
        destination = %request.destination.display(),
        mode = ?request.mode,
        files = export.files.len(),
        artifacts = export.artifacts.len(),
        loss = export.loss.len(),
        "exported instance"
    );
    Ok(ExportReport {
        path: request.destination.to_path_buf(),
        manifest: export,
    })
}

/// Read and validate `instance-export.json`.
pub fn read_export_manifest(path: &Path) -> Result<InstanceExport> {
    let export: InstanceExport =
        read_json_entry(path, EXPORT_MANIFEST_FILE, MAX_EXPORT_MANIFEST_BYTES)?;
    export.validate()?;
    Ok(export)
}

fn portable_manifest(manifest: &InstanceManifest, changed: &mut bool) -> InstanceManifest {
    let mut portable = manifest.clone();
    if portable.runtime.strategy == launcher_core::RuntimeStrategy::Custom {
        portable.runtime.strategy = launcher_core::RuntimeStrategy::Managed;
        portable.runtime.custom_path = None;
        *changed = true;
    }
    portable
}

fn is_artifact_path(path: &str, game_dir: &str) -> bool {
    let lowered = path.to_ascii_lowercase();
    let prefix = format!("{}/", game_dir.trim_matches('/').to_ascii_lowercase());
    let inside = lowered.strip_prefix(&prefix).unwrap_or(&lowered);
    let first = inside.split('/').next().unwrap_or(inside);
    matches!(
        first,
        "mods" | "resourcepacks" | "shaderpacks" | "datapacks"
    ) || lowered.ends_with(".jar")
}

fn artifact_kind(path: &str, game_dir: &str) -> ArtifactKind {
    let lowered = path.to_ascii_lowercase();
    let prefix = format!("{}/", game_dir.trim_matches('/').to_ascii_lowercase());
    let inside = lowered.strip_prefix(&prefix).unwrap_or(&lowered);
    match inside.split('/').next().unwrap_or(inside) {
        "mods" => ArtifactKind::Mod,
        "resourcepacks" => ArtifactKind::ResourcePack,
        "shaderpacks" => ArtifactKind::ShaderPack,
        "datapacks" => ArtifactKind::Datapack,
        _ => ArtifactKind::Other,
    }
}

fn hash_file(
    path: &Path,
    observer: &dyn BackupObserver,
    size: u64,
    label: &str,
) -> Result<(u64, String)> {
    let mut file = std::fs::File::open(path).map_err(|error| BackupError::io(path, error))?;
    let mut sink = std::io::sink();
    copy_hashing(
        &mut file,
        &mut sink,
        observer,
        BackupPhase::Writing,
        0,
        size,
        label,
    )
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_core::{GameSpec, InstanceId, LoaderId, LoaderSpec, MemorySpec, RuntimeSpec};
    use launcher_utils::Timestamp;

    fn instance() -> InstanceManifest {
        let mut manifest = InstanceManifest::new(
            InstanceId::parse("survival").expect("id"),
            "Survival".to_owned(),
            GameSpec::release("1.21.1"),
            LoaderSpec::with_version(LoaderId::Fabric, "0.16.9"),
            RuntimeSpec::managed(21),
            MemorySpec::default(),
        );
        manifest.created_at = Timestamp::from_unix(1_700_000_000);
        manifest
    }

    #[test]
    fn validation_rejects_bad_artifact_sources() {
        let mut export = InstanceExport {
            schema_version: EXPORT_SCHEMA_VERSION,
            mode: ExportMode::Portable,
            created_at: "2026-12-04T00:00:00Z".to_owned(),
            launcher_version: "test".to_owned(),
            instance: instance(),
            files: Vec::new(),
            artifacts: vec![ExportArtifact {
                path: "game/mods/a.jar".to_owned(),
                size: 1,
                sha256: "0".repeat(64),
                kind: ArtifactKind::Mod,
                source: "sha256:wrong".to_owned(),
            }],
            loss: Vec::new(),
            total_bytes: 0,
        };
        assert!(export.validate().is_err());
        export.artifacts[0].source = format!("sha256:{}", "0".repeat(64));
        assert!(export.validate().is_ok());
    }

    #[test]
    fn self_contained_cannot_have_artifact_references() {
        let export = InstanceExport {
            schema_version: EXPORT_SCHEMA_VERSION,
            mode: ExportMode::SelfContained,
            created_at: "2026-12-04T00:00:00Z".to_owned(),
            launcher_version: "test".to_owned(),
            instance: instance(),
            files: Vec::new(),
            artifacts: vec![ExportArtifact {
                path: "game/mods/a.jar".to_owned(),
                size: 1,
                sha256: "0".repeat(64),
                kind: ArtifactKind::Mod,
                source: format!("sha256:{}", "0".repeat(64)),
            }],
            loss: Vec::new(),
            total_bytes: 0,
        };
        assert!(export.validate().is_err());
    }

    #[test]
    fn artifact_paths_are_classified_under_the_game_dir() {
        assert!(is_artifact_path("game/mods/a.jar", "game"));
        assert!(is_artifact_path("game/resourcepacks/p.zip", "game"));
        assert!(!is_artifact_path("game/config/a.toml", "game"));
        assert!(!is_artifact_path("game/saves/world/level.dat", "game"));
        assert_eq!(
            artifact_kind("game/shaderpacks/s.zip", "game"),
            ArtifactKind::ShaderPack
        );
    }

    #[test]
    fn portable_manifest_drops_an_absolute_custom_java_path() {
        let mut manifest = instance();
        manifest.runtime = RuntimeSpec {
            strategy: launcher_core::RuntimeStrategy::Custom,
            java_major: 21,
            custom_path: Some("C:\\Program Files\\Java\\bin\\java.exe".to_owned()),
        };
        let mut changed = false;
        let portable = portable_manifest(&manifest, &mut changed);
        assert!(changed);
        assert!(portable.runtime.custom_path.is_none());
        assert_eq!(
            portable.runtime.strategy,
            launcher_core::RuntimeStrategy::Managed
        );
    }
}
