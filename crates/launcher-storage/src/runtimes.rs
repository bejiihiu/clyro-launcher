//! Managed Java runtimes: layout, registration, verification and removal.
//!
//! A managed runtime lives at `<runtimes>/<os>-<arch>/java-<major>/`. Next to
//! the JRE we keep `runtime.json`: vendor, full version, platform, source,
//! optional archive checksum and a content manifest. The database row is the
//! queryable index; the manifest is what makes deduplication and repair work
//! without trusting a directory name.

use std::path::{Path, PathBuf};

use launcher_db::{Database, RuntimeImageType, RuntimeRecord, RuntimeSource, VerificationStatus};
use launcher_utils::{
    ContentHash, HashAlgorithm, atomic_write_json, canonicalize_within, hash_file, now_unix,
    read_json, remove_dir_all_retry, validate_relative_path, verify_file,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::StorageError;
use crate::layout::{runtime_path, runtime_platform};
use crate::libraries::{normalize_arch, normalize_os};

/// Manifest file written into every managed runtime directory.
pub const RUNTIME_MANIFEST_FILE: &str = "runtime.json";

/// Current manifest schema.
pub const RUNTIME_MANIFEST_SCHEMA: u32 = 1;

/// One file in a runtime manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeFile {
    /// Relative path inside the java home (`bin/java.exe`, `lib/...`).
    pub path: String,
    /// File size in bytes.
    pub size: u64,
    /// File SHA-256.
    pub sha256: ContentHash,
    /// Whether the file must be executable on Unix.
    pub executable: bool,
}

impl RuntimeFile {
    /// Build and validate one manifest entry.
    pub fn new(
        path: impl Into<String>,
        size: u64,
        sha256: ContentHash,
        executable: bool,
    ) -> Result<Self, StorageError> {
        let file = Self {
            path: path.into(),
            size,
            sha256,
            executable,
        };
        file.validate()?;
        Ok(file)
    }

    /// Validate the relative path and digest algorithm.
    pub fn validate(&self) -> Result<(), StorageError> {
        validate_relative_path(Path::new(&self.path)).map_err(|error| {
            StorageError::InvalidPath {
                path: self.path.clone(),
                reason: error.to_string(),
            }
        })?;
        if self.sha256.algorithm != HashAlgorithm::Sha256 {
            return Err(StorageError::UnsupportedHashAlgorithm {
                algorithm: self.sha256.algorithm.as_str().to_owned(),
            });
        }
        self.sha256
            .validate()
            .map_err(|error| StorageError::InvalidPath {
                path: self.path.clone(),
                reason: error.to_string(),
            })
    }
}

/// Content manifest for one installed runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeManifest {
    /// Manifest schema version.
    pub schema_version: u32,
    /// Vendor (`temurin`, `zulu`, `system`, ...).
    pub vendor: String,
    /// Full version string.
    pub version: String,
    /// Java major version.
    pub major: u32,
    /// Architecture (`x64`, `aarch64`, ...).
    pub arch: String,
    /// OS (`windows`, `linux`, `macos`).
    pub os: String,
    /// JRE or JDK.
    pub image_type: RuntimeImageType,
    /// Where the runtime came from.
    pub source: RuntimeSource,
    /// Checksum of the downloaded archive, when the installer knows it.
    pub checksum: Option<ContentHash>,
    /// Digest over the sorted file list.
    pub digest: ContentHash,
    /// Every file that was present when the runtime was registered.
    pub files: Vec<RuntimeFile>,
}

impl RuntimeManifest {
    /// Build a manifest and compute its digest.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        vendor: impl Into<String>,
        version: impl Into<String>,
        major: u32,
        arch: impl Into<String>,
        os: impl Into<String>,
        image_type: RuntimeImageType,
        source: RuntimeSource,
        checksum: Option<ContentHash>,
        files: Vec<RuntimeFile>,
    ) -> Result<Self, StorageError> {
        for file in &files {
            file.validate()?;
        }
        let manifest = Self {
            schema_version: RUNTIME_MANIFEST_SCHEMA,
            vendor: vendor.into(),
            version: version.into(),
            major,
            arch: arch.into(),
            os: os.into(),
            image_type,
            source,
            checksum,
            digest: digest_files(&files)?,
            files,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Reject malformed identity fields and a stale digest.
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.schema_version > RUNTIME_MANIFEST_SCHEMA {
            return Err(StorageError::Corrupt {
                path: PathBuf::from(RUNTIME_MANIFEST_FILE),
                reason: format!(
                    "manifest schema {} is newer than {}",
                    self.schema_version, RUNTIME_MANIFEST_SCHEMA
                ),
            });
        }
        validate_label("vendor", &self.vendor)?;
        validate_label("version", &self.version)?;
        validate_label("arch", &self.arch)?;
        validate_label("os", &self.os)?;
        if self.major == 0 {
            return Err(StorageError::InvalidPath {
                path: "java-0".to_owned(),
                reason: "runtime major version must be positive".to_owned(),
            });
        }
        for file in &self.files {
            file.validate()?;
        }
        let expected = digest_files(&self.files)?;
        if expected != self.digest {
            return Err(StorageError::Corrupt {
                path: PathBuf::from(RUNTIME_MANIFEST_FILE),
                reason: "runtime manifest digest does not match its file list".to_owned(),
            });
        }
        Ok(())
    }

    /// Build a manifest by walking an installed java home.
    pub fn from_directory(
        directory: impl AsRef<Path>,
        vendor: impl Into<String>,
        version: impl Into<String>,
        major: u32,
        arch: impl Into<String>,
        os: impl Into<String>,
        image_type: RuntimeImageType,
        source: RuntimeSource,
        checksum: Option<ContentHash>,
    ) -> Result<Self, StorageError> {
        let files = scan_directory(directory.as_ref())?;
        Self::new(
            vendor, version, major, arch, os, image_type, source, checksum, files,
        )
    }

    /// Whether this runtime is a different build with identical contents.
    pub fn same_content(&self, other: &Self) -> bool {
        self.digest == other.digest
    }
}

/// What a caller supplies when registering an installed runtime.
#[derive(Debug, Clone)]
pub struct RuntimeRegistration {
    /// Vendor.
    pub vendor: String,
    /// Full version string.
    pub version: String,
    /// Java major version.
    pub major: u32,
    /// Architecture.
    pub arch: String,
    /// OS.
    pub os: String,
    /// JRE or JDK.
    pub image_type: RuntimeImageType,
    /// Managed, system or custom.
    pub source: RuntimeSource,
    /// Archive checksum, when known.
    pub checksum: Option<ContentHash>,
    /// Precomputed manifest files, or `None` to scan the java home.
    pub files: Option<Vec<RuntimeFile>>,
}

/// One registered runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredRuntime {
    /// Database row that was written.
    pub record: RuntimeRecord,
    /// Manifest stored next to the JRE.
    pub manifest: RuntimeManifest,
    /// Absolute path to `bin/java` or `bin/java.exe`.
    pub java_binary: PathBuf,
    /// Existing runtime with the same content, if one was found.
    pub duplicate_of: Option<String>,
}

/// Verification result for one runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeVerification {
    /// Runtime id.
    pub runtime_id: String,
    /// `bin/java[.exe]`, when it exists.
    pub java_binary: Option<PathBuf>,
    /// Whether `runtime.json` exists and parses.
    pub manifest_present: bool,
    /// Whether the digest still matches the file list.
    pub manifest_digest_matches: bool,
    /// Manifest entries that are gone.
    pub missing_files: Vec<String>,
    /// Manifest entries whose size or hash changed.
    pub mismatched_files: Vec<String>,
}

impl RuntimeVerification {
    /// True when the runtime can be used.
    pub fn is_valid(&self) -> bool {
        self.java_binary.is_some()
            && self.manifest_present
            && self.manifest_digest_matches
            && self.missing_files.is_empty()
            && self.mismatched_files.is_empty()
    }
}

/// Registry over one `runtimes` category root and the launcher database.
#[derive(Debug, Clone)]
pub struct RuntimeRegistry {
    database: Database,
    root: PathBuf,
}

impl RuntimeRegistry {
    /// Wrap an absolute runtimes root.
    pub fn new(database: Database, root: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let root = root.into();
        if root.as_os_str().is_empty() || !root.is_absolute() {
            return Err(StorageError::InvalidRoot {
                root: root.display().to_string(),
                reason: "runtimes root must be absolute".to_owned(),
            });
        }
        Ok(Self { database, root })
    }

    /// The configured root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Register a runtime that already exists on disk.
    pub async fn register(
        &self,
        registration: RuntimeRegistration,
    ) -> Result<RegisteredRuntime, StorageError> {
        let os = normalize_os(&registration.os).ok_or_else(|| StorageError::InvalidPath {
            path: registration.os.clone(),
            reason: "unknown runtime os".to_owned(),
        })?;
        let arch = normalize_arch(&registration.arch).ok_or_else(|| StorageError::InvalidPath {
            path: registration.arch.clone(),
            reason: "unknown runtime architecture".to_owned(),
        })?;
        validate_label("vendor", &registration.vendor)?;
        validate_label("version", &registration.version)?;

        let platform = runtime_platform(os, arch)?;
        std::fs::create_dir_all(&self.root).map_err(|error| StorageError::io(&self.root, error))?;
        let directory = runtime_path(&self.root, &platform, registration.major)?;
        std::fs::create_dir_all(&directory).map_err(|error| StorageError::io(&directory, error))?;
        // guard: prove the directory we just built really lives under the root
        canonicalize_within(&self.root, &directory)?;

        let java_binary = find_java_binary(&directory).ok_or_else(|| StorageError::Corrupt {
            path: directory.clone(),
            reason: "runtime has no bin/java or bin/java.exe".to_owned(),
        })?;

        let supplied_files = registration.files.is_some();
        let manifest = match registration.files {
            Some(files) => RuntimeManifest::new(
                registration.vendor.clone(),
                registration.version.clone(),
                registration.major,
                arch,
                os,
                registration.image_type,
                registration.source,
                registration.checksum.clone(),
                files,
            )?,
            None => RuntimeManifest::from_directory(
                &directory,
                registration.vendor.clone(),
                registration.version.clone(),
                registration.major,
                arch,
                os,
                registration.image_type,
                registration.source,
                registration.checksum.clone(),
            )?,
        };

        if supplied_files {
            let (missing, mismatched) = check_files(&directory, &manifest.files)?;
            if !missing.is_empty() || !mismatched.is_empty() {
                return Err(StorageError::Corrupt {
                    path: directory,
                    reason: format!(
                        "supplied runtime manifest does not match the java home ({} missing, {} mismatched)",
                        missing.len(),
                        mismatched.len()
                    ),
                });
            }
        }

        let meta_path = directory.join(RUNTIME_MANIFEST_FILE);
        atomic_write_json(&meta_path, &manifest).map_err(|error| StorageError::Config {
            path: meta_path,
            reason: error.to_string(),
        })?;

        let duplicate_of = self
            .find_duplicate_by_digest(&manifest, &directory)
            .await?
            .map(|record| record.id);

        let now = now_unix();
        let existing = self
            .database
            .runtimes()
            .get_by_identity(
                &manifest.vendor,
                &manifest.version,
                &manifest.arch,
                &manifest.os,
                manifest.image_type.as_str(),
            )
            .await?;
        let (id, created_at) = match &existing {
            Some(record) => (record.id.clone(), record.created_at),
            None => (Uuid::new_v4().to_string(), now),
        };
        // one directory can only belong to one row; a re-register with a new
        // version would otherwise leave a stale row pointing at the same files
        let path_key = directory.to_string_lossy().to_lowercase();
        for candidate in self.database.runtimes().list().await? {
            if candidate.id != id && candidate.path.to_lowercase() == path_key {
                self.database.runtimes().delete(&candidate.id).await?;
            }
        }
        let record = RuntimeRecord {
            id,
            vendor: manifest.vendor.clone(),
            version: manifest.version.clone(),
            major: i64::from(manifest.major),
            arch: manifest.arch.clone(),
            os: manifest.os.clone(),
            image_type: manifest.image_type,
            source: manifest.source,
            path: directory.to_string_lossy().into_owned(),
            storage_root_id: None,
            verification_status: VerificationStatus::Verified,
            verified_at: Some(now),
            created_at,
        };
        let stored_id = self.database.runtimes().upsert(&record).await?;

        Ok(RegisteredRuntime {
            record: RuntimeRecord {
                id: stored_id,
                ..record
            },
            manifest,
            java_binary,
            duplicate_of,
        })
    }

    /// Verify one runtime and update its database status.
    pub async fn verify(&self, runtime_id: &str) -> Result<RuntimeVerification, StorageError> {
        let record = self
            .database
            .runtimes()
            .get(runtime_id)
            .await?
            .ok_or_else(|| StorageError::RuntimeNotRegistered {
                id: runtime_id.to_owned(),
            })?;

        let directory = Path::new(&record.path).to_path_buf();
        if !directory.is_absolute() {
            return Err(StorageError::InvalidPath {
                path: record.path.clone(),
                reason: "registered runtime path is not absolute".to_owned(),
            });
        }
        canonicalize_within(&self.root, &directory)?;
        let java_binary = find_java_binary(&directory);
        let manifest_path = directory.join(RUNTIME_MANIFEST_FILE);

        let mut verification = RuntimeVerification {
            runtime_id: record.id.clone(),
            java_binary: java_binary.clone(),
            manifest_present: false,
            manifest_digest_matches: false,
            missing_files: Vec::new(),
            mismatched_files: Vec::new(),
        };

        let manifest: Option<RuntimeManifest> = match read_json(&manifest_path) {
            Ok(manifest) => {
                verification.manifest_present = true;
                Some(manifest)
            }
            Err(_) => None,
        };

        if let Some(manifest) = manifest
            && manifest.validate().is_ok()
        {
            let expected = digest_files(&manifest.files)?;
            verification.manifest_digest_matches = expected == manifest.digest;
            let (missing, mismatched) = check_files(&directory, &manifest.files)?;
            verification.missing_files = missing;
            verification.mismatched_files = mismatched;
        }

        let status = if verification.is_valid() {
            VerificationStatus::Verified
        } else if java_binary.is_none() {
            VerificationStatus::Missing
        } else {
            VerificationStatus::Mismatch
        };
        let now = now_unix();
        self.database
            .runtimes()
            .set_verification(&record.id, status, now)
            .await?;

        Ok(verification)
    }

    /// Remove a managed runtime directory and its database row.
    pub async fn remove(&self, runtime_id: &str) -> Result<bool, StorageError> {
        let record = match self.database.runtimes().get(runtime_id).await? {
            Some(record) => record,
            None => return Ok(false),
        };
        let directory = Path::new(&record.path).to_path_buf();
        if !directory.is_absolute() {
            return Err(StorageError::InvalidPath {
                path: record.path.clone(),
                reason: "registered runtime path is not absolute".to_owned(),
            });
        }
        let guarded = canonicalize_within(&self.root, &directory)?;
        let root = canonicalize_within(&self.root, &self.root)?;
        if guarded == root {
            return Err(StorageError::Conflict {
                path: directory,
                reason: "refusing to remove the whole runtimes root".to_owned(),
            });
        }
        remove_dir_all_retry(&directory).map_err(StorageError::from)?;
        self.database.runtimes().delete(&record.id).await?;
        Ok(true)
    }

    /// Every registered runtime.
    pub async fn list(&self) -> Result<Vec<RuntimeRecord>, StorageError> {
        self.database.runtimes().list().await.map_err(Into::into)
    }

    async fn find_duplicate_by_digest(
        &self,
        manifest: &RuntimeManifest,
        current: &Path,
    ) -> Result<Option<RuntimeRecord>, StorageError> {
        let current_key = current.to_string_lossy().to_lowercase();
        for record in self.database.runtimes().list().await? {
            if record.arch != manifest.arch || record.os != manifest.os {
                continue;
            }
            if record.path.to_lowercase() == current_key {
                continue;
            }
            let path = Path::new(&record.path).join(RUNTIME_MANIFEST_FILE);
            let Ok(other) = read_json::<RuntimeManifest>(&path) else {
                continue;
            };
            if other.validate().is_ok() && other.digest == manifest.digest {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }
}

/// Absolute path of the java launcher inside a runtime directory.
pub fn find_java_binary(directory: impl AsRef<Path>) -> Option<PathBuf> {
    let bin = directory.as_ref().join("bin");
    let candidates: [&str; 2] = if cfg!(windows) {
        ["java.exe", "java"]
    } else {
        ["java", "java.exe"]
    };
    for name in candidates {
        let path = bin.join(name);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn check_files(
    directory: &Path,
    files: &[RuntimeFile],
) -> Result<(Vec<String>, Vec<String>), StorageError> {
    let mut missing = Vec::new();
    let mut mismatched = Vec::new();
    for file in files {
        let path = directory.join(&file.path);
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(file.path.clone());
                continue;
            }
            Err(error) => return Err(StorageError::io(&path, error)),
        };
        if !metadata.is_file()
            || metadata.len() != file.size
            || !verify_file(&path, &file.sha256).map_err(StorageError::from)?
        {
            mismatched.push(file.path.clone());
        }
    }
    Ok((missing, mismatched))
}

fn digest_files(files: &[RuntimeFile]) -> Result<ContentHash, StorageError> {
    let mut sorted: Vec<&RuntimeFile> = files.iter().collect();
    sorted.sort_by(|left, right| left.path.cmp(&right.path));
    let mut canonical = String::new();
    for file in sorted {
        canonical.push_str(&file.path);
        canonical.push('\t');
        canonical.push_str(&file.size.to_string());
        canonical.push('\t');
        canonical.push_str(&file.sha256.hex);
        canonical.push('\n');
    }
    let hex = launcher_utils::hash_reader(HashAlgorithm::Sha256, canonical.as_bytes())
        .map_err(|error| StorageError::io(RUNTIME_MANIFEST_FILE, error))?;
    ContentHash::new(HashAlgorithm::Sha256, hex).map_err(StorageError::from)
}

fn scan_directory(root: &Path) -> Result<Vec<RuntimeFile>, StorageError> {
    let mut files = Vec::new();
    walk(root, root, &mut files)?;
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

fn walk(root: &Path, directory: &Path, files: &mut Vec<RuntimeFile>) -> Result<(), StorageError> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(StorageError::io(directory, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| StorageError::io(directory, error))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| StorageError::io(&path, error))?;
        if file_type.is_symlink() {
            // never follow links while building a content manifest
            continue;
        }
        if file_type.is_dir() {
            walk(root, &path, files)?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| StorageError::InvalidPath {
                path: path.display().to_string(),
                reason: "runtime file is outside its java home".to_owned(),
            })?;
        if relative == Path::new(RUNTIME_MANIFEST_FILE) {
            continue;
        }
        let relative_text = relative
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        let size = entry
            .metadata()
            .map_err(|error| StorageError::io(&path, error))?
            .len();
        let hex = hash_file(HashAlgorithm::Sha256, &path).map_err(StorageError::from)?;
        let sha256 = ContentHash::new(HashAlgorithm::Sha256, hex).map_err(StorageError::from)?;
        files.push(RuntimeFile::new(relative_text, size, sha256, false)?);
    }
    Ok(())
}

fn validate_label(label: &str, value: &str) -> Result<(), StorageError> {
    if value.trim().is_empty() {
        return Err(StorageError::InvalidPath {
            path: value.to_owned(),
            reason: format!("runtime {label} is empty"),
        });
    }
    if value.chars().any(char::is_control) {
        return Err(StorageError::InvalidPath {
            path: value.to_owned(),
            reason: format!("runtime {label} contains control characters"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_fake_runtime(directory: &Path) -> PathBuf {
        let bin = directory.join("bin");
        std::fs::create_dir_all(&bin).expect("mkdir bin");
        let name = if cfg!(windows) { "java.exe" } else { "java" };
        let java = bin.join(name);
        std::fs::write(&java, b"fake java launcher").expect("write java");
        std::fs::create_dir_all(directory.join("lib")).expect("mkdir lib");
        std::fs::write(directory.join("lib/modules"), b"modules").expect("write modules");
        java
    }

    fn registration(os: &str, arch: &str) -> RuntimeRegistration {
        RuntimeRegistration {
            vendor: "temurin".to_owned(),
            version: "21.0.5+11".to_owned(),
            major: 21,
            arch: arch.to_owned(),
            os: os.to_owned(),
            image_type: RuntimeImageType::Jre,
            source: RuntimeSource::Managed,
            checksum: None,
            files: None,
        }
    }

    #[tokio::test]
    async fn register_verify_list_and_remove() {
        let dir = tempfile::tempdir().expect("tempdir");
        let database = Database::open_in_memory().expect("db");
        let registry =
            RuntimeRegistry::new(database, dir.path().join("runtimes")).expect("registry");

        let java = create_fake_runtime(
            &dir.path()
                .join("runtimes")
                .join(runtime_platform("windows", "x64").expect("platform"))
                .join("java-21"),
        );
        let registered = registry
            .register(registration("windows", "x86_64"))
            .await
            .expect("register");
        assert_eq!(registered.java_binary, java);
        assert!(registered.duplicate_of.is_none());
        assert!(registered.manifest.validate().is_ok());
        assert!(registered.manifest.files.len() >= 2);

        let verification = registry
            .verify(&registered.record.id)
            .await
            .expect("verify");
        assert!(verification.is_valid());
        assert_eq!(verification.java_binary.as_deref(), Some(java.as_path()));

        assert_eq!(registry.list().await.expect("list").len(), 1);
        assert!(
            registry
                .remove(&registered.record.id)
                .await
                .expect("remove")
        );
        assert!(
            !registry
                .remove(&registered.record.id)
                .await
                .expect("remove again")
        );
        assert!(!java.exists());
    }

    #[tokio::test]
    async fn duplicate_content_is_reported_for_the_same_platform() {
        let dir = tempfile::tempdir().expect("tempdir");
        let database = Database::open_in_memory().expect("db");
        let registry =
            RuntimeRegistry::new(database, dir.path().join("runtimes")).expect("registry");

        create_fake_runtime(&dir.path().join("runtimes/windows-x64/java-21"));
        let first = registry
            .register(registration("windows", "x64"))
            .await
            .expect("first");

        // same bytes, different major version and therefore a different directory
        create_fake_runtime(&dir.path().join("runtimes/windows-x64/java-17"));
        let mut second = registration("windows", "x64");
        second.major = 17;
        second.version = "17.0.13+11".to_owned();
        let second = registry.register(second).await.expect("second");

        assert_eq!(
            second.duplicate_of.as_deref(),
            Some(first.record.id.as_str())
        );
    }

    #[tokio::test]
    async fn registration_requires_a_java_binary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let database = Database::open_in_memory().expect("db");
        let registry =
            RuntimeRegistry::new(database, dir.path().join("runtimes")).expect("registry");

        let error = registry
            .register(registration("linux", "x64"))
            .await
            .expect_err("no java binary");
        assert!(matches!(error, StorageError::Corrupt { .. }));
    }

    #[tokio::test]
    async fn verification_detects_tampering_and_missing_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let database = Database::open_in_memory().expect("db");
        let registry =
            RuntimeRegistry::new(database, dir.path().join("runtimes")).expect("registry");

        let java = create_fake_runtime(&dir.path().join("runtimes/windows-x64/java-21"));
        let registered = registry
            .register(registration("windows", "x64"))
            .await
            .expect("register");

        std::fs::write(&java, b"tampered").expect("tamper");
        let verification = registry
            .verify(&registered.record.id)
            .await
            .expect("verify");
        assert!(!verification.is_valid());
        assert_eq!(verification.mismatched_files.len(), 1);

        std::fs::remove_file(&java).expect("remove java");
        let verification = registry
            .verify(&registered.record.id)
            .await
            .expect("verify missing");
        assert!(!verification.is_valid());
        assert!(verification.java_binary.is_none());
    }

    #[tokio::test]
    async fn supplied_manifest_must_match_the_java_home() {
        let dir = tempfile::tempdir().expect("tempdir");
        let database = Database::open_in_memory().expect("db");
        let registry =
            RuntimeRegistry::new(database, dir.path().join("runtimes")).expect("registry");
        create_fake_runtime(&dir.path().join("runtimes/windows-x64/java-21"));

        let wrong = ContentHash::new(HashAlgorithm::Sha256, "00".repeat(32)).expect("hash");
        let java_name = if cfg!(windows) {
            "bin/java.exe"
        } else {
            "bin/java"
        };
        let mut registration = registration("windows", "x64");
        registration.files = Some(vec![
            RuntimeFile::new(java_name, 4, wrong, false).expect("runtime file"),
        ]);
        let error = registry
            .register(registration)
            .await
            .expect_err("manifest mismatch");
        assert!(matches!(error, StorageError::Corrupt { .. }));
    }

    #[tokio::test]
    async fn relative_roots_and_hostile_labels_are_rejected() {
        let database = Database::open_in_memory().expect("db");
        assert!(RuntimeRegistry::new(database.clone(), "relative/root").is_err());

        let dir = tempfile::tempdir().expect("tempdir");
        let registry =
            RuntimeRegistry::new(database, dir.path().join("runtimes")).expect("registry");
        create_fake_runtime(&dir.path().join("runtimes/windows-x64/java-21"));
        let mut bad = registration("windows", "x64");
        bad.vendor = "bad\nvendor".to_owned();
        assert!(registry.register(bad).await.is_err());
    }
}
