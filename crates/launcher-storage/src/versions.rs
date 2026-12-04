//! Version profile storage: vanilla and derived JSON documents.
//!
//! A stored profile is a directory containing the untouched upstream document
//! plus our envelope. The metadata crate owns the schema; storage only checks
//! that the document is JSON, remembers its digest and validates the directory
//! name so a hostile version id cannot escape the category root.
//!
//! ```text
//! versions/vanilla/<id>/version.json  + storage.json
//! versions/derived/<loader>/<id>/version.json + storage.json
//! ```

use std::path::{Path, PathBuf};

use launcher_utils::fs::read;
use launcher_utils::{
    ContentHash, HashAlgorithm, UtilsError, atomic_write, atomic_write_json, hash_reader,
    read_json, remove_dir_all_retry, remove_file_retry,
};
use serde::{Deserialize, Serialize};

use crate::error::StorageError;
use crate::layout::{
    VersionKind, derived_version_path, derived_version_relative_path, version_path,
    version_relative_path,
};

/// File holding the untouched upstream JSON.
pub const VERSION_RAW_FILE: &str = "version.json";

/// File holding our envelope around the upstream JSON.
pub const VERSION_META_FILE: &str = "storage.json";

/// Current envelope schema.
pub const VERSION_ENVELOPE_SCHEMA: u32 = 1;

/// Where one profile lives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionLocation {
    kind: VersionKind,
    loader: Option<String>,
    id: String,
}

impl VersionLocation {
    /// A vanilla profile.
    pub fn vanilla(id: impl Into<String>) -> Result<Self, StorageError> {
        let id = id.into();
        version_relative_path(VersionKind::Vanilla, &id)?;
        Ok(Self {
            kind: VersionKind::Vanilla,
            loader: None,
            id,
        })
    }

    /// A derived loader profile.
    pub fn derived(loader: impl Into<String>, id: impl Into<String>) -> Result<Self, StorageError> {
        let loader = loader.into();
        let id = id.into();
        derived_version_relative_path(&loader, &id)?;
        Ok(Self {
            kind: VersionKind::Derived,
            loader: Some(loader),
            id,
        })
    }

    /// Vanilla or derived.
    pub const fn kind(&self) -> VersionKind {
        self.kind
    }

    /// Loader id for derived profiles.
    pub fn loader(&self) -> Option<&str> {
        self.loader.as_deref()
    }

    /// Version id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Absolute directory under a versions root.
    pub fn directory(&self, versions_root: impl AsRef<Path>) -> Result<PathBuf, StorageError> {
        let root = versions_root.as_ref();
        match self.kind {
            VersionKind::Vanilla => version_path(root, VersionKind::Vanilla, &self.id),
            VersionKind::Derived => {
                let loader = self
                    .loader
                    .as_deref()
                    .ok_or_else(|| StorageError::InvalidPath {
                        path: self.id.clone(),
                        reason: "derived profile is missing a loader".to_owned(),
                    })?;
                derived_version_path(root, loader, &self.id)
            }
        }
    }

    /// Relative directory inside a versions root.
    pub fn relative_directory(&self) -> Result<PathBuf, StorageError> {
        match self.kind {
            VersionKind::Vanilla => version_relative_path(VersionKind::Vanilla, &self.id),
            VersionKind::Derived => {
                let loader = self
                    .loader
                    .as_deref()
                    .ok_or_else(|| StorageError::InvalidPath {
                        path: self.id.clone(),
                        reason: "derived profile is missing a loader".to_owned(),
                    })?;
                derived_version_relative_path(loader, &self.id)
            }
        }
    }
}

/// Our metadata next to the untouched JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionEnvelope {
    /// Envelope schema version.
    pub schema_version: u32,
    /// Version id.
    pub id: String,
    /// Vanilla or derived.
    pub kind: VersionKind,
    /// Loader for derived profiles.
    pub loader: Option<String>,
    /// Where the profile came from (`mojang`, `fabric`, ...).
    pub source: String,
    /// Unix seconds when storage wrote it.
    pub stored_at: i64,
    /// Always [`VERSION_RAW_FILE`].
    pub raw_file: String,
    /// Raw document size.
    pub raw_size: u64,
    /// Raw document SHA-256.
    pub raw_hash: ContentHash,
}

/// A profile and its raw bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredVersion {
    /// Envelope read from disk.
    pub envelope: VersionEnvelope,
    /// Untouched upstream JSON.
    pub raw: Vec<u8>,
}

/// Result of checking one stored profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionVerification {
    /// Version id.
    pub id: String,
    /// `storage.json` exists and parses.
    pub metadata_present: bool,
    /// `version.json` exists.
    pub raw_present: bool,
    /// Raw size matches the envelope.
    pub size_matches: bool,
    /// Raw SHA-256 matches the envelope.
    pub hash_matches: bool,
}

impl VersionVerification {
    /// True when the envelope and the raw document agree.
    pub fn is_valid(&self) -> bool {
        self.metadata_present && self.raw_present && self.size_matches && self.hash_matches
    }
}

/// One entry of a version inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionSummary {
    /// Location of the profile.
    pub location: VersionLocation,
    /// Its envelope.
    pub envelope: VersionEnvelope,
}

/// Everything found under one kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionInventory {
    /// Valid profiles, sorted by loader then id.
    pub versions: Vec<VersionSummary>,
    /// Directories that do not contain a valid envelope.
    pub invalid: Vec<PathBuf>,
}

/// Store a profile, replacing an existing copy atomically.
pub fn store(
    versions_root: impl AsRef<Path>,
    location: &VersionLocation,
    raw: &[u8],
    source: impl Into<String>,
) -> Result<VersionEnvelope, StorageError> {
    let source = source.into();
    if source.is_empty() {
        return Err(StorageError::InvalidPath {
            path: location.id.clone(),
            reason: "version source is empty".to_owned(),
        });
    }

    // reject garbage before it becomes the stored profile, but stay schema-agnostic
    let parsed: serde_json::Value =
        serde_json::from_slice(raw).map_err(|error| StorageError::Corrupt {
            path: PathBuf::from(VERSION_RAW_FILE),
            reason: format!("version document is not valid JSON: {error}"),
        })?;
    if !parsed.is_object() {
        return Err(StorageError::Corrupt {
            path: PathBuf::from(VERSION_RAW_FILE),
            reason: "version document is not a JSON object".to_owned(),
        });
    }

    let directory = location.directory(versions_root)?;
    std::fs::create_dir_all(&directory).map_err(|error| StorageError::io(&directory, error))?;

    let raw_path = directory.join(VERSION_RAW_FILE);
    atomic_write(&raw_path, raw).map_err(StorageError::from)?;

    let hash_hex = hash_reader(HashAlgorithm::Sha256, raw)
        .map_err(|error| StorageError::io(&raw_path, error))?;
    let raw_hash = ContentHash::new(HashAlgorithm::Sha256, hash_hex).map_err(StorageError::from)?;
    let envelope = VersionEnvelope {
        schema_version: VERSION_ENVELOPE_SCHEMA,
        id: location.id.clone(),
        kind: location.kind,
        loader: location.loader.clone(),
        source,
        stored_at: launcher_utils::now_unix(),
        raw_file: VERSION_RAW_FILE.to_owned(),
        raw_size: raw.len() as u64,
        raw_hash,
    };

    let meta_path = directory.join(VERSION_META_FILE);
    if let Err(error) = atomic_write_json(&meta_path, &envelope) {
        // without the envelope the raw file is an orphan; drop it so the next
        // store starts clean instead of leaving a half-profile behind
        let _ = remove_file_retry(&raw_path);
        return Err(StorageError::Config {
            path: meta_path,
            reason: error.to_string(),
        });
    }

    Ok(envelope)
}

/// Read and validate the envelope for one location.
pub fn read_envelope(
    versions_root: impl AsRef<Path>,
    location: &VersionLocation,
) -> Result<VersionEnvelope, StorageError> {
    let directory = location.directory(versions_root)?;
    let path = directory.join(VERSION_META_FILE);
    let envelope: VersionEnvelope = read_json(&path).map_err(|error| StorageError::Corrupt {
        path: path.clone(),
        reason: format!("cannot read version envelope: {error}"),
    })?;
    validate_envelope(location, &envelope)?;
    Ok(envelope)
}

/// Read the untouched upstream JSON.
pub fn read_raw(
    versions_root: impl AsRef<Path>,
    location: &VersionLocation,
) -> Result<Vec<u8>, StorageError> {
    let directory = location.directory(versions_root)?;
    read(directory.join(VERSION_RAW_FILE)).map_err(StorageError::from)
}

/// Read a profile and check that its bytes still match the envelope.
pub fn load(
    versions_root: impl AsRef<Path>,
    location: &VersionLocation,
) -> Result<StoredVersion, StorageError> {
    let envelope = read_envelope(&versions_root, location)?;
    let raw = read_raw(&versions_root, location)?;
    if raw.len() as u64 != envelope.raw_size {
        return Err(StorageError::Corrupt {
            path: location.directory(versions_root)?,
            reason: format!(
                "raw size is {} bytes, envelope says {}",
                raw.len(),
                envelope.raw_size
            ),
        });
    }
    let actual = hash_reader(HashAlgorithm::Sha256, raw.as_slice())
        .map_err(|error| StorageError::io(VERSION_RAW_FILE, error))?;
    if actual != envelope.raw_hash.hex {
        return Err(StorageError::Corrupt {
            path: location.directory(versions_root)?,
            reason: "raw document hash does not match the envelope".to_owned(),
        });
    }
    Ok(StoredVersion { envelope, raw })
}

/// Verify a stored profile without returning the raw bytes.
pub fn verify(
    versions_root: impl AsRef<Path>,
    location: &VersionLocation,
) -> Result<VersionVerification, StorageError> {
    let root = versions_root.as_ref();
    let directory = location.directory(root)?;
    let meta_path = directory.join(VERSION_META_FILE);
    let raw_path = directory.join(VERSION_RAW_FILE);

    let mut verification = VersionVerification {
        id: location.id.clone(),
        metadata_present: false,
        raw_present: false,
        size_matches: false,
        hash_matches: false,
    };

    let envelope = match read_json::<VersionEnvelope>(&meta_path) {
        Ok(envelope) => {
            validate_envelope(location, &envelope)?;
            verification.metadata_present = true;
            envelope
        }
        Err(UtilsError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(verification);
        }
        Err(error) => {
            return Err(StorageError::Corrupt {
                path: meta_path,
                reason: format!("cannot read version envelope: {error}"),
            });
        }
    };

    let metadata = match std::fs::metadata(&raw_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(verification),
        Err(error) => return Err(StorageError::io(&raw_path, error)),
    };
    verification.raw_present = true;
    verification.size_matches = metadata.len() == envelope.raw_size;
    if verification.size_matches {
        let actual = launcher_utils::hash_file(HashAlgorithm::Sha256, &raw_path)
            .map_err(StorageError::from)?;
        verification.hash_matches = actual == envelope.raw_hash.hex;
    }
    Ok(verification)
}

/// List every valid profile of one kind.
pub fn list(
    versions_root: impl AsRef<Path>,
    kind: VersionKind,
) -> Result<VersionInventory, StorageError> {
    let root = versions_root.as_ref();
    let mut versions = Vec::new();
    let mut invalid = Vec::new();

    match kind {
        VersionKind::Vanilla => {
            let base = root.join(kind.as_str());
            let Some(entries) = read_dir(&base)? else {
                return Ok(VersionInventory { versions, invalid });
            };
            for directory in entries {
                match VersionLocation::vanilla(name_of(&directory)?) {
                    Ok(location) => collect(root, location, &mut versions, &mut invalid)?,
                    Err(_) => invalid.push(directory),
                }
            }
        }
        VersionKind::Derived => {
            let base = root.join(kind.as_str());
            let Some(loaders) = read_dir(&base)? else {
                return Ok(VersionInventory { versions, invalid });
            };
            for loader_dir in loaders {
                let loader = match loader_dir.file_name().and_then(|name| name.to_str()) {
                    Some(loader) => loader.to_owned(),
                    None => {
                        invalid.push(loader_dir);
                        continue;
                    }
                };
                let Some(entries) = read_dir(&loader_dir)? else {
                    continue;
                };
                for directory in entries {
                    let id = match directory.file_name().and_then(|name| name.to_str()) {
                        Some(id) => id.to_owned(),
                        None => {
                            invalid.push(directory);
                            continue;
                        }
                    };
                    match VersionLocation::derived(loader.clone(), id) {
                        Ok(location) => collect(root, location, &mut versions, &mut invalid)?,
                        Err(_) => invalid.push(directory),
                    }
                }
            }
        }
    }

    versions.sort_by(|left, right| {
        left.location
            .loader
            .cmp(&right.location.loader)
            .then_with(|| left.location.id.cmp(&right.location.id))
    });
    invalid.sort();
    Ok(VersionInventory { versions, invalid })
}

/// Remove one stored profile. Returns `false` when it was not there.
pub fn remove(
    versions_root: impl AsRef<Path>,
    location: &VersionLocation,
) -> Result<bool, StorageError> {
    let directory = location.directory(versions_root)?;
    match std::fs::metadata(&directory) {
        Ok(_) => {
            remove_dir_all_retry(&directory).map_err(StorageError::from)?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(StorageError::io(&directory, error)),
    }
}

fn collect(
    root: &Path,
    location: VersionLocation,
    versions: &mut Vec<VersionSummary>,
    invalid: &mut Vec<PathBuf>,
) -> Result<(), StorageError> {
    let directory = location.directory(root)?;
    let meta_path = directory.join(VERSION_META_FILE);
    let raw_path = directory.join(VERSION_RAW_FILE);
    if !raw_path.is_file() {
        invalid.push(directory);
        return Ok(());
    }
    match read_json::<VersionEnvelope>(&meta_path) {
        Ok(envelope) => match validate_envelope(&location, &envelope) {
            Ok(()) => versions.push(VersionSummary { location, envelope }),
            Err(_) => invalid.push(directory),
        },
        Err(_) => invalid.push(directory),
    }
    Ok(())
}

fn validate_envelope(
    location: &VersionLocation,
    envelope: &VersionEnvelope,
) -> Result<(), StorageError> {
    if envelope.schema_version > VERSION_ENVELOPE_SCHEMA {
        return Err(StorageError::Corrupt {
            path: PathBuf::from(VERSION_META_FILE),
            reason: format!(
                "envelope schema {} is newer than {}",
                envelope.schema_version, VERSION_ENVELOPE_SCHEMA
            ),
        });
    }
    if envelope.id != location.id
        || envelope.kind != location.kind
        || envelope.loader != location.loader
    {
        return Err(StorageError::Corrupt {
            path: PathBuf::from(VERSION_META_FILE),
            reason: "envelope identity does not match its location".to_owned(),
        });
    }
    if envelope.raw_file != VERSION_RAW_FILE {
        return Err(StorageError::Corrupt {
            path: PathBuf::from(VERSION_META_FILE),
            reason: format!("unexpected raw file name `{}`", envelope.raw_file),
        });
    }
    Ok(())
}

fn read_dir(path: &Path) -> Result<Option<Vec<PathBuf>>, StorageError> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StorageError::io(path, error)),
    };
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| StorageError::io(path, error))?;
        let file_type = entry
            .file_type()
            .map_err(|error| StorageError::io(entry.path(), error))?;
        if file_type.is_dir() {
            directories.push(entry.path());
        }
    }
    Ok(Some(directories))
}

fn name_of(path: &Path) -> Result<String, StorageError> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(|| StorageError::InvalidPath {
            path: path.display().to_string(),
            reason: "version directory name is not valid UTF-8".to_owned(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VANILLA: &[u8] = br#"{"id":"1.21.1","mainClass":"net.minecraft.client.main.Main"}"#;
    const DERIVED: &[u8] = br#"{"id":"fabric-loader-0.16.9","inheritsFrom":"1.21.1"}"#;

    #[test]
    fn vanilla_store_read_and_verify() {
        let dir = tempfile::tempdir().expect("tempdir");
        let location = VersionLocation::vanilla("1.21.1").expect("location");
        let envelope = store(dir.path(), &location, VANILLA, "mojang").expect("store");

        assert_eq!(envelope.id, "1.21.1");
        assert_eq!(envelope.kind, VersionKind::Vanilla);
        assert!(envelope.loader.is_none());
        assert_eq!(envelope.raw_size, VANILLA.len() as u64);

        let stored = load(dir.path(), &location).expect("load");
        assert_eq!(stored.raw, VANILLA);
        assert_eq!(stored.envelope, envelope);
        assert!(verify(dir.path(), &location).expect("verify").is_valid());
    }

    #[test]
    fn derived_profiles_live_under_their_loader() {
        let dir = tempfile::tempdir().expect("tempdir");
        let location =
            VersionLocation::derived("fabric", "fabric-loader-0.16.9").expect("location");
        store(dir.path(), &location, DERIVED, "fabric").expect("store");

        assert!(
            dir.path()
                .join("derived/fabric/fabric-loader-0.16.9/version.json")
                .is_file()
        );
        assert_eq!(read_raw(dir.path(), &location).expect("raw"), DERIVED);
        assert_eq!(
            location
                .relative_directory()
                .expect("relative")
                .to_string_lossy()
                .replace('\\', "/"),
            "derived/fabric/fabric-loader-0.16.9"
        );
    }

    #[test]
    fn list_enumerates_both_kinds_and_flags_broken_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        store(
            dir.path(),
            &VersionLocation::vanilla("1.21.1").expect("id"),
            VANILLA,
            "mojang",
        )
        .expect("store vanilla");
        store(
            dir.path(),
            &VersionLocation::derived("quilt", "quilt-loader-1").expect("id"),
            DERIVED,
            "quilt",
        )
        .expect("store derived");

        std::fs::create_dir_all(dir.path().join("vanilla/broken")).expect("mkdir");

        let vanilla = list(dir.path(), VersionKind::Vanilla).expect("list vanilla");
        assert_eq!(vanilla.versions.len(), 1);
        assert_eq!(vanilla.invalid.len(), 1);

        let derived = list(dir.path(), VersionKind::Derived).expect("list derived");
        assert_eq!(derived.versions.len(), 1);
        assert_eq!(
            derived.versions[0].location.loader.as_deref(),
            Some("quilt")
        );
    }

    #[test]
    fn corrupt_raw_document_is_detected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let location = VersionLocation::vanilla("1.21.1").expect("location");
        store(dir.path(), &location, VANILLA, "mojang").expect("store");

        std::fs::write(
            dir.path().join("vanilla/1.21.1/version.json"),
            b"{\"id\":\"tampered\"}",
        )
        .expect("tamper");
        assert!(load(dir.path(), &location).is_err());
        let verification = verify(dir.path(), &location).expect("verify");
        assert!(verification.metadata_present);
        assert!(verification.raw_present);
        assert!(!verification.is_valid());
    }

    #[test]
    fn invalid_documents_ids_and_sources_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let location = VersionLocation::vanilla("1.21.1").expect("location");

        assert!(store(dir.path(), &location, b"not json", "mojang").is_err());
        assert!(store(dir.path(), &location, b"[]", "mojang").is_err());
        assert!(store(dir.path(), &location, VANILLA, "").is_err());

        assert!(VersionLocation::vanilla("../escape").is_err());
        assert!(VersionLocation::derived("../fabric", "1").is_err());
        assert!(VersionLocation::derived("fabric", "a/b").is_err());
    }

    #[test]
    fn store_replaces_atomically_and_remove_is_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let location = VersionLocation::vanilla("1.21.1").expect("location");
        store(dir.path(), &location, VANILLA, "mojang").expect("first");
        store(dir.path(), &location, DERIVED, "mojang").expect("second");
        assert_eq!(read_raw(dir.path(), &location).expect("raw"), DERIVED);

        assert!(remove(dir.path(), &location).expect("remove"));
        assert!(!remove(dir.path(), &location).expect("remove again"));
        assert!(!dir.path().join("vanilla/1.21.1").exists());
    }
}
