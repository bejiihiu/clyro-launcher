//! On-disk layout rules for every storage category.
//!
//! The layout is deliberately boring: each category has one relative subpath
//! under a root, and every concrete path is built by joining a trusted root with
//! a relative path through [`launcher_utils::safe_join`]. Nothing here accepts a
//! caller-provided absolute path, so a hostile maven coordinate or version id
//! cannot escape the category root.
//!
//! ```text
//! <data root>/
//!   instances/
//!   storage/objects/<sha256|sha1>/<first2>/<rest>
//!   storage/assets/objects/<first2>/<full sha1>
//!   storage/assets/indexes/<index>.json
//!   storage/libraries/<group dirs>/<artifact>/<version>/<file>
//!   storage/versions/vanilla/<id>/
//!   storage/versions/derived/<id>/
//!   storage/runtimes/<os>-<arch>/java-<major>/
//!   storage/natives/<instance>/<launch>/
//!   storage/metadata/
//!   storage/installers/
//!   downloads/
//!   backups/
//!   cache/
//! ```

use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use launcher_core::InstanceId;
use launcher_utils::{ContentHash, HashAlgorithm, safe_join, validate_relative_path};
use serde::{Deserialize, Serialize};

use crate::error::StorageError;
use crate::roots::StorageRoot;
use launcher_db::StorageCategory;

/// File name of the persistence config inside the data root.
pub const STORAGE_CONFIG_FILE: &str = "storage.json";

/// Relative subpath for one category under a data root.
///
/// Objects, assets, libraries, versions, runtimes, natives, metadata and
/// installers share the `storage/` parent; instances, downloads, backups and
/// cache sit directly under the data root.
pub const fn category_subpath(category: StorageCategory) -> &'static str {
    match category {
        StorageCategory::Instances => "instances",
        StorageCategory::Objects => "storage/objects",
        StorageCategory::Assets => "storage/assets",
        StorageCategory::Libraries => "storage/libraries",
        StorageCategory::Versions => "storage/versions",
        StorageCategory::Runtimes => "storage/runtimes",
        StorageCategory::Natives => "storage/natives",
        StorageCategory::Metadata => "storage/metadata",
        StorageCategory::Installers => "storage/installers",
        StorageCategory::Downloads => "downloads",
        StorageCategory::Backups => "backups",
        StorageCategory::Cache => "cache",
    }
}

/// A data-root-relative default layout.
///
/// The manager does not require this exact layout: a root can point anywhere.
/// This type only builds the default root set and gives callers a single place
/// to ask where a category would live by default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageLayout {
    data_root: PathBuf,
}

impl StorageLayout {
    /// Wrap a data root.
    ///
    /// The root must be absolute and non-empty; relative roots would make
    /// every later path depend on the process working directory.
    pub fn new(data_root: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let data_root = data_root.into();
        if data_root.as_os_str().is_empty() {
            return Err(StorageError::InvalidRoot {
                root: String::new(),
                reason: "data root is empty".to_owned(),
            });
        }
        if !data_root.is_absolute() {
            return Err(StorageError::InvalidRoot {
                root: data_root.display().to_string(),
                reason: "data root must be absolute".to_owned(),
            });
        }
        Ok(Self { data_root })
    }

    /// The wrapped data root.
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    /// Default absolute directory for one category.
    pub fn category_path(&self, category: StorageCategory) -> Result<PathBuf, StorageError> {
        join(&self.data_root, Path::new(category_subpath(category)))
    }

    /// One default root per category, all at priority zero.
    pub fn default_roots(&self) -> Result<Vec<StorageRoot>, StorageError> {
        let mut roots = Vec::with_capacity(StorageCategory::ALL.len());
        for category in StorageCategory::ALL {
            roots.push(StorageRoot::new(
                format!("default-{}", category.as_str()),
                format!("Default {}", display_name(*category)),
                self.category_path(*category)?,
                *category,
                0,
            )?);
        }
        Ok(roots)
    }
}

const fn display_name(category: StorageCategory) -> &'static str {
    match category {
        StorageCategory::Instances => "Instances",
        StorageCategory::Objects => "Objects",
        StorageCategory::Assets => "Assets",
        StorageCategory::Libraries => "Libraries",
        StorageCategory::Versions => "Versions",
        StorageCategory::Runtimes => "Runtimes",
        StorageCategory::Natives => "Natives",
        StorageCategory::Metadata => "Metadata",
        StorageCategory::Installers => "Installers",
        StorageCategory::Downloads => "Downloads",
        StorageCategory::Backups => "Backups",
        StorageCategory::Cache => "Cache",
    }
}

/// Where a Minecraft version profile lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionKind {
    /// Mojang's own version JSON and client jar.
    Vanilla,
    /// A loader profile derived from a vanilla version.
    Derived,
}

impl VersionKind {
    /// Stable directory name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vanilla => "vanilla",
            Self::Derived => "derived",
        }
    }
}

/// A maven coordinate, reduced to the pieces the storage layout needs.
///
/// The resolver crate has its own richer coordinate type; this one exists so
/// storage can build library paths without depending upward on the resolver.
/// Group ids use dots (`com.example`), which become nested directories.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MavenCoordinate {
    group: String,
    artifact: String,
    version: String,
    classifier: Option<String>,
    extension: String,
}

impl MavenCoordinate {
    /// Build a `jar` coordinate.
    pub fn new(
        group: impl Into<String>,
        artifact: impl Into<String>,
        version: impl Into<String>,
    ) -> Result<Self, StorageError> {
        let coordinate = Self {
            group: group.into(),
            artifact: artifact.into(),
            version: version.into(),
            classifier: None,
            extension: "jar".to_owned(),
        };
        coordinate.validate()?;
        Ok(coordinate)
    }

    /// Set the classifier (`natives-windows`, `sources`, ...).
    pub fn with_classifier(mut self, classifier: impl Into<String>) -> Result<Self, StorageError> {
        self.classifier = Some(classifier.into());
        self.validate()?;
        Ok(self)
    }

    /// Replace the file extension (defaults to `jar`).
    pub fn with_extension(mut self, extension: impl Into<String>) -> Result<Self, StorageError> {
        self.extension = extension.into();
        self.validate()?;
        Ok(self)
    }

    /// Maven group id (`com.example`).
    pub fn group(&self) -> &str {
        &self.group
    }

    /// Artifact id.
    pub fn artifact(&self) -> &str {
        &self.artifact
    }

    /// Version string.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Optional classifier.
    pub fn classifier(&self) -> Option<&str> {
        self.classifier.as_deref()
    }

    /// File extension without the leading dot.
    pub fn extension(&self) -> &str {
        &self.extension
    }

    /// Validate every component as a single portable path segment.
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.group.is_empty() {
            return invalid_coordinate("group id is empty");
        }
        for segment in self.group.split('.') {
            validate_segment("group", segment)?;
        }
        validate_segment("artifact", &self.artifact)?;
        validate_segment("version", &self.version)?;
        if let Some(classifier) = &self.classifier {
            validate_segment("classifier", classifier)?;
        }
        validate_segment("extension", &self.extension)?;
        Ok(())
    }

    /// Path relative to the libraries category root.
    pub fn relative_path(&self) -> Result<PathBuf, StorageError> {
        self.validate()?;
        let mut path = PathBuf::new();
        for segment in self.group.split('.') {
            path.push(segment);
        }
        path.push(&self.artifact);
        path.push(&self.version);
        path.push(self.file_name());
        normalize(&path)
    }

    /// File name inside the version directory.
    pub fn file_name(&self) -> String {
        let classifier = match &self.classifier {
            Some(value) => format!("-{value}"),
            None => String::new(),
        };
        format!(
            "{}-{}{}.{}",
            self.artifact, self.version, classifier, self.extension
        )
    }
}

impl FromStr for MavenCoordinate {
    type Err = StorageError;

    /// Parse `group:artifact:version[:classifier][@extension]`.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (body, extension) = match value.rsplit_once('@') {
            Some((body, extension)) => (body, Some(extension)),
            None => (value, None),
        };
        let parts: Vec<&str> = body.split(':').collect();
        let (group, artifact, version, classifier) = match parts.as_slice() {
            [group, artifact, version] => (*group, *artifact, *version, None),
            [group, artifact, version, classifier] => {
                (*group, *artifact, *version, Some(*classifier))
            }
            _ => return invalid_coordinate("expected group:artifact:version[:classifier]"),
        };

        let mut coordinate = Self::new(group, artifact, version)?;
        if let Some(classifier) = classifier {
            coordinate = coordinate.with_classifier(classifier)?;
        }
        if let Some(extension) = extension {
            coordinate = coordinate.with_extension(extension)?;
        }
        Ok(coordinate)
    }
}

fn invalid_coordinate<T>(reason: &str) -> Result<T, StorageError> {
    Err(StorageError::InvalidPath {
        path: "maven coordinate".to_owned(),
        reason: reason.to_owned(),
    })
}

fn validate_segment(label: &str, value: &str) -> Result<(), StorageError> {
    if value.is_empty() {
        return Err(StorageError::InvalidPath {
            path: label.to_owned(),
            reason: "component is empty".to_owned(),
        });
    }
    if value.contains(['/', '\\']) {
        return Err(StorageError::InvalidPath {
            path: value.to_owned(),
            reason: format!("{label} may not contain path separators"),
        });
    }
    validate_relative_path(Path::new(value)).map_err(|error| StorageError::InvalidPath {
        path: value.to_owned(),
        reason: error.to_string(),
    })
}

/// Path of an object relative to its `objects` category root.
///
/// Sharding uses two hex characters, so a directory never holds more than 256
/// entries even when the store grows into the hundreds of thousands.
pub fn object_relative_path(hash: &ContentHash) -> Result<PathBuf, StorageError> {
    validate_hash(hash)?;
    let body = &hash.hex;
    let first = &body[..2];
    let rest = &body[2..];
    normalize(&Path::new(hash.algorithm.as_str()).join(first).join(rest))
}

/// Absolute object path under an `objects` category root.
pub fn object_path(
    category_root: impl AsRef<Path>,
    hash: &ContentHash,
) -> Result<PathBuf, StorageError> {
    join(category_root.as_ref(), &object_relative_path(hash)?)
}

/// Path of an asset object relative to its `assets` category root.
///
/// Minecraft names the object file with the full digest and only shards the
/// directory by the first two characters: `objects/<2>/<full hash>`. Use the
/// full hash here; the installer and the game agree on it.
pub fn asset_relative_path(hash: &ContentHash) -> Result<PathBuf, StorageError> {
    validate_hash(hash)?;
    let first = &hash.hex[..2];
    normalize(&Path::new("objects").join(first).join(&hash.hex))
}

/// Absolute asset object path under an `assets` category root.
pub fn asset_path(
    category_root: impl AsRef<Path>,
    hash: &ContentHash,
) -> Result<PathBuf, StorageError> {
    join(category_root.as_ref(), &asset_relative_path(hash)?)
}

/// Relative path of an asset index (`indexes/<id>.json`).
pub fn asset_index_relative_path(index_id: &str) -> Result<PathBuf, StorageError> {
    validate_segment("asset index", index_id)?;
    normalize(&Path::new("indexes").join(format!("{index_id}.json")))
}

/// Absolute asset index path under an `assets` category root.
pub fn asset_index_path(
    category_root: impl AsRef<Path>,
    index_id: &str,
) -> Result<PathBuf, StorageError> {
    join(
        category_root.as_ref(),
        &asset_index_relative_path(index_id)?,
    )
}

/// Relative library directory path (`<group dirs>/<artifact>/<version>`).
pub fn library_relative_path(coordinate: &MavenCoordinate) -> Result<PathBuf, StorageError> {
    let file = coordinate.relative_path()?;
    let parent = file.parent().ok_or_else(|| StorageError::InvalidPath {
        path: file.display().to_string(),
        reason: "library path has no parent".to_owned(),
    })?;
    normalize(parent)
}

/// Absolute library file path under a `libraries` category root.
pub fn library_path(
    category_root: impl AsRef<Path>,
    coordinate: &MavenCoordinate,
) -> Result<PathBuf, StorageError> {
    join(category_root.as_ref(), &coordinate.relative_path()?)
}

/// Relative path of a version profile.
pub fn version_relative_path(kind: VersionKind, version_id: &str) -> Result<PathBuf, StorageError> {
    validate_segment("version id", version_id)?;
    normalize(&Path::new(kind.as_str()).join(version_id))
}

/// Relative path of a derived loader profile (`derived/<loader>/<id>`).
pub fn derived_version_relative_path(
    loader: &str,
    version_id: &str,
) -> Result<PathBuf, StorageError> {
    validate_segment("loader", loader)?;
    validate_segment("version id", version_id)?;
    normalize(&Path::new("derived").join(loader).join(version_id))
}

/// Absolute version profile directory under a `versions` category root.
pub fn version_path(
    category_root: impl AsRef<Path>,
    kind: VersionKind,
    version_id: &str,
) -> Result<PathBuf, StorageError> {
    join(
        category_root.as_ref(),
        &version_relative_path(kind, version_id)?,
    )
}

/// Absolute derived loader profile under a `versions` category root.
pub fn derived_version_path(
    category_root: impl AsRef<Path>,
    loader: &str,
    version_id: &str,
) -> Result<PathBuf, StorageError> {
    join(
        category_root.as_ref(),
        &derived_version_relative_path(loader, version_id)?,
    )
}

/// Build the `<os>-<arch>` platform directory name (`windows-x64`).
pub fn runtime_platform(os: &str, arch: &str) -> Result<String, StorageError> {
    validate_segment("os", os)?;
    validate_segment("arch", arch)?;
    Ok(format!("{os}-{arch}"))
}

/// Relative runtime path (`<os>-<arch>/java-<major>`).
pub fn runtime_relative_path(os_arch: &str, java_major: u32) -> Result<PathBuf, StorageError> {
    validate_segment("runtime platform", os_arch)?;
    if java_major == 0 {
        return Err(StorageError::InvalidPath {
            path: "java-0".to_owned(),
            reason: "java major version must be positive".to_owned(),
        });
    }
    normalize(&Path::new(os_arch).join(format!("java-{java_major}")))
}

/// Absolute runtime directory under a `runtimes` category root.
pub fn runtime_path(
    category_root: impl AsRef<Path>,
    os_arch: &str,
    java_major: u32,
) -> Result<PathBuf, StorageError> {
    join(
        category_root.as_ref(),
        &runtime_relative_path(os_arch, java_major)?,
    )
}

/// Relative per-launch natives directory (`<instance>/<launch>`).
///
/// Natives are never shared between launches: two instances (or two launches
/// of the same instance) must not write to the same mutable directory.
pub fn natives_relative_path(
    instance: &InstanceId,
    launch_id: &str,
) -> Result<PathBuf, StorageError> {
    validate_segment("launch id", launch_id)?;
    normalize(&Path::new(instance.as_str()).join(launch_id))
}

/// Absolute per-launch natives directory under a `natives` category root.
pub fn natives_launch_dir(
    category_root: impl AsRef<Path>,
    instance: &InstanceId,
    launch_id: &str,
) -> Result<PathBuf, StorageError> {
    join(
        category_root.as_ref(),
        &natives_relative_path(instance, launch_id)?,
    )
}

/// Relative instance directory (`<id>`).
pub fn instance_relative_path(instance: &InstanceId) -> Result<PathBuf, StorageError> {
    normalize(Path::new(instance.as_str()))
}

/// Absolute instance directory under an `instances` category root.
pub fn instance_path(
    category_root: impl AsRef<Path>,
    instance: &InstanceId,
) -> Result<PathBuf, StorageError> {
    join(category_root.as_ref(), &instance_relative_path(instance)?)
}

/// Join a trusted root with a pre-validated relative path.
fn join(root: &Path, relative: &Path) -> Result<PathBuf, StorageError> {
    safe_join(root, relative).map_err(|error| StorageError::InvalidPath {
        path: relative.display().to_string(),
        reason: error.to_string(),
    })
}

/// Re-run the relative-path gate on a path we just assembled ourselves.
fn normalize(path: &Path) -> Result<PathBuf, StorageError> {
    validate_relative_path(path).map_err(|error| StorageError::InvalidPath {
        path: path.display().to_string(),
        reason: error.to_string(),
    })?;

    // safe_join also rejects `.` components; rebuilding from components keeps
    // the result normalized without another filesystem call.
    let mut normalized = PathBuf::new();
    for component in path.components() {
        if let Component::Normal(part) = component {
            normalized.push(part);
        }
    }
    Ok(normalized)
}

fn validate_hash(hash: &ContentHash) -> Result<(), StorageError> {
    hash.validate().map_err(|error| StorageError::InvalidPath {
        path: hash.to_string(),
        reason: error.to_string(),
    })?;
    if !matches!(hash.algorithm, HashAlgorithm::Sha1 | HashAlgorithm::Sha256) {
        return Err(StorageError::UnsupportedHashAlgorithm {
            algorithm: hash.algorithm.as_str().to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_utils::HashAlgorithm;

    const SHA256_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const SHA1_ABC: &str = "a9993e364706816aba3e25717850c26c9cd0d89d";

    fn hash(algorithm: HashAlgorithm, hex: &str) -> ContentHash {
        ContentHash::new(algorithm, hex).expect("valid hash")
    }

    #[test]
    fn default_layout_covers_every_category() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = StorageLayout::new(dir.path()).expect("layout");
        let roots = layout.default_roots().expect("roots");

        assert_eq!(roots.len(), StorageCategory::ALL.len());
        for category in StorageCategory::ALL {
            let root = roots
                .iter()
                .find(|root| root.category == *category)
                .expect("one root per category");
            assert_eq!(
                root.path,
                layout.category_path(*category).expect("category path")
            );
        }
        assert!(
            layout
                .category_path(StorageCategory::Objects)
                .expect("objects")
                .ends_with("storage/objects")
        );
    }

    #[test]
    fn object_shard_uses_algorithm_then_two_hex_chars() {
        let relative =
            object_relative_path(&hash(HashAlgorithm::Sha256, SHA256_ABC)).expect("relative");
        assert_eq!(
            relative,
            PathBuf::from(
                "sha256/ba/7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            )
        );
    }

    #[test]
    fn sha1_objects_keep_their_own_algorithm_directory() {
        let relative =
            object_relative_path(&hash(HashAlgorithm::Sha1, SHA1_ABC)).expect("relative");
        assert!(relative.starts_with("sha1/a9"));
    }

    #[test]
    fn asset_and_index_paths_are_under_the_assets_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let path = asset_path(root, &hash(HashAlgorithm::Sha256, SHA256_ABC)).expect("asset");
        assert_eq!(
            path,
            root.join(
                "objects/ba/ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            )
        );

        let index = asset_index_path(root, "1.21").expect("index");
        assert_eq!(index, root.join("indexes/1.21.json"));
    }

    #[test]
    fn maven_paths_match_the_repository_layout() {
        let coordinate = MavenCoordinate::new("com.example", "lib", "1.2.3").expect("coordinate");
        assert_eq!(
            coordinate.relative_path().expect("path"),
            PathBuf::from("com/example/lib/1.2.3/lib-1.2.3.jar")
        );

        let classifier = coordinate
            .with_classifier("natives-windows")
            .expect("classifier");
        assert_eq!(
            classifier.relative_path().expect("path"),
            PathBuf::from("com/example/lib/1.2.3/lib-1.2.3-natives-windows.jar")
        );
        assert_eq!(classifier.file_name(), "lib-1.2.3-natives-windows.jar");
    }

    #[test]
    fn maven_coordinate_parses_and_round_trips() {
        let coordinate: MavenCoordinate = "net.fabricmc:fabric-loader:0.16.9@jar"
            .parse()
            .expect("parse");
        assert_eq!(coordinate.group(), "net.fabricmc");
        assert_eq!(coordinate.version(), "0.16.9");
        assert_eq!(
            coordinate.relative_path().expect("path"),
            PathBuf::from("net/fabricmc/fabric-loader/0.16.9/fabric-loader-0.16.9.jar")
        );

        let classifier: MavenCoordinate = "org.lwjgl:lwjgl:3.3.3:natives-windows"
            .parse()
            .expect("parse");
        assert_eq!(classifier.classifier(), Some("natives-windows"));
    }

    #[test]
    fn version_and_runtime_paths_are_predictable() {
        assert_eq!(
            version_relative_path(VersionKind::Vanilla, "1.21.1").expect("path"),
            PathBuf::from("vanilla/1.21.1")
        );
        assert_eq!(
            derived_version_relative_path("fabric", "fabric-loader-0.16.9").expect("path"),
            PathBuf::from("derived/fabric/fabric-loader-0.16.9")
        );
        assert_eq!(
            runtime_relative_path("windows-x64", 21).expect("path"),
            PathBuf::from("windows-x64/java-21")
        );
        assert_eq!(
            runtime_platform("macos", "arm64").expect("platform"),
            "macos-arm64"
        );
    }

    #[test]
    fn natives_are_isolated_per_instance_and_launch() {
        let instance = InstanceId::parse("survival").expect("id");
        assert_eq!(
            natives_relative_path(&instance, "launch-1").expect("path"),
            PathBuf::from("survival/launch-1")
        );
        assert!(
            natives_relative_path(&instance, "../other").is_err(),
            "launch ids must not traverse"
        );
    }

    #[test]
    fn hostile_coordinates_and_versions_are_rejected() {
        assert!(MavenCoordinate::new("..", "lib", "1").is_err());
        assert!(MavenCoordinate::new("com/example", "lib", "1").is_err());
        assert!(MavenCoordinate::new("com.example", "../lib", "1").is_err());
        assert!(MavenCoordinate::new("com.example", "lib", "..").is_err());
        assert!(
            MavenCoordinate::new("com.example", "lib", "1")
                .expect("base")
                .with_classifier("a/b")
                .is_err()
        );
        assert!(
            MavenCoordinate::new("com.example", "lib", "1")
                .expect("base")
                .with_extension("")
                .is_err()
        );

        assert!(version_relative_path(VersionKind::Vanilla, "../x").is_err());
        assert!(derived_version_relative_path("../fabric", "1").is_err());
        assert!(runtime_relative_path("../windows", 21).is_err());
        assert!(runtime_relative_path("windows-x64", 0).is_err());
        assert!(asset_index_relative_path("../index").is_err());
    }

    #[test]
    fn relative_data_root_is_rejected() {
        assert!(StorageLayout::new("relative/root").is_err());
        assert!(StorageLayout::new("").is_err());
    }
}
