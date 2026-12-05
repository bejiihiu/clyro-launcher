//! Deterministic repository tree for a published pack.
//!
//! Layout is a pure function of the plan plus the bytes it points at. Every path
//! is sorted, every payload is re-hashed before it is written, and nothing is
//! invented: a Final lock's embedded objects must exist, and an override's size
//! and SHA-256 must match the lock entry.
//!
//! The generated tree follows the repository shape in the pack format: two
//! documents at the root, documentation, override layers split by environment,
//! embedded objects under `files/sha256`, and an immutable release descriptor
//! under `releases/`. Channel pointers are added by the publisher because they
//! need the existing repository state.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use launcher_utils::{HashAlgorithm, hash_reader};
use pack_core::io;
use repository_api::{FileChange, validate_repository_path};
use serde::{Deserialize, Serialize};

use crate::error::{PublishError, PublishResult};
use crate::plan::{Payload, PayloadKind, PublishPlan};

/// Default per-file ceiling for anything layout copies into the repository.
pub const DEFAULT_MAX_REPOSITORY_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Default total ceiling for one publish's file set.
pub const DEFAULT_MAX_REPOSITORY_TOTAL_BYTES: u64 = 200 * 1024 * 1024;

/// Text overrides supplied by the caller. Missing values get a deterministic
/// generated document.
#[derive(Clone, Debug, Default)]
pub struct LayoutOptions {
    /// Full README.md body.
    pub readme: Option<String>,
    /// Full CHANGELOG.md body.
    pub changelog: Option<String>,
    /// Full LICENSE body. When absent the SPDX id is written with a short note.
    pub license_text: Option<String>,
    /// Largest file the layout will read.
    pub max_file_bytes: u64,
    /// Largest total file set the layout will build.
    pub max_total_bytes: u64,
}

impl LayoutOptions {
    /// Options with the default size ceilings.
    pub fn new() -> Self {
        Self {
            readme: None,
            changelog: None,
            license_text: None,
            max_file_bytes: DEFAULT_MAX_REPOSITORY_FILE_BYTES,
            max_total_bytes: DEFAULT_MAX_REPOSITORY_TOTAL_BYTES,
        }
    }
}

/// A generated tree plus the deletions that clean up a previous release.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LayoutTree {
    /// Files to write.
    pub files: Vec<FileChange>,
    /// Repository-relative paths to remove.
    pub deletions: Vec<PathBuf>,
}

/// Path prefixes a publish wholly owns, and therefore may prune.
///
/// Documentation, the icon and the two pack documents are never in this set:
/// they can be updated, but a publish must not remove them.
pub fn is_managed_layout_path(path: &str) -> bool {
    let lowered = path.to_ascii_lowercase();
    lowered.starts_with("overrides/")
        || lowered.starts_with("releases/")
        || lowered.starts_with("files/sha256/")
}

/// Compares a new tree with paths from an older release and returns the stale
/// managed files.
///
/// Only paths owned by [`is_managed_layout_path`] are candidates. Unmanaged
/// files (README, LICENSE, pack.toml, random user content) and paths that fail
/// the repository path gate are skipped, so pruning can never remove something a
/// publish does not own.
pub fn plan_deletions(files: &[FileChange], existing: &[String]) -> Vec<PathBuf> {
    let kept: BTreeSet<String> = files
        .iter()
        .map(|file| file.path.to_ascii_lowercase())
        .collect();
    let mut deletions = BTreeSet::new();
    for path in existing {
        if !is_managed_layout_path(path) || validate_repository_path(path).is_err() {
            continue;
        }
        if kept.contains(&path.to_ascii_lowercase()) {
            continue;
        }
        deletions.insert(path.clone());
    }
    deletions.into_iter().map(PathBuf::from).collect()
}

/// Builds the tree and optionally computes stale managed deletions.
///
/// This is the opt-in variant of [`build_layout`]. Passing an empty `existing`
/// list is exactly "no pruning"; callers that do not want deletions should call
/// [`build_layout`] directly.
pub fn build_layout_with_prune(
    plan: &PublishPlan,
    options: &LayoutOptions,
    existing: &[String],
) -> PublishResult<LayoutTree> {
    let files = build_layout(plan, options)?;
    let deletions = plan_deletions(&files, existing);
    Ok(LayoutTree { files, deletions })
}

/// Immutable facts about one published release.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseDescriptor {
    /// Schema version this descriptor was written against.
    pub schema_version: u32,
    /// Pack version.
    pub version: String,
    /// Channel the release belongs to.
    pub channel: String,
    /// Git tag that points at the release.
    pub git_tag: String,
    /// Canonical digest of `pack.lock.json`.
    pub lock_digest: String,
    /// Repository-relative path of the lock.
    pub lock: String,
    /// Number of artifacts in the lock.
    pub artifact_count: usize,
    /// Total installed size in bytes.
    pub size: u64,
    /// Oldest launcher version that understands the lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_launcher_version: Option<String>,
}

/// Builds the complete repository file tree.
pub fn build_layout(plan: &PublishPlan, options: &LayoutOptions) -> PublishResult<Vec<FileChange>> {
    let lock = plan.ensure_ready()?;
    let release = lock
        .release
        .as_ref()
        .ok_or_else(|| PublishError::NotReady {
            detail: "a publishable lock needs a release block".to_owned(),
        })?;
    let digest = release
        .lock_digest
        .as_ref()
        .ok_or_else(|| PublishError::NotReady {
            detail: "the lock has no stamp yet".to_owned(),
        })?;

    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    let manifest_text = io::serialize_manifest(&plan.manifest)?;
    insert_text(&mut files, "pack.toml", manifest_text)?;
    let lock_text = io::serialize_lock(lock)?;
    insert_text(&mut files, "pack.lock.json", lock_text)?;

    let readme = options
        .readme
        .clone()
        .unwrap_or_else(|| generated_readme(plan));
    insert_text(&mut files, "README.md", readme)?;

    let changelog = options
        .changelog
        .clone()
        .unwrap_or_else(|| generated_changelog(plan));
    insert_text(&mut files, "CHANGELOG.md", changelog)?;

    let license = options
        .license_text
        .clone()
        .unwrap_or_else(|| generated_license(plan));
    insert_text(&mut files, "LICENSE", license)?;

    if let Some(icon) = &plan.icon_png {
        insert_bytes(&mut files, "icon.png", icon.clone(), options)?;
    }

    let descriptor = ReleaseDescriptor {
        schema_version: 1,
        version: release.version.to_string(),
        channel: release.channel.as_str().to_owned(),
        git_tag: release
            .git_tag
            .clone()
            .unwrap_or_else(|| format!("v{}", release.version)),
        lock_digest: digest.to_string(),
        lock: "pack.lock.json".to_owned(),
        artifact_count: lock.artifacts.len(),
        size: lock.total_bytes(),
        min_launcher_version: release
            .min_launcher_version
            .as_ref()
            .map(ToString::to_string),
    };
    let descriptor_text =
        serde_json::to_string_pretty(&descriptor).map_err(|error| PublishError::Encode {
            what: "releases/version.json",
            detail: error.to_string(),
        })?;
    insert_text(
        &mut files,
        &format!("releases/{}.json", release.version),
        format!("{descriptor_text}\n"),
    )?;

    for payload in &plan.payloads {
        let bytes = read_payload(payload, options)?;
        let expected = pack_core::ArtifactHashes::from_sha256(payload.sha256.clone());
        verify_payload(payload, &bytes, &expected)?;
        insert_bytes(&mut files, &payload.repo_path, bytes, options)?;
    }

    let mut changes = Vec::with_capacity(files.len());
    let mut seen = BTreeMap::new();
    for (path, bytes) in files {
        validate_repository_path(&path)?;
        let folded = path.to_ascii_lowercase();
        if seen.insert(folded, path.clone()).is_some() {
            return Err(PublishError::Config {
                detail: format!("repository path `{path}` collides case-insensitively"),
            });
        }
        changes.push(FileChange::new(path, bytes));
    }
    Ok(changes)
}

fn read_payload(payload: &Payload, options: &LayoutOptions) -> PublishResult<Vec<u8>> {
    if payload.size > options.max_file_bytes {
        return Err(PublishError::FileTooLarge {
            path: payload.repo_path.clone(),
            size: payload.size,
            limit: options.max_file_bytes,
        });
    }
    fs::read(&payload.source_path).map_err(|source| PublishError::Io {
        path: payload.source_path.clone(),
        source,
    })
}

fn verify_payload(
    payload: &Payload,
    bytes: &[u8],
    expected: &pack_core::ArtifactHashes,
) -> PublishResult<()> {
    if bytes.len() as u64 != payload.size {
        return Err(PublishError::ProviderMismatch {
            path: payload.target.clone(),
            detail: format!(
                "size changed since the scan: {} now vs {} then",
                bytes.len(),
                payload.size
            ),
        });
    }
    let actual = hash_reader(HashAlgorithm::Sha256, bytes).map_err(|source| PublishError::Io {
        path: payload.source_path.clone(),
        source,
    })?;
    let expected_sha = expected.sha256().unwrap_or_default();
    if !launcher_utils::constant_time_eq_hex(&actual, expected_sha) {
        return Err(PublishError::ProviderMismatch {
            path: payload.target.clone(),
            detail: "SHA-256 changed since the scan".to_owned(),
        });
    }
    if payload.kind == PayloadKind::Embedded
        && payload.repo_path != format!("files/sha256/{actual}")
    {
        return Err(PublishError::Config {
            detail: format!(
                "embedded payload `{}` does not use its content digest as the path",
                payload.target
            ),
        });
    }
    Ok(())
}

fn insert_text(
    files: &mut BTreeMap<String, Vec<u8>>,
    path: &str,
    text: String,
) -> PublishResult<()> {
    if let Some(secret) = contains_secret(text.as_bytes()) {
        return Err(PublishError::SecretDetected {
            path: path.to_owned(),
            detail: secret.to_owned(),
        });
    }
    let mut bytes = text.into_bytes();
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    files.insert(path.to_owned(), bytes);
    Ok(())
}

fn insert_bytes(
    files: &mut BTreeMap<String, Vec<u8>>,
    path: &str,
    bytes: Vec<u8>,
    options: &LayoutOptions,
) -> PublishResult<()> {
    if let Some(secret) = contains_secret(&bytes) {
        return Err(PublishError::SecretDetected {
            path: path.to_owned(),
            detail: secret.to_owned(),
        });
    }
    if bytes.len() as u64 > options.max_file_bytes {
        return Err(PublishError::FileTooLarge {
            path: path.to_owned(),
            size: bytes.len() as u64,
            limit: options.max_file_bytes,
        });
    }
    let current: u64 = files.values().map(|value| value.len() as u64).sum();
    if current.saturating_add(bytes.len() as u64) > options.max_total_bytes {
        return Err(PublishError::TotalTooLarge {
            size: current.saturating_add(bytes.len() as u64),
            limit: options.max_total_bytes,
        });
    }
    if let Some(existing) = files.get(path) {
        if existing != &bytes {
            return Err(PublishError::Config {
                detail: format!("two payloads want different bytes at `{path}`"),
            });
        }
        return Ok(());
    }
    files.insert(path.to_owned(), bytes);
    Ok(())
}

/// Looks for high-confidence secret shapes before bytes reach a public repository.
///
/// This is intentionally narrow: a pack may legitimately contain the word
/// "password" in a config comment, so only a non-empty assignment or a private-key
/// header is rejected.
pub fn contains_secret(bytes: &[u8]) -> Option<&'static str> {
    const SENSITIVE_KEYS: &[&str] = &[
        "password",
        "passwd",
        "secret",
        "api_key",
        "apikey",
        "access_token",
        "accesstoken",
        "refresh_token",
        "refreshtoken",
        "client_secret",
        "clientsecret",
        "token",
        "auth_token",
        "session_token",
        "private_key",
    ];

    let text = String::from_utf8_lossy(bytes);
    if text.contains("-----BEGIN PRIVATE KEY-----")
        || text.contains("-----BEGIN RSA PRIVATE KEY-----")
        || text.contains("-----BEGIN OPENSSH PRIVATE KEY-----")
        || text.contains("-----BEGIN EC PRIVATE KEY-----")
    {
        return Some("a private key block");
    }
    for line in text.lines() {
        let trimmed = line.trim().trim_start_matches(['{', ',']).trim();
        let lowered = trimmed.to_ascii_lowercase();
        if lowered.starts_with("authorization: bearer ") && trimmed.len() > 22 {
            return Some("a bearer token");
        }
        let Some((key, value)) = split_assignment(trimmed) else {
            continue;
        };
        let key = key
            .trim()
            .trim_matches(['"', '\''])
            .to_ascii_lowercase()
            .replace('-', "_");
        if !SENSITIVE_KEYS.contains(&key.as_str()) {
            continue;
        }
        let value = value.trim();
        if value.is_empty() || value.starts_with('#') || value.starts_with("//") {
            continue;
        }
        if value.trim_matches(['"', '\'']).is_empty() {
            continue;
        }
        return Some("a non-empty credential assignment");
    }
    None
}

fn split_assignment(line: &str) -> Option<(&str, &str)> {
    let equals = line.find('=');
    let colon = line.find(':');
    let index = match (equals, colon) {
        (Some(left), Some(right)) => left.min(right),
        (Some(index), None) | (None, Some(index)) => index,
        (None, None) => return None,
    };
    Some((&line[..index], &line[index + 1..]))
}

fn generated_readme(plan: &PublishPlan) -> String {
    let manifest = &plan.manifest;
    let mut text = format!("# {}\n\n", manifest.name);
    if let Some(summary) = manifest.summary.as_deref() {
        text.push_str(summary);
        text.push_str("\n\n");
    } else if let Some(description) = manifest.description.as_deref() {
        text.push_str(description);
        text.push_str("\n\n");
    }
    text.push_str(&format!("- Pack id: `{}`\n", manifest.id));
    text.push_str(&format!("- Pack version: `{}`\n", manifest.version));
    text.push_str(&format!("- Minecraft: `{}`\n", manifest.game.version));
    if let Some(loader) = &manifest.loader {
        text.push_str(&format!(
            "- Loader: `{} {}`\n",
            loader.loader_type.as_str(),
            loader.version
        ));
    } else {
        text.push_str("- Loader: vanilla\n");
    }
    text.push_str(
        "\nInstall this pack with Clyro Launcher or another launcher that reads `pack.toml` and `pack.lock.json`.\n",
    );
    text
}

fn generated_changelog(plan: &PublishPlan) -> String {
    format!(
        "# Changelog\n\n## {}\n\n- Published pack version {}.\n",
        plan.manifest.version, plan.manifest.version
    )
}

fn generated_license(plan: &PublishPlan) -> String {
    match plan.manifest.license.as_deref() {
        Some(license) => format!(
            "{license}\n\nThis pack is distributed under the {license} license. See the project page for the full text.\n"
        ),
        None => {
            "All rights reserved. Redistribution requires permission from the author.\n".to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matching::{FileOrigin, MatchReport, MatchedFile};
    use crate::plan::{PlanOptions, PublishIdentity, build_plan};
    use crate::scan::{ScanOptions, ScannedFile, scan_game_dir};
    use pack_core::GameRef;
    use semver::Version;
    use std::fs;
    use std::io::Write;

    fn write(root: &std::path::Path, relative: &str, bytes: &[u8]) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("dirs");
        }
        let mut file = fs::File::create(path).expect("create");
        file.write_all(bytes).expect("write");
    }

    fn plan_for(root: &std::path::Path) -> PublishPlan {
        let scan = scan_game_dir(root, &ScanOptions::default()).expect("scan");
        let matches = MatchReport {
            files: scan
                .files
                .iter()
                .filter(|file| file.category.is_artifact())
                .map(|file| MatchedFile {
                    file: file.clone(),
                    origin: FileOrigin::Direct {
                        url: format!("https://example.org/{}", file.file_name()),
                    },
                })
                .collect(),
            ..MatchReport::default()
        };
        let identity = PublishIdentity::new(
            "com.example.pack".parse().expect("id"),
            "Example",
            Version::new(1, 2, 3),
            GameRef::minecraft("1.21.1"),
        );
        build_plan(&scan, &matches, &PlanOptions::new(identity)).expect("plan")
    }

    #[test]
    fn tree_is_deterministic_and_complete() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "mods/example.jar", b"jar bytes");
        write(dir.path(), "config/example.toml", b"enabled = true\n");
        let plan = plan_for(dir.path());
        let first = build_layout(&plan, &LayoutOptions::new()).expect("layout");
        let second = build_layout(&plan, &LayoutOptions::new()).expect("layout");
        assert_eq!(first, second);

        let paths: Vec<_> = first.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "CHANGELOG.md",
                "LICENSE",
                "README.md",
                "config/example.toml",
                "pack.lock.json",
                "pack.toml",
                "releases/1.2.3.json",
            ]
            .iter()
            .map(|path| if *path == "config/example.toml" {
                "overrides/common/config/example.toml"
            } else {
                path
            })
            .collect::<Vec<_>>()
        );
        let lock = plan.lock.as_ref().expect("lock");
        let descriptor: ReleaseDescriptor = serde_json::from_slice(
            first
                .iter()
                .find(|f| f.path.starts_with("releases/"))
                .expect("release")
                .bytes
                .as_slice(),
        )
        .expect("descriptor");
        assert_eq!(
            descriptor.lock_digest,
            lock.release
                .as_ref()
                .and_then(|r| r.lock_digest.clone())
                .expect("digest")
                .to_string()
        );
    }

    #[test]
    fn embedded_objects_are_content_addressed() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "mods/custom.jar", b"custom bytes");
        let scan = scan_game_dir(dir.path(), &ScanOptions::default()).expect("scan");
        let file: ScannedFile = scan.files[0].clone();
        let matches = MatchReport {
            files: vec![MatchedFile {
                file,
                origin: FileOrigin::Embedded {
                    repo_path: format!("files/sha256/{}", scan.files[0].sha256),
                },
            }],
            ..MatchReport::default()
        };
        let identity = PublishIdentity::new(
            "com.example.pack".parse().expect("id"),
            "Example",
            Version::new(1, 0, 0),
            GameRef::minecraft("1.21.1"),
        );
        let plan = build_plan(&scan, &matches, &PlanOptions::new(identity)).expect("plan");
        let layout = build_layout(&plan, &LayoutOptions::new()).expect("layout");
        assert!(
            layout
                .iter()
                .any(|file| file.path.starts_with("files/sha256/"))
        );
        assert_eq!(
            plan.preview.distribution_warnings[0].code,
            "embedded_redistribution"
        );
    }

    #[test]
    fn secrets_are_refused_before_they_reach_the_tree() {
        for contents in [
            b"password=hunter2\n".as_slice(),
            b"password = \"hunter2\"\n",
            b"{\"accessToken\": \"abc\"}\n",
            b"-----BEGIN OPENSSH PRIVATE KEY-----\n",
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            write(dir.path(), "config/example.toml", contents);
            let plan = plan_for(dir.path());
            let error = build_layout(&plan, &LayoutOptions::new()).expect_err("secret");
            assert_eq!(error.code(), "secret_detected");
        }

        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "config/example.toml", b"password = \"\"\n");
        let plan = plan_for(dir.path());
        build_layout(&plan, &LayoutOptions::new()).expect("empty password is not a secret");
    }

    #[test]
    fn a_png_icon_is_written_and_referenced() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "mods/example.jar", b"jar");
        let scan = scan_game_dir(dir.path(), &ScanOptions::default()).expect("scan");
        let matches = MatchReport {
            files: scan
                .files
                .iter()
                .map(|file| MatchedFile {
                    file: file.clone(),
                    origin: FileOrigin::Direct {
                        url: "https://example.org/example.jar".into(),
                    },
                })
                .collect(),
            ..MatchReport::default()
        };
        let identity = PublishIdentity::new(
            "com.example.pack".parse().expect("id"),
            "Example",
            Version::new(1, 0, 0),
            GameRef::minecraft("1.21.1"),
        );
        let mut options = PlanOptions::new(identity);
        options.icon_png = Some(vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let plan = build_plan(&scan, &matches, &options).expect("plan");
        let layout = build_layout(&plan, &LayoutOptions::new()).expect("layout");
        assert!(layout.iter().any(|file| file.path == "icon.png"));
        let manifest = layout
            .iter()
            .find(|file| file.path == "pack.toml")
            .expect("manifest");
        assert!(String::from_utf8_lossy(&manifest.bytes).contains("icon.png"));
    }

    #[test]
    fn a_tampered_payload_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "config/example.toml", b"one = 1\n");
        let plan = plan_for(dir.path());
        assert!(!plan.payloads.is_empty());
        write(dir.path(), "config/example.toml", b"one = 2\n");
        let error = build_layout(&plan, &LayoutOptions::new()).expect_err("tamper");
        assert_eq!(error.code(), "provider_mismatch");
    }

    #[test]
    fn pruning_only_removes_stale_managed_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "config/example.toml", b"enabled = true\n");
        let plan = plan_for(dir.path());
        let tree = build_layout_with_prune(
            &plan,
            &LayoutOptions::new(),
            &[
                "releases/0.9.0.json".to_owned(),
                "overrides/common/old.toml".to_owned(),
                "overrides/common/config/example.toml".to_owned(),
                "files/sha256/abc".to_owned(),
                "pack.toml".to_owned(),
                "pack.lock.json".to_owned(),
                "README.md".to_owned(),
                "CHANGELOG.md".to_owned(),
                "LICENSE".to_owned(),
                "notes/personal.md".to_owned(),
            ],
        )
        .expect("prune layout");
        assert_eq!(
            tree.deletions,
            [
                PathBuf::from("files/sha256/abc"),
                PathBuf::from("overrides/common/old.toml"),
                PathBuf::from("releases/0.9.0.json"),
            ]
        );
        assert!(
            !tree
                .deletions
                .iter()
                .any(|path| path.to_string_lossy().contains("pack."))
        );
    }

    #[test]
    fn pruning_is_off_unless_the_prune_variant_is_called() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "mods/example.jar", b"jar bytes");
        let plan = plan_for(dir.path());
        let files = build_layout(&plan, &LayoutOptions::new()).expect("layout");
        assert!(files.iter().all(|file| !file.path.is_empty()));
        assert!(!is_managed_layout_path("README.md"));
        assert!(!is_managed_layout_path("pack.toml"));
        assert!(is_managed_layout_path("releases/1.0.0.json"));
        assert!(is_managed_layout_path("overrides/server/a.toml"));
        assert!(is_managed_layout_path("files/sha256/abcdef"));
    }
}
