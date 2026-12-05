//! Matching local bytes to content providers.
//!
//! Modrinth is matched by SHA-1 through the documented `version_files` endpoint.
//! CurseForge cannot derive numeric ids from bytes: its fingerprint format is not
//! public. A user may assign `projectID`/`fileID` explicitly, and the optional
//! [`CurseForgeLookup`] validates that assignment against provider metadata.
//!
//! Anything that remains unmatched is never silently embedded. The caller either
//! assigns a clean direct URL, excludes it, or grants explicit redistribution
//! consent for an embedded object. Provider metadata is checked against the local
//! size and SHA-1 so a bad match is a typed error instead of a poisoned lock.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use launcher_utils::HashAlgorithm;
use pack_core::{ArtifactHashes, ArtifactSource, Side};
use provider_curseforge::CurseForgeClient;
use provider_modrinth::{ModrinthClient, Version, VersionFile};
use url::Url;

use crate::error::{PublishError, PublishResult};
use crate::scan::{ScanCategory, ScanReport, ScannedFile};

/// Default ceiling for one file embedded into the repository.
pub const DEFAULT_MAX_EMBEDDED_BYTES: u64 = 8 * 1024 * 1024;

/// Thread-safe seam over Modrinth's batch hash lookup.
#[async_trait]
pub trait ModrinthLookup: Send + Sync {
    /// Maps SHA-1 digests to the versions that own them. Missing hashes are simply
    /// absent from the result.
    async fn versions_for_hashes(
        &self,
        hashes: &[String],
        algorithm: HashAlgorithm,
    ) -> PublishResult<BTreeMap<String, Version>>;
}

#[async_trait]
impl ModrinthLookup for ModrinthClient {
    async fn versions_for_hashes(
        &self,
        hashes: &[String],
        algorithm: HashAlgorithm,
    ) -> PublishResult<BTreeMap<String, Version>> {
        self.versions_for_hashes(hashes, algorithm)
            .await
            .map_err(|error| PublishError::Provider {
                provider: "modrinth",
                message: error.to_string(),
            })
    }
}

/// Provider metadata for one CurseForge file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurseForgeFileInfo {
    /// Published file name.
    pub filename: String,
    /// Display name.
    pub display_name: String,
    /// Exact size.
    pub size: u64,
    /// SHA-1, when published.
    pub sha1: Option<String>,
    /// SHA-256, when published (CurseForge does not publish it today).
    pub sha256: Option<String>,
    /// Whether the author allowed third-party distribution.
    pub distribution_allowed: bool,
    /// Direct URL, when the author allowed one.
    pub download_url: Option<String>,
}

/// Thread-safe seam over one CurseForge file lookup.
#[async_trait]
pub trait CurseForgeLookup: Send + Sync {
    /// Returns `Ok(None)` when the project or file does not exist.
    async fn file(
        &self,
        project_id: u64,
        file_id: u64,
    ) -> PublishResult<Option<CurseForgeFileInfo>>;
}

#[async_trait]
impl CurseForgeLookup for CurseForgeClient {
    async fn file(
        &self,
        project_id: u64,
        file_id: u64,
    ) -> PublishResult<Option<CurseForgeFileInfo>> {
        match self.project_file(project_id, file_id).await {
            Ok(file) => {
                let sha1 = file
                    .hashes
                    .iter()
                    .find(|hash| hash.is_sha1())
                    .map(|hash| hash.value.clone());
                let download_url = file.download_url.clone();
                Ok(Some(CurseForgeFileInfo {
                    filename: file.file_name,
                    display_name: file.display_name,
                    size: file.file_length,
                    sha1,
                    sha256: None,
                    distribution_allowed: file.is_available && download_url.is_some(),
                    download_url,
                }))
            }
            Err(provider_curseforge::CurseForgeError::NotFound { .. }) => Ok(None),
            Err(error) => Err(PublishError::Provider {
                provider: "curseforge",
                message: error.to_string(),
            }),
        }
    }
}

/// One explicit CurseForge assignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CurseForgeAssignment {
    /// Numeric CurseForge project id.
    pub project_id: u64,
    /// Numeric CurseForge file id.
    pub file_id: u64,
}

/// What to do with a file that no provider knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnmatchedDecision {
    /// Ship the bytes under `files/sha256/<digest>`. `consent` is the explicit
    /// redistribution decision; without it the file stays unmatched.
    Embed {
        /// User confirmed they may redistribute the bytes.
        consent: bool,
    },
    /// Point at a clean HTTPS URL. Query strings and userinfo are refused because
    /// signed URLs are secrets and would end up in public `pack.lock.json`.
    Direct {
        /// Absolute https/http URL without userinfo, query or fragment.
        url: String,
    },
    /// Leave the file out of the pack on purpose.
    Exclude,
}

impl UnmatchedDecision {
    /// Builds an embed decision.
    pub fn embed(consent: bool) -> Self {
        Self::Embed { consent }
    }
}

/// Inputs for [`match_files`].
#[derive(Clone)]
pub struct MatchOptions {
    /// Modrinth hash lookup. `None` skips Modrinth matching.
    pub modrinth: Option<Arc<dyn ModrinthLookup>>,
    /// CurseForge metadata validator. `None` keeps explicit assignments
    /// unresolved, which forces a Draft lock.
    pub curseforge: Option<Arc<dyn CurseForgeLookup>>,
    /// Explicit `projectID`/`fileID` assignments keyed by instance-relative path.
    pub curseforge_assignments: BTreeMap<String, CurseForgeAssignment>,
    /// Per-path decision for files no provider matched.
    pub decisions: BTreeMap<String, UnmatchedDecision>,
    /// Largest file that may be embedded.
    pub max_embedded_bytes: u64,
}

impl Default for MatchOptions {
    fn default() -> Self {
        Self {
            modrinth: None,
            curseforge: None,
            curseforge_assignments: BTreeMap::new(),
            decisions: BTreeMap::new(),
            max_embedded_bytes: DEFAULT_MAX_EMBEDDED_BYTES,
        }
    }
}

impl std::fmt::Debug for MatchOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MatchOptions")
            .field("modrinth", &self.modrinth.as_ref().map(|_| "<lookup>"))
            .field("curseforge", &self.curseforge.as_ref().map(|_| "<lookup>"))
            .field("curseforge_assignments", &self.curseforge_assignments)
            .field("decision_count", &self.decisions.len())
            .field("max_embedded_bytes", &self.max_embedded_bytes)
            .finish()
    }
}

/// Provenance and resolved metadata for one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderFileMeta {
    /// File name reported by the provider.
    pub filename: String,
    /// Display name, when the provider has one.
    pub display_name: Option<String>,
    /// Exact provider size.
    pub size: u64,
    /// Provider hashes, already normalized.
    pub hashes: ArtifactHashes,
    /// Provider-side applicability, when known.
    pub side: Option<Side>,
    /// Author allowed third-party distribution.
    pub distribution_allowed: bool,
    /// Provider version label, when useful.
    pub provider_version: Option<String>,
    /// Link to the provider project page, when known.
    pub project_url: Option<String>,
}

/// Where one file ended up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileOrigin {
    /// Matched by SHA-1 on Modrinth.
    Modrinth {
        /// Lock source.
        source: ArtifactSource,
        /// Provider metadata.
        meta: ProviderFileMeta,
    },
    /// Assigned by the user; metadata is absent when no validator was supplied.
    CurseForge {
        /// Lock source.
        source: ArtifactSource,
        /// Provider metadata when it was validated.
        meta: Option<ProviderFileMeta>,
    },
    /// Bytes are shipped in the repository with explicit consent.
    Embedded {
        /// Repository-relative object path.
        repo_path: String,
    },
    /// External clean URL.
    Direct {
        /// Absolute clean URL.
        url: String,
    },
    /// No usable source.
    Unmatched {
        /// Why.
        reason: UnmatchedReason,
    },
}

/// Why a file could not be matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmatchedReason {
    /// No provider and no decision.
    NoDecision,
    /// An embed decision without consent.
    ConsentRequired,
    /// Embedding is over the size ceiling.
    TooLarge,
    /// Provider metadata does not describe the local bytes.
    ProviderMismatch,
    /// The user chose to leave it out.
    Excluded,
}

impl UnmatchedReason {
    /// Stable token for previews.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoDecision => "no_decision",
            Self::ConsentRequired => "consent_required",
            Self::TooLarge => "too_large",
            Self::ProviderMismatch => "provider_mismatch",
            Self::Excluded => "excluded",
        }
    }

    /// True when the reason blocks a publishable lock.
    pub const fn blocks_publish(self) -> bool {
        !matches!(self, Self::Excluded)
    }
}

/// One scanned file plus its source decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedFile {
    /// The scanned bytes.
    pub file: ScannedFile,
    /// Where the bytes will come from.
    pub origin: FileOrigin,
}

/// A file that still needs a decision before the pack can be published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnmatchedFile {
    /// Instance-relative path.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 of the local bytes.
    pub sha256: String,
    /// Why it is unmatched.
    pub reason: UnmatchedReason,
    /// Ready-to-show message.
    pub message: String,
}

/// Warning kinds emitted by matching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchWarningKind {
    /// CurseForge metadata was not checked because no validator was supplied.
    CurseForgeUnresolved,
    /// The provider says distribution is not allowed.
    DistributionDenied,
    /// Provider size or hash disagrees with the local file.
    MetadataMismatch,
}

impl MatchWarningKind {
    /// Stable token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CurseForgeUnresolved => "curseforge_unresolved",
            Self::DistributionDenied => "distribution_denied",
            Self::MetadataMismatch => "metadata_mismatch",
        }
    }
}

/// One matching warning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchWarning {
    /// Instance-relative path.
    pub path: String,
    /// Grouping kind.
    pub kind: MatchWarningKind,
    /// Ready-to-show message.
    pub message: String,
}

/// Result of provider matching.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MatchReport {
    /// Every candidate file with its decision.
    pub files: Vec<MatchedFile>,
    /// Files that block publication.
    pub unmatched: Vec<UnmatchedFile>,
    /// Paths the user chose to exclude.
    pub excluded: Vec<String>,
    /// Warnings worth showing.
    pub warnings: Vec<MatchWarning>,
}

impl MatchReport {
    /// True when every non-excluded file has a usable source.
    pub fn is_ready(&self) -> bool {
        self.unmatched.is_empty()
    }
}

/// Matches every artifact-like scanned file against the configured providers.
pub async fn match_files(scan: &ScanReport, options: &MatchOptions) -> PublishResult<MatchReport> {
    let candidates: Vec<&ScannedFile> = scan
        .files
        .iter()
        .filter(|file| file.category.is_artifact() || file.category == ScanCategory::Other)
        .collect();

    let mut origins: BTreeMap<String, FileOrigin> = BTreeMap::new();
    let mut warnings = Vec::new();
    let mut assigned = BTreeSet::new();

    for file in &candidates {
        let Some(assignment) = options.curseforge_assignments.get(&file.relative_path) else {
            continue;
        };
        assigned.insert(file.relative_path.clone());
        match &options.curseforge {
            Some(lookup) => match lookup
                .file(assignment.project_id, assignment.file_id)
                .await?
            {
                Some(info) => {
                    let meta = curseforge_meta(&file.relative_path, info, file, &mut warnings)?;
                    origins.insert(
                        file.relative_path.clone(),
                        FileOrigin::CurseForge {
                            source: ArtifactSource::CurseForge {
                                project_id: assignment.project_id,
                                file_id: assignment.file_id,
                            },
                            meta: Some(meta),
                        },
                    );
                }
                None => {
                    warnings.push(MatchWarning {
                        path: file.relative_path.clone(),
                        kind: MatchWarningKind::CurseForgeUnresolved,
                        message: "CurseForge does not know this project/file id assignment."
                            .to_owned(),
                    });
                    origins.insert(
                        file.relative_path.clone(),
                        FileOrigin::Unmatched {
                            reason: UnmatchedReason::ProviderMismatch,
                        },
                    );
                }
            },
            None => {
                warnings.push(MatchWarning {
                    path: file.relative_path.clone(),
                    kind: MatchWarningKind::CurseForgeUnresolved,
                    message: "The CurseForge ids were not validated; the lock will stay a draft."
                        .to_owned(),
                });
                origins.insert(
                    file.relative_path.clone(),
                    FileOrigin::CurseForge {
                        source: ArtifactSource::CurseForge {
                            project_id: assignment.project_id,
                            file_id: assignment.file_id,
                        },
                        meta: None,
                    },
                );
            }
        }
    }

    let pending: Vec<&ScannedFile> = candidates
        .iter()
        .copied()
        .filter(|file| !assigned.contains(&file.relative_path))
        .collect();

    if let Some(lookup) = &options.modrinth {
        let hashes: Vec<String> = pending.iter().map(|file| file.sha1.clone()).collect();
        let by_hash = lookup_hashes(lookup.as_ref(), &hashes).await?;
        for file in pending {
            let Some(version) = by_hash.get(&file.sha1) else {
                continue;
            };
            match modrinth_origin(file, version, &mut warnings) {
                Ok(origin) => {
                    origins.insert(file.relative_path.clone(), origin);
                }
                Err(error) => {
                    warnings.push(MatchWarning {
                        path: file.relative_path.clone(),
                        kind: MatchWarningKind::MetadataMismatch,
                        message: error.to_string(),
                    });
                    origins.insert(
                        file.relative_path.clone(),
                        FileOrigin::Unmatched {
                            reason: UnmatchedReason::ProviderMismatch,
                        },
                    );
                }
            }
        }
    }

    let mut report = MatchReport {
        warnings,
        ..MatchReport::default()
    };

    for file in candidates {
        let origin = origins
            .remove(&file.relative_path)
            .unwrap_or_else(|| decide(file, options, &mut report));
        if let FileOrigin::Unmatched { reason } = &origin {
            if *reason == UnmatchedReason::Excluded {
                report.excluded.push(file.relative_path.clone());
            } else if reason.blocks_publish() {
                report.unmatched.push(UnmatchedFile {
                    path: file.relative_path.clone(),
                    size: file.size,
                    sha256: file.sha256.clone(),
                    reason: *reason,
                    message: unmatched_message(*reason),
                });
            }
        }
        report.files.push(MatchedFile {
            file: file.clone(),
            origin,
        });
    }

    report
        .files
        .sort_by(|left, right| left.file.relative_path.cmp(&right.file.relative_path));
    report
        .unmatched
        .sort_by(|left, right| left.path.cmp(&right.path));
    report.excluded.sort();
    report
        .warnings
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok(report)
}

async fn lookup_hashes(
    lookup: &dyn ModrinthLookup,
    hashes: &[String],
) -> PublishResult<BTreeMap<String, Version>> {
    let mut result = BTreeMap::new();
    for chunk in hashes.chunks(1000) {
        let page = lookup
            .versions_for_hashes(chunk, HashAlgorithm::Sha1)
            .await?;
        result.extend(page);
    }
    Ok(result)
}

fn modrinth_origin(
    file: &ScannedFile,
    version: &Version,
    warnings: &mut Vec<MatchWarning>,
) -> PublishResult<FileOrigin> {
    let matching: Option<&VersionFile> = version
        .files
        .iter()
        .find(|candidate| candidate.hashes.sha1.as_deref() == Some(file.sha1.as_str()));
    let Some(provider_file) = matching else {
        return Err(PublishError::ProviderMismatch {
            path: file.relative_path.clone(),
            detail: "the version does not contain a file with this SHA-1".to_owned(),
        });
    };
    if provider_file.size != file.size {
        return Err(PublishError::ProviderMismatch {
            path: file.relative_path.clone(),
            detail: format!(
                "provider size {} does not match local size {}",
                provider_file.size, file.size
            ),
        });
    }
    if provider_file.url.trim().is_empty() {
        warnings.push(MatchWarning {
            path: file.relative_path.clone(),
            kind: MatchWarningKind::DistributionDenied,
            message: "The provider returned no download URL for this file.".to_owned(),
        });
    }

    let hashes = ArtifactHashes {
        sha256: provider_file.hashes.sha256.clone(),
        sha1: provider_file
            .hashes
            .sha1
            .clone()
            .or_else(|| Some(file.sha1.clone())),
        sha512: provider_file.hashes.sha512.clone(),
    };
    let meta = ProviderFileMeta {
        filename: provider_file.effective_name().to_owned(),
        display_name: non_empty(&version.name),
        size: provider_file.size,
        hashes,
        side: version
            .environment
            .as_ref()
            .map(|environment| environment.side()),
        distribution_allowed: !provider_file.url.trim().is_empty(),
        provider_version: non_empty(&version.version_number),
        project_url: None,
    };
    Ok(FileOrigin::Modrinth {
        source: ArtifactSource::Modrinth {
            project_id: version.project_id.clone(),
            version_id: version.id.clone(),
            file_id: file.sha1.clone(),
        },
        meta,
    })
}

fn curseforge_meta(
    path: &str,
    info: CurseForgeFileInfo,
    file: &ScannedFile,
    warnings: &mut Vec<MatchWarning>,
) -> PublishResult<ProviderFileMeta> {
    if info.size == 0 {
        return Err(PublishError::ProviderMismatch {
            path: path.to_owned(),
            detail: "CurseForge reported a zero size".to_owned(),
        });
    }
    if info.size != file.size {
        return Err(PublishError::ProviderMismatch {
            path: path.to_owned(),
            detail: format!(
                "CurseForge size {} does not match local size {}",
                info.size, file.size
            ),
        });
    }
    if let Some(sha1) = info.sha1.as_deref()
        && !launcher_utils::constant_time_eq_hex(sha1, &file.sha1)
    {
        return Err(PublishError::ProviderMismatch {
            path: path.to_owned(),
            detail: "CurseForge SHA-1 does not match the local file".to_owned(),
        });
    }
    if !info.distribution_allowed {
        warnings.push(MatchWarning {
            path: path.to_owned(),
            kind: MatchWarningKind::DistributionDenied,
            message:
                "CurseForge says third-party distribution is disabled; the file stays a provider reference."
                    .to_owned(),
        });
    }
    let hashes = ArtifactHashes {
        sha256: info.sha256,
        sha1: info.sha1,
        sha512: None,
    };
    Ok(ProviderFileMeta {
        filename: info.filename,
        display_name: non_empty(&info.display_name),
        size: info.size,
        hashes,
        side: None,
        distribution_allowed: info.distribution_allowed,
        provider_version: None,
        project_url: None,
    })
}

fn decide(file: &ScannedFile, options: &MatchOptions, report: &mut MatchReport) -> FileOrigin {
    let Some(decision) = options.decisions.get(&file.relative_path) else {
        return FileOrigin::Unmatched {
            reason: UnmatchedReason::NoDecision,
        };
    };
    match decision {
        UnmatchedDecision::Embed { consent } => {
            if !consent {
                return FileOrigin::Unmatched {
                    reason: UnmatchedReason::ConsentRequired,
                };
            }
            if file.size > options.max_embedded_bytes {
                report.warnings.push(MatchWarning {
                    path: file.relative_path.clone(),
                    kind: MatchWarningKind::MetadataMismatch,
                    message: format!(
                        "The file is {} bytes, over the {} byte embed limit.",
                        file.size, options.max_embedded_bytes
                    ),
                });
                return FileOrigin::Unmatched {
                    reason: UnmatchedReason::TooLarge,
                };
            }
            FileOrigin::Embedded {
                repo_path: format!("files/sha256/{}", file.sha256),
            }
        }
        UnmatchedDecision::Direct { url } => match clean_direct_url(url) {
            Ok(()) => FileOrigin::Direct { url: url.clone() },
            Err(detail) => {
                report.warnings.push(MatchWarning {
                    path: file.relative_path.clone(),
                    kind: MatchWarningKind::MetadataMismatch,
                    message: detail,
                });
                FileOrigin::Unmatched {
                    reason: UnmatchedReason::NoDecision,
                }
            }
        },
        UnmatchedDecision::Exclude => FileOrigin::Unmatched {
            reason: UnmatchedReason::Excluded,
        },
    }
}

fn clean_direct_url(value: &str) -> Result<(), String> {
    let url = Url::parse(value).map_err(|error| format!("not a valid URL: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("a direct URL must use http or https".to_owned());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("a direct URL must not carry a user name or password".to_owned());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(
            "a direct URL must not carry a query or fragment; signed URLs are secrets".to_owned(),
        );
    }
    Ok(())
}

fn unmatched_message(reason: UnmatchedReason) -> String {
    match reason {
        UnmatchedReason::NoDecision => {
            "No provider matched this file. Choose an embedded copy, a clean direct URL, or exclude it."
                .to_owned()
        }
        UnmatchedReason::ConsentRequired => {
            "Embedding this file needs explicit confirmation that you may redistribute it.".to_owned()
        }
        UnmatchedReason::TooLarge => {
            "This file is too large to embed in the repository. Use a release asset or an external store."
                .to_owned()
        }
        UnmatchedReason::ProviderMismatch => {
            "The provider metadata does not describe the local bytes.".to_owned()
        }
        UnmatchedReason::Excluded => "Excluded by the user.".to_owned(),
    }
}

fn non_empty(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use provider_modrinth::{Environment, FileHashes};
    use std::collections::BTreeMap;

    const SHA1: &str = "a9993e364706816aba3e25717850c26c9cd0d89d";

    struct FakeModrinth {
        version: Version,
    }

    #[async_trait]
    impl ModrinthLookup for FakeModrinth {
        async fn versions_for_hashes(
            &self,
            hashes: &[String],
            _algorithm: HashAlgorithm,
        ) -> PublishResult<BTreeMap<String, Version>> {
            let mut result = BTreeMap::new();
            for hash in hashes {
                if hash == SHA1 {
                    result.insert(hash.clone(), self.version.clone());
                }
            }
            Ok(result)
        }
    }

    struct FakeCurseForge {
        info: Option<CurseForgeFileInfo>,
    }

    #[async_trait]
    impl CurseForgeLookup for FakeCurseForge {
        async fn file(
            &self,
            _project_id: u64,
            _file_id: u64,
        ) -> PublishResult<Option<CurseForgeFileInfo>> {
            Ok(self.info.clone())
        }
    }

    fn scanned(path: &str, category: ScanCategory, size: u64) -> ScannedFile {
        ScannedFile {
            relative_path: path.to_owned(),
            absolute_path: std::path::PathBuf::from(path),
            category,
            side: Side::Both,
            size,
            sha256: "b".repeat(64),
            sha1: if path == "mods/sodium.jar" {
                SHA1.to_owned()
            } else {
                "c".repeat(40)
            },
        }
    }

    fn scan_report(files: Vec<ScannedFile>) -> ScanReport {
        ScanReport {
            root: std::path::PathBuf::from("."),
            total_bytes: files.iter().map(|file| file.size).sum(),
            files,
            ..ScanReport::default()
        }
    }

    fn version() -> Version {
        Version {
            id: "ver".into(),
            project_id: "AANobbMI".into(),
            name: "Sodium 0.6".into(),
            version_number: "0.6.0".into(),
            environment: Some(Environment::ClientAndServer),
            files: vec![VersionFile {
                hashes: FileHashes {
                    sha1: Some(SHA1.into()),
                    sha512: Some("d".repeat(128)),
                    sha256: None,
                },
                url: "https://cdn.modrinth.com/sodium.jar".into(),
                filename: "sodium.jar".into(),
                primary: true,
                size: 16,
                file_type: None,
            }],
            ..Version::default()
        }
    }

    #[tokio::test]
    async fn modrinth_match_preserves_provenance_and_checks_size() {
        let options = MatchOptions {
            modrinth: Some(Arc::new(FakeModrinth { version: version() })),
            ..MatchOptions::default()
        };
        let report = match_files(
            &scan_report(vec![scanned("mods/sodium.jar", ScanCategory::Mod, 16)]),
            &options,
        )
        .await
        .expect("match");
        assert!(report.is_ready());
        match &report.files[0].origin {
            FileOrigin::Modrinth { source, meta } => {
                assert_eq!(
                    source,
                    &ArtifactSource::Modrinth {
                        project_id: "AANobbMI".into(),
                        version_id: "ver".into(),
                        file_id: SHA1.into(),
                    }
                );
                assert_eq!(meta.size, 16);
                assert_eq!(meta.provider_version.as_deref(), Some("0.6.0"));
            }
            other => panic!("unexpected origin: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_size_mismatch_blocks_the_file() {
        let options = MatchOptions {
            modrinth: Some(Arc::new(FakeModrinth { version: version() })),
            ..MatchOptions::default()
        };
        let report = match_files(
            &scan_report(vec![scanned("mods/sodium.jar", ScanCategory::Mod, 99)]),
            &options,
        )
        .await
        .expect("match");
        assert!(!report.is_ready());
        assert_eq!(
            report.unmatched[0].reason,
            UnmatchedReason::ProviderMismatch
        );
    }

    #[tokio::test]
    async fn unmatched_embed_needs_consent() {
        let file = scanned("mods/custom.jar", ScanCategory::Mod, 10);
        let mut options = MatchOptions::default();
        options.decisions.insert(
            "mods/custom.jar".into(),
            UnmatchedDecision::Embed { consent: false },
        );
        let report = match_files(&scan_report(vec![file]), &options)
            .await
            .expect("match");
        assert_eq!(report.unmatched[0].reason, UnmatchedReason::ConsentRequired);

        options.decisions.insert(
            "mods/custom.jar".into(),
            UnmatchedDecision::Embed { consent: true },
        );
        let report = match_files(
            &scan_report(vec![scanned("mods/custom.jar", ScanCategory::Mod, 10)]),
            &options,
        )
        .await
        .expect("match");
        assert!(report.is_ready());
        assert!(matches!(
            &report.files[0].origin,
            FileOrigin::Embedded { repo_path } if repo_path.starts_with("files/sha256/")
        ));
    }

    #[tokio::test]
    async fn direct_urls_must_be_clean() {
        let file = scanned("mods/custom.jar", ScanCategory::Mod, 10);
        let mut options = MatchOptions::default();
        options.decisions.insert(
            "mods/custom.jar".into(),
            UnmatchedDecision::Direct {
                url: "https://example.org/file.jar?token=secret".into(),
            },
        );
        let report = match_files(&scan_report(vec![file.clone()]), &options)
            .await
            .expect("match");
        assert!(!report.is_ready());

        options.decisions.insert(
            "mods/custom.jar".into(),
            UnmatchedDecision::Direct {
                url: "https://example.org/file.jar".into(),
            },
        );
        let report = match_files(&scan_report(vec![file]), &options)
            .await
            .expect("match");
        assert!(report.is_ready());
        assert!(matches!(report.files[0].origin, FileOrigin::Direct { .. }));
    }

    #[tokio::test]
    async fn curseforge_assignment_without_validator_is_unresolved() {
        let file = scanned("mods/cf.jar", ScanCategory::Mod, 10);
        let mut options = MatchOptions::default();
        options.curseforge_assignments.insert(
            "mods/cf.jar".into(),
            CurseForgeAssignment {
                project_id: 1,
                file_id: 2,
            },
        );
        let report = match_files(&scan_report(vec![file]), &options)
            .await
            .expect("match");
        assert!(report.is_ready());
        assert!(matches!(
            &report.files[0].origin,
            FileOrigin::CurseForge { meta: None, .. }
        ));
        assert_eq!(
            report.warnings[0].kind,
            MatchWarningKind::CurseForgeUnresolved
        );
    }

    #[tokio::test]
    async fn curseforge_validator_supplies_metadata() {
        let file = scanned("mods/cf.jar", ScanCategory::Mod, 10);
        let mut options = MatchOptions::default();
        options.curseforge_assignments.insert(
            "mods/cf.jar".into(),
            CurseForgeAssignment {
                project_id: 1,
                file_id: 2,
            },
        );
        options.curseforge = Some(Arc::new(FakeCurseForge {
            info: Some(CurseForgeFileInfo {
                filename: "cf.jar".into(),
                display_name: "CF".into(),
                size: 10,
                sha1: Some("c".repeat(40)),
                sha256: None,
                distribution_allowed: true,
                download_url: Some("https://edge.forgecdn.net/cf.jar".into()),
            }),
        }));
        let report = match_files(&scan_report(vec![file]), &options)
            .await
            .expect("match");
        assert!(report.is_ready());
        assert!(matches!(
            &report.files[0].origin,
            FileOrigin::CurseForge { meta: Some(meta), .. } if meta.size == 10
        ));
    }
}
