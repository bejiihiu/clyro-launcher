//! Read-only integrity scanning for one instance.
//!
//! The scanner joins three sources of truth: reference rows in the database,
//! bytes on disk and the caller's expected library/asset/runtime lists. It
//! never downloads, deletes or rewrites anything; the output is a structured
//! report a later repair subsystem can act on.

use std::path::{Path, PathBuf};

use launcher_core::InstanceId;
use launcher_db::{ArtifactRecord, Database, StorageCategory};
use launcher_utils::{ContentHash, HashAlgorithm, safe_join, verify_file};
use serde::{Deserialize, Serialize};

use crate::error::StorageError;
use crate::layout::{runtime_path, runtime_platform};
use crate::manager::LocalStorage;
use crate::references::{ReferenceManager, ReferenceOwner};
use crate::roots::StorageConfig;
use crate::runtimes::find_java_binary;

/// How bad a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Severity {
    /// Informational, nothing to repair.
    Info,
    /// The instance can still run, but something is stale.
    Warning,
    /// A required file is missing or broken.
    Error,
    /// The instance cannot be trusted at all.
    Critical,
}

/// What a repair pass should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepairAction {
    /// Fetch the object again from its source.
    RedownloadObject,
    /// Reinstall the affected library.
    ReinstallLibrary,
    /// Reinstall the affected runtime.
    ReinstallRuntime,
    /// Recreate or refresh artifact references.
    RefreshReferences,
    /// Rebuild the installation/generation state.
    RebuildInstallation,
    /// Fix storage root configuration first.
    FixConfiguration,
    /// Nothing automatic can be done.
    None,
}

/// Stable finding codes for UI filters and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IntegrityCode {
    /// A referenced artifact row has no bytes on disk.
    MissingObject,
    /// A referenced artifact has the wrong size.
    WrongObjectSize,
    /// A referenced artifact has the wrong digest.
    WrongObjectHash,
    /// A reference points at an artifact row that cannot be resolved.
    BrokenReference,
    /// A required library is missing.
    MissingLibrary,
    /// A required library has the wrong size.
    WrongLibrarySize,
    /// A required library has the wrong digest.
    WrongLibraryHash,
    /// A required asset object is missing.
    MissingAsset,
    /// A required asset object has the wrong size.
    WrongAssetSize,
    /// A required asset object has the wrong digest.
    WrongAssetHash,
    /// The runtime row or directory is missing.
    MissingRuntime,
    /// The runtime directory exists but has no `bin/java[.exe]`.
    MissingRuntimeBinary,
    /// The installation generation does not match the manifest.
    StaleGeneration,
    /// No enabled root serves a category the scan needs.
    MissingStorageRoot,
}

impl IntegrityCode {
    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingObject => "missing_object",
            Self::WrongObjectSize => "wrong_object_size",
            Self::WrongObjectHash => "wrong_object_hash",
            Self::BrokenReference => "broken_reference",
            Self::MissingLibrary => "missing_library",
            Self::WrongLibrarySize => "wrong_library_size",
            Self::WrongLibraryHash => "wrong_library_hash",
            Self::MissingAsset => "missing_asset",
            Self::WrongAssetSize => "wrong_asset_size",
            Self::WrongAssetHash => "wrong_asset_hash",
            Self::MissingRuntime => "missing_runtime",
            Self::MissingRuntimeBinary => "missing_runtime_binary",
            Self::StaleGeneration => "stale_generation",
            Self::MissingStorageRoot => "missing_storage_root",
        }
    }
}

/// One problem found by the scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrityFinding {
    /// Machine-readable code.
    pub code: IntegrityCode,
    /// How bad it is.
    pub severity: Severity,
    /// Suggested next step.
    pub action: RepairAction,
    /// File involved, when there is one.
    pub path: Option<PathBuf>,
    /// Human-readable detail.
    pub detail: String,
}

/// A file the caller expects the instance to have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedArtifact {
    /// Human label (maven coordinate, asset path, ...).
    pub label: String,
    /// Category root the relative path is joined onto.
    pub category: StorageCategory,
    /// Path relative to the category root.
    pub relative: PathBuf,
    /// Expected size.
    pub size: Option<u64>,
    /// Expected digest.
    pub hash: Option<ContentHash>,
}

impl ExpectedArtifact {
    /// Build an expectation without integrity metadata.
    pub fn new(
        label: impl Into<String>,
        category: StorageCategory,
        relative: impl Into<PathBuf>,
    ) -> Self {
        Self {
            label: label.into(),
            category,
            relative: relative.into(),
            size: None,
            hash: None,
        }
    }

    /// Attach an expected size.
    pub fn with_size(mut self, size: u64) -> Self {
        self.size = Some(size);
        self
    }

    /// Attach an expected digest.
    pub fn with_hash(mut self, hash: ContentHash) -> Self {
        self.hash = Some(hash);
        self
    }
}

/// Runtime the caller expects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeExpectation {
    /// Registered runtime id, when the instance remembers one.
    pub runtime_id: Option<String>,
    /// OS directory component.
    pub os: String,
    /// Architecture directory component.
    pub arch: String,
    /// Java major version.
    pub major: u32,
    /// Whether `bin/java[.exe]` must exist.
    pub require_binary: bool,
}

/// Installation generation the manifest claims versus the recorded one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationCheck {
    /// Generation recorded in the installation state.
    pub expected: u64,
    /// Generation the manifest currently reports.
    pub actual: u64,
}

/// Everything the scan needs beyond the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrityRequest {
    /// Instance to scan.
    pub instance: InstanceId,
    /// Whether to re-hash every object/library/asset.
    pub verify_hashes: bool,
    /// Generation consistency check.
    pub generation: Option<GenerationCheck>,
    /// Libraries that should exist.
    pub libraries: Vec<ExpectedArtifact>,
    /// Asset objects that should exist.
    pub assets: Vec<ExpectedArtifact>,
    /// Runtime that should exist.
    pub runtime: Option<RuntimeExpectation>,
}

impl IntegrityRequest {
    /// Request with hash verification enabled and no extra expectations.
    pub fn new(instance: InstanceId) -> Self {
        Self {
            instance,
            verify_hashes: true,
            generation: None,
            libraries: Vec::new(),
            assets: Vec::new(),
            runtime: None,
        }
    }
}

/// How much was inspected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrityCounts {
    /// Reference rows visited.
    pub references: usize,
    /// Artifact rows resolved.
    pub artifacts: usize,
    /// Object files hashed.
    pub objects_verified: usize,
    /// Expected libraries checked.
    pub libraries: usize,
    /// Expected assets checked.
    pub assets: usize,
}

/// The complete dry-run result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrityReport {
    /// Instance that was scanned.
    pub instance: InstanceId,
    /// Findings in discovery order.
    pub findings: Vec<IntegrityFinding>,
    /// What the scan touched.
    pub counts: IntegrityCounts,
}

impl IntegrityReport {
    /// True when no error or critical finding exists.
    pub fn is_healthy(&self) -> bool {
        !self.has_errors()
    }

    /// True when at least one error or critical finding exists.
    pub fn has_errors(&self) -> bool {
        self.findings
            .iter()
            .any(|finding| finding.severity >= Severity::Error)
    }

    /// Worst severity in the report.
    pub fn max_severity(&self) -> Option<Severity> {
        self.findings.iter().map(|finding| finding.severity).max()
    }

    /// Findings at or above `severity`.
    pub fn at_least(&self, severity: Severity) -> Vec<&IntegrityFinding> {
        self.findings
            .iter()
            .filter(|finding| finding.severity >= severity)
            .collect()
    }
}

/// Scanner over one [`LocalStorage`] configuration.
#[derive(Clone)]
pub struct IntegrityScanner {
    storage: LocalStorage,
}

impl IntegrityScanner {
    /// Wrap a storage handle. The scan only reads from it.
    pub fn new(storage: LocalStorage) -> Self {
        Self { storage }
    }

    /// Run the dry-run scan.
    pub async fn scan(&self, request: &IntegrityRequest) -> Result<IntegrityReport, StorageError> {
        let config = self.storage.config();
        let database = self.storage.database().clone();
        let mut report = IntegrityReport {
            instance: request.instance.clone(),
            findings: Vec::new(),
            counts: IntegrityCounts::default(),
        };

        self.scan_references(&database, &config, request, &mut report)
            .await?;
        self.scan_expected(
            &config,
            &request.libraries,
            CategoryKind::Library,
            request.verify_hashes,
            &mut report,
        )?;
        self.scan_expected(
            &config,
            &request.assets,
            CategoryKind::Asset,
            request.verify_hashes,
            &mut report,
        )?;
        self.scan_runtime(&database, &config, request, &mut report)
            .await?;
        if let Some(generation) = request.generation
            && generation.expected != generation.actual
        {
            report.findings.push(IntegrityFinding {
                code: IntegrityCode::StaleGeneration,
                severity: Severity::Warning,
                action: RepairAction::RebuildInstallation,
                path: None,
                detail: format!(
                    "installation generation {} does not match manifest generation {}",
                    generation.expected, generation.actual
                ),
            });
        }

        Ok(report)
    }

    async fn scan_references(
        &self,
        database: &Database,
        config: &StorageConfig,
        request: &IntegrityRequest,
        report: &mut IntegrityReport,
    ) -> Result<(), StorageError> {
        let owner = ReferenceOwner::instance(&request.instance);
        let references = ReferenceManager::new(database.clone())
            .list_for_owner(&owner)
            .await?;
        report.counts.references = references.len();

        for reference in references {
            let artifact = database.artifacts().get(&reference.artifact_id).await?;
            let Some(artifact) = artifact else {
                report.findings.push(IntegrityFinding {
                    code: IntegrityCode::BrokenReference,
                    severity: Severity::Error,
                    action: RepairAction::RefreshReferences,
                    path: None,
                    detail: format!(
                        "reference `{}` points at missing artifact `{}`",
                        reference.purpose, reference.artifact_id
                    ),
                });
                continue;
            };
            report.counts.artifacts += 1;

            let path = match artifact_path(config, &artifact) {
                Ok(path) => path,
                Err(reason) => {
                    report.findings.push(IntegrityFinding {
                        code: IntegrityCode::BrokenReference,
                        severity: Severity::Error,
                        action: RepairAction::RefreshReferences,
                        path: None,
                        detail: format!("artifact `{}`: {reason}", artifact.id),
                    });
                    continue;
                }
            };

            let expected_size = u64::try_from(artifact.size).unwrap_or(0);
            let algorithm = match artifact.hash_algorithm.parse::<HashAlgorithm>() {
                Ok(algorithm) => algorithm,
                Err(error) => {
                    report.findings.push(IntegrityFinding {
                        code: IntegrityCode::BrokenReference,
                        severity: Severity::Error,
                        action: RepairAction::RefreshReferences,
                        path: Some(path),
                        detail: format!(
                            "artifact `{}` has an invalid hash algorithm: {error}",
                            artifact.id
                        ),
                    });
                    continue;
                }
            };
            let expected_hash = match ContentHash::new(algorithm, &artifact.hash) {
                Ok(hash) => hash,
                Err(error) => {
                    report.findings.push(IntegrityFinding {
                        code: IntegrityCode::BrokenReference,
                        severity: Severity::Error,
                        action: RepairAction::RefreshReferences,
                        path: Some(path),
                        detail: format!(
                            "artifact `{}` has an invalid digest: {error}",
                            artifact.id
                        ),
                    });
                    continue;
                }
            };

            if let Some(finding) = inspect_file(
                &path,
                Some(expected_size),
                Some(&expected_hash),
                request.verify_hashes,
                CategoryKind::Object,
            )? {
                report.findings.push(finding);
                continue;
            }
            if request.verify_hashes {
                report.counts.objects_verified += 1;
            }
        }
        Ok(())
    }

    fn scan_expected(
        &self,
        config: &StorageConfig,
        expected: &[ExpectedArtifact],
        kind: CategoryKind,
        verify_hashes: bool,
        report: &mut IntegrityReport,
    ) -> Result<(), StorageError> {
        for item in expected {
            match kind {
                CategoryKind::Library => report.counts.libraries += 1,
                CategoryKind::Asset => report.counts.assets += 1,
                CategoryKind::Object => {}
            }
            let root = match category_root(config, item.category) {
                Some(root) => root,
                None => {
                    report.findings.push(IntegrityFinding {
                        code: IntegrityCode::MissingStorageRoot,
                        severity: Severity::Critical,
                        action: RepairAction::FixConfiguration,
                        path: None,
                        detail: format!(
                            "no enabled `{}` root for `{}`",
                            item.category.as_str(),
                            item.label
                        ),
                    });
                    continue;
                }
            };
            let path = match safe_join(&root, &item.relative) {
                Ok(path) => path,
                Err(error) => {
                    report.findings.push(IntegrityFinding {
                        code: kind.missing_code(),
                        severity: Severity::Critical,
                        action: RepairAction::FixConfiguration,
                        path: Some(root),
                        detail: format!("`{}` has an unsafe path: {error}", item.label),
                    });
                    continue;
                }
            };
            if let Some(finding) =
                inspect_file(&path, item.size, item.hash.as_ref(), verify_hashes, kind)?
            {
                report.findings.push(IntegrityFinding {
                    detail: format!("{}: {}", item.label, finding.detail),
                    ..finding
                });
            }
        }
        Ok(())
    }

    async fn scan_runtime(
        &self,
        database: &Database,
        config: &StorageConfig,
        request: &IntegrityRequest,
        report: &mut IntegrityReport,
    ) -> Result<(), StorageError> {
        let Some(expectation) = &request.runtime else {
            return Ok(());
        };

        let path = match &expectation.runtime_id {
            Some(id) => match database.runtimes().get(id).await? {
                Some(record) => PathBuf::from(record.path),
                None => {
                    report.findings.push(IntegrityFinding {
                        code: IntegrityCode::MissingRuntime,
                        severity: Severity::Error,
                        action: RepairAction::ReinstallRuntime,
                        path: None,
                        detail: format!("runtime `{id}` is not registered"),
                    });
                    return Ok(());
                }
            },
            None => {
                let platform = runtime_platform(&expectation.os, &expectation.arch)?;
                let Some(root) = category_root(config, StorageCategory::Runtimes) else {
                    report.findings.push(IntegrityFinding {
                        code: IntegrityCode::MissingStorageRoot,
                        severity: Severity::Critical,
                        action: RepairAction::FixConfiguration,
                        path: None,
                        detail: "no enabled runtimes root".to_owned(),
                    });
                    return Ok(());
                };
                runtime_path(&root, &platform, expectation.major)?
            }
        };

        if !path.is_dir() {
            report.findings.push(IntegrityFinding {
                code: IntegrityCode::MissingRuntime,
                severity: Severity::Error,
                action: RepairAction::ReinstallRuntime,
                path: Some(path),
                detail: "runtime directory does not exist".to_owned(),
            });
            return Ok(());
        }

        if expectation.require_binary && find_java_binary(&path).is_none() {
            report.findings.push(IntegrityFinding {
                code: IntegrityCode::MissingRuntimeBinary,
                severity: Severity::Error,
                action: RepairAction::ReinstallRuntime,
                path: Some(path),
                detail: "runtime has no bin/java or bin/java.exe".to_owned(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CategoryKind {
    Object,
    Library,
    Asset,
}

impl CategoryKind {
    fn missing_code(self) -> IntegrityCode {
        match self {
            Self::Object => IntegrityCode::MissingObject,
            Self::Library => IntegrityCode::MissingLibrary,
            Self::Asset => IntegrityCode::MissingAsset,
        }
    }

    fn size_code(self) -> IntegrityCode {
        match self {
            Self::Object => IntegrityCode::WrongObjectSize,
            Self::Library => IntegrityCode::WrongLibrarySize,
            Self::Asset => IntegrityCode::WrongAssetSize,
        }
    }

    fn hash_code(self) -> IntegrityCode {
        match self {
            Self::Object => IntegrityCode::WrongObjectHash,
            Self::Library => IntegrityCode::WrongLibraryHash,
            Self::Asset => IntegrityCode::WrongAssetHash,
        }
    }

    fn action(self) -> RepairAction {
        match self {
            Self::Object | Self::Asset => RepairAction::RedownloadObject,
            Self::Library => RepairAction::ReinstallLibrary,
        }
    }
}

fn inspect_file(
    path: &Path,
    expected_size: Option<u64>,
    expected_hash: Option<&ContentHash>,
    verify_hashes: bool,
    kind: CategoryKind,
) -> Result<Option<IntegrityFinding>, StorageError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(IntegrityFinding {
                code: kind.missing_code(),
                severity: Severity::Error,
                action: kind.action(),
                path: Some(path.to_path_buf()),
                detail: "file is missing".to_owned(),
            }));
        }
        Err(error) => return Err(StorageError::io(path, error)),
    };

    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Ok(Some(IntegrityFinding {
            code: kind.missing_code(),
            severity: Severity::Error,
            action: kind.action(),
            path: Some(path.to_path_buf()),
            detail: "path is not a regular file".to_owned(),
        }));
    }

    if let Some(expected_size) = expected_size
        && metadata.len() != expected_size
    {
        return Ok(Some(IntegrityFinding {
            code: kind.size_code(),
            severity: Severity::Error,
            action: kind.action(),
            path: Some(path.to_path_buf()),
            detail: format!("size is {} bytes, expected {expected_size}", metadata.len()),
        }));
    }

    if verify_hashes
        && let Some(hash) = expected_hash
        && !verify_file(path, hash).map_err(StorageError::from)?
    {
        return Ok(Some(IntegrityFinding {
            code: kind.hash_code(),
            severity: Severity::Error,
            action: kind.action(),
            path: Some(path.to_path_buf()),
            detail: format!("digest does not match {}", hash.to_prefixed_string()),
        }));
    }

    Ok(None)
}

fn category_root(config: &StorageConfig, category: StorageCategory) -> Option<PathBuf> {
    config
        .ordered_roots(category)
        .first()
        .map(|root| root.path.clone())
}

fn artifact_path(config: &StorageConfig, artifact: &ArtifactRecord) -> Result<PathBuf, String> {
    match &artifact.storage_root_id {
        Some(root_id) => {
            let root = config
                .root_by_id(root_id)
                .ok_or_else(|| format!("storage root `{root_id}` is not configured"))?;
            safe_join(&root.path, Path::new(&artifact.storage_path))
                .map_err(|error| format!("stored path is unsafe: {error}"))
        }
        None => {
            let path = PathBuf::from(&artifact.storage_path);
            if path.is_absolute() {
                Ok(path)
            } else {
                Err("artifact has no root and its path is not absolute".to_owned())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_db::{RuntimeImageType, RuntimeRecord, RuntimeSource, VerificationStatus};
    use launcher_utils::now_unix;

    const BYTES: &[u8] = b"integrity bytes";

    fn hash(bytes: &[u8]) -> ContentHash {
        let hex = launcher_utils::hash_reader(HashAlgorithm::Sha256, bytes).expect("hash");
        ContentHash::new(HashAlgorithm::Sha256, hex).expect("content hash")
    }

    async fn storage(dir: &Path) -> LocalStorage {
        let database = Database::open_in_memory().expect("db");
        LocalStorage::open(dir.join("data"), database)
            .await
            .expect("storage")
    }

    async fn instance_with_artifact(storage: &LocalStorage) -> (InstanceId, PathBuf) {
        let instance = InstanceId::parse("survival").expect("instance");
        let record = storage
            .cas()
            .put_reader(Some(&hash(BYTES)), BYTES)
            .await
            .expect("put");
        let owner = ReferenceOwner::instance(&instance);
        ReferenceManager::new(storage.database().clone())
            .add_reference(&record.id, &owner, "library")
            .await
            .expect("reference");
        let path = storage.cas().path_for(&hash(BYTES)).await.expect("path");
        (instance, path)
    }

    #[tokio::test]
    async fn healthy_instance_has_no_findings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = storage(dir.path()).await;
        let (instance, _) = instance_with_artifact(&storage).await;

        let report = IntegrityScanner::new(storage)
            .scan(&IntegrityRequest::new(instance))
            .await
            .expect("scan");
        assert!(report.is_healthy());
        assert!(report.findings.is_empty());
        assert_eq!(report.counts.references, 1);
        assert_eq!(report.counts.artifacts, 1);
        assert_eq!(report.counts.objects_verified, 1);
    }

    #[tokio::test]
    async fn missing_and_corrupt_objects_are_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = storage(dir.path()).await;
        let (instance, path) = instance_with_artifact(&storage).await;

        std::fs::remove_file(&path).expect("remove object");
        let report = IntegrityScanner::new(storage.clone())
            .scan(&IntegrityRequest::new(instance.clone()))
            .await
            .expect("scan");
        assert!(report.has_errors());
        assert_eq!(report.findings[0].code, IntegrityCode::MissingObject);
        assert_eq!(report.findings[0].action, RepairAction::RedownloadObject);

        // put it back with the same size but different bytes
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, b"integrity BYTES").expect("write corrupt");
        let report = IntegrityScanner::new(storage)
            .scan(&IntegrityRequest::new(instance))
            .await
            .expect("scan");
        assert!(report.has_errors());
        assert_eq!(report.findings[0].code, IntegrityCode::WrongObjectHash);
    }

    #[tokio::test]
    async fn broken_reference_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = storage(dir.path()).await;
        let instance = InstanceId::parse("survival").expect("instance");

        let record = ArtifactRecord {
            id: "broken-artifact".to_owned(),
            hash_algorithm: "sha256".to_owned(),
            hash: hash(BYTES).hex,
            size: BYTES.len() as i64,
            storage_root_id: None,
            storage_path: "relative/path.jar".to_owned(),
            verification_status: VerificationStatus::Verified,
            verified_at: Some(now_unix()),
            created_at: now_unix(),
            last_accessed_at: None,
        };
        storage
            .database()
            .artifacts()
            .insert(&record)
            .await
            .expect("artifact");
        ReferenceManager::new(storage.database().clone())
            .add_reference(&record.id, &ReferenceOwner::instance(&instance), "library")
            .await
            .expect("reference");

        let report = IntegrityScanner::new(storage)
            .scan(&IntegrityRequest::new(instance))
            .await
            .expect("scan");
        assert!(report.has_errors());
        assert_eq!(report.findings[0].code, IntegrityCode::BrokenReference);
        assert_eq!(report.findings[0].action, RepairAction::RefreshReferences);
    }

    #[tokio::test]
    async fn missing_and_corrupt_libraries_and_assets_are_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = storage(dir.path()).await;
        let instance = InstanceId::parse("survival").expect("instance");
        let config = storage.config();
        let libraries = category_root(&config, StorageCategory::Libraries).expect("lib root");
        let assets = category_root(&config, StorageCategory::Assets).expect("asset root");

        let present_relative = PathBuf::from("com/example/lib/1.0/lib-1.0.jar");
        let present_path = libraries.join(&present_relative);
        std::fs::create_dir_all(present_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&present_path, BYTES).expect("write library");

        let asset_relative = PathBuf::from("objects/aa/bb");
        let asset_path = assets.join(&asset_relative);
        std::fs::create_dir_all(asset_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&asset_path, b"wrong size").expect("write asset");

        let request = IntegrityRequest {
            instance,
            verify_hashes: true,
            generation: None,
            libraries: vec![
                ExpectedArtifact::new("good", StorageCategory::Libraries, present_relative)
                    .with_size(BYTES.len() as u64)
                    .with_hash(hash(BYTES)),
                ExpectedArtifact::new(
                    "gone",
                    StorageCategory::Libraries,
                    "com/example/missing/1.0/missing-1.0.jar",
                ),
            ],
            assets: vec![
                ExpectedArtifact::new("bad-asset", StorageCategory::Assets, asset_relative)
                    .with_size(BYTES.len() as u64)
                    .with_hash(hash(BYTES)),
            ],
            runtime: None,
        };
        let report = IntegrityScanner::new(storage)
            .scan(&request)
            .await
            .expect("scan");
        assert!(report.has_errors());
        let codes: Vec<IntegrityCode> = report.findings.iter().map(|f| f.code).collect();
        assert!(codes.contains(&IntegrityCode::MissingLibrary));
        assert!(codes.contains(&IntegrityCode::WrongAssetSize));
        assert_eq!(report.counts.libraries, 2);
        assert_eq!(report.counts.assets, 1);
    }

    #[tokio::test]
    async fn runtime_presence_and_binary_are_checked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = storage(dir.path()).await;
        let instance = InstanceId::parse("survival").expect("instance");
        let config = storage.config();
        let runtime_root = category_root(&config, StorageCategory::Runtimes).expect("root");
        let runtime_dir = runtime_root.join("windows-x64/java-21");
        let bin = runtime_dir.join("bin");
        std::fs::create_dir_all(&bin).expect("mkdir");
        let java = bin.join(if cfg!(windows) { "java.exe" } else { "java" });
        std::fs::write(&java, b"java").expect("write java");

        let record = RuntimeRecord {
            id: "runtime-21".to_owned(),
            vendor: "temurin".to_owned(),
            version: "21.0.5+11".to_owned(),
            major: 21,
            arch: "x64".to_owned(),
            os: "windows".to_owned(),
            image_type: RuntimeImageType::Jre,
            source: RuntimeSource::Managed,
            path: runtime_dir.to_string_lossy().into_owned(),
            storage_root_id: None,
            verification_status: VerificationStatus::Verified,
            verified_at: Some(now_unix()),
            created_at: now_unix(),
        };
        storage
            .database()
            .runtimes()
            .insert(&record)
            .await
            .expect("runtime");

        let expectation = RuntimeExpectation {
            runtime_id: Some(record.id.clone()),
            os: "windows".to_owned(),
            arch: "x64".to_owned(),
            major: 21,
            require_binary: true,
        };
        let request = IntegrityRequest {
            runtime: Some(expectation.clone()),
            ..IntegrityRequest::new(instance.clone())
        };
        let report = IntegrityScanner::new(storage.clone())
            .scan(&request)
            .await
            .expect("scan");
        assert!(report.is_healthy());

        std::fs::remove_file(&java).expect("remove java");
        let report = IntegrityScanner::new(storage.clone())
            .scan(&request)
            .await
            .expect("scan");
        assert_eq!(report.findings[0].code, IntegrityCode::MissingRuntimeBinary);

        let missing = RuntimeExpectation {
            runtime_id: Some("nope".to_owned()),
            ..expectation
        };
        let report = IntegrityScanner::new(storage)
            .scan(&IntegrityRequest {
                runtime: Some(missing),
                ..IntegrityRequest::new(instance)
            })
            .await
            .expect("scan");
        assert_eq!(report.findings[0].code, IntegrityCode::MissingRuntime);
    }

    #[tokio::test]
    async fn stale_generation_is_a_warning_and_scan_is_dry_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = storage(dir.path()).await;
        let instance = InstanceId::parse("survival").expect("instance");
        let config = storage.config();
        let libraries = category_root(&config, StorageCategory::Libraries).expect("root");
        let missing = libraries.join("com/example/missing/1.0/missing-1.0.jar");

        let request = IntegrityRequest {
            generation: Some(GenerationCheck {
                expected: 1,
                actual: 2,
            }),
            libraries: vec![ExpectedArtifact::new(
                "missing",
                StorageCategory::Libraries,
                "com/example/missing/1.0/missing-1.0.jar",
            )],
            ..IntegrityRequest::new(instance)
        };
        let report = IntegrityScanner::new(storage)
            .scan(&request)
            .await
            .expect("scan");
        assert!(report.has_errors());
        assert!(!missing.exists(), "scan must not create or repair files");
        assert!(report.findings.iter().any(|f| {
            f.code == IntegrityCode::StaleGeneration && f.severity == Severity::Warning
        }));
    }
}
