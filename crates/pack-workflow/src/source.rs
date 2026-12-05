//! Acquiring a pack from a path, a URL or a Git repository.
//!
//! [`ImportWorkflow`] can already read any [`ImportInput`]. What it cannot do is
//! *produce* one from the three places a user actually gets a pack from, and
//! that is the whole job of this module:
//!
//! - [`ImportSource::Path`] is a directory or archive already on disk.
//! - [`ImportSource::Url`] is an HTTPS archive download. Loopback HTTP is allowed
//!   so tests and a local mirror can work without TLS.
//! - [`ImportSource::Git`] is a repository plus a branch, tag or commit. The
//!   selector is resolved to an immutable commit before anything is checked out.
//!
//! Every remote source lands in a [`CleanupGuard`] inside the caller's cache
//! root. The guard is returned in [`PreparedImport`] so the caller controls how
//! long the downloaded archive or checkout lives; dropping it removes the tree.
//!
//! The security rules are deliberately boring: userinfo is never accepted in a
//! URL, a Git URL may not carry a query or fragment, only HTTPS (or loopback
//! HTTP) is dialled, redirects and body size are bounded by the download
//! transport, and a downloaded file must start with a ZIP signature before any
//! format adapter is allowed to look at it.

use std::io::Read;
use std::path::{Path, PathBuf};

use credential_store::MemoryStore;
use futures::StreamExt;
use launcher_download::{HttpConfig, HttpRequest, HttpTransport, Transport};
use launcher_install::CancelToken;
use launcher_utils::{ContentHash, HashAlgorithm, hash_file};
use pack_format_api::{ImportInput, ImportOrigin, OriginKind};
use repository_git::{
    CheckoutLimits, ClonePolicy, CommitId, GitConfig, RefSelector, RemoteRef, RepositoryCache,
    checkout, resolve,
};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::error::WorkflowError;
use crate::import::{ImportReview, ImportWorkflow, InstallTarget, ReviewOptions};

/// Hard ceiling on a downloaded pack archive (512 MiB).
///
/// A pack is mostly a manifest plus optional overrides; anything larger is either
/// a mistake or a bomb. The transport enforces the same number while streaming.
pub const MAX_SOURCE_BYTES: u64 = 512 * 1024 * 1024;

/// Directory under the cache root that holds bare Git mirrors.
const GIT_CACHE_DIR: &str = "git";

/// Where an imported pack came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportSource {
    /// A directory or an archive that already exists on disk.
    Path(PathBuf),
    /// An HTTPS (or loopback HTTP) archive download.
    Url {
        /// Absolute URL. Userinfo is rejected.
        url: String,
        /// Optional SHA-256 of the archive. When present it must match.
        expected_sha256: Option<String>,
    },
    /// A Git repository at a branch, tag or commit.
    Git {
        /// Remote URL or absolute local path. No userinfo, query or fragment.
        repository: String,
        /// Which revision to check out.
        selector: GitSelector,
        /// Optional repository-relative directory that contains the pack.
        path: Option<String>,
    },
}

impl ImportSource {
    /// Builds a URL source without an expected digest.
    pub fn url(url: impl Into<String>) -> Self {
        Self::Url {
            url: url.into(),
            expected_sha256: None,
        }
    }

    /// Adds an expected SHA-256 to a URL source.
    #[must_use]
    pub fn with_sha256(self, digest: impl Into<String>) -> Self {
        match self {
            Self::Url { url, .. } => Self::Url {
                url,
                expected_sha256: Some(digest.into()),
            },
            other => other,
        }
    }

    /// Builds a Git source at the repository's default branch.
    pub fn git(repository: impl Into<String>) -> Self {
        Self::Git {
            repository: repository.into(),
            selector: GitSelector::Default,
            path: None,
        }
    }
}

/// How to pick a revision inside a Git repository.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "value")]
pub enum GitSelector {
    /// Whatever the remote HEAD points at.
    #[default]
    Default,
    /// A branch name.
    Branch(String),
    /// A tag name.
    Tag(String),
    /// A full 40- or 64-character commit id.
    Commit(String),
}

impl GitSelector {
    /// Human label used in provenance and errors.
    pub fn label(&self) -> String {
        match self {
            Self::Default => "HEAD".to_owned(),
            Self::Branch(name) => format!("branch {name}"),
            Self::Tag(name) => format!("tag {name}"),
            Self::Commit(id) => format!("commit {id}"),
        }
    }

    /// Tag name when this selector tracks a tag.
    pub fn tag(&self) -> Option<&str> {
        match self {
            Self::Tag(name) => Some(name),
            _ => None,
        }
    }
}

/// Coarse family of a prepared source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    /// Local directory or archive.
    Path,
    /// HTTP(S) download.
    Url,
    /// Git repository.
    Git,
}

/// Long-term provenance of a prepared source.
///
/// For Git, `commit` is the immutable revision that was actually checked out,
/// even when the caller asked for a branch or a tag.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceProvenance {
    /// Source family.
    pub kind: SourceKind,
    /// Local path, sanitized URL or Git repository.
    pub location: String,
    /// Selector the caller asked for, when it was not a plain path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// Resolved immutable commit for a Git source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// SHA-256 of the downloaded archive, or of a local archive file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Repository-relative directory that contains the pack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subpath: Option<String>,
}

impl SourceProvenance {
    /// Tag name when the source was selected by tag.
    pub fn tag(&self) -> Option<&str> {
        self.selector
            .as_deref()
            .and_then(|selector| selector.strip_prefix("tag "))
            .filter(|tag| !tag.is_empty())
    }
}

/// Keeps a downloaded archive or Git checkout alive until the caller is done.
///
/// Dropping it removes the directory. A path source has no temporary tree and
/// gets an empty guard.
#[derive(Debug, Default)]
pub struct CleanupGuard {
    temporary: Option<tempfile::TempDir>,
}

impl CleanupGuard {
    /// A guard that owns nothing.
    pub const fn none() -> Self {
        Self { temporary: None }
    }

    fn owned(directory: tempfile::TempDir) -> Self {
        Self {
            temporary: Some(directory),
        }
    }

    /// True when this guard has a temporary tree to delete.
    pub fn is_owned(&self) -> bool {
        self.temporary.is_some()
    }

    /// Root of the temporary tree, when this guard owns one.
    pub fn root(&self) -> Option<&Path> {
        self.temporary.as_ref().map(tempfile::TempDir::path)
    }
}

/// A source that has been acquired locally and is ready for the format registry.
#[derive(Debug)]
pub struct PreparedImport {
    /// Directory or archive passed to [`ImportInput`].
    pub local_root: PathBuf,
    /// Deletes the temporary tree when dropped (no-op for a path source).
    pub cleanup_guard: CleanupGuard,
    /// Where the pack came from.
    pub provenance: SourceProvenance,
}

impl PreparedImport {
    /// Builds the registry input for this prepared source.
    pub fn input(&self) -> Result<ImportInput, WorkflowError> {
        let input = match self.provenance.kind {
            SourceKind::Path => {
                let metadata = std::fs::metadata(&self.local_root)
                    .map_err(|error| WorkflowError::io(&self.local_root, error))?;
                if metadata.is_dir() {
                    ImportInput::directory(&self.local_root).with_origin(
                        ImportOrigin::new(OriginKind::Directory)
                            .with_reference(self.local_root.display().to_string()),
                    )
                } else {
                    ImportInput::file(&self.local_root).with_origin(
                        ImportOrigin::new(OriginKind::Archive)
                            .with_reference(self.local_root.display().to_string()),
                    )
                }
            }
            SourceKind::Url => ImportInput::file(&self.local_root).with_origin(
                ImportOrigin::new(OriginKind::Remote)
                    .with_reference(self.provenance.location.clone()),
            ),
            SourceKind::Git => {
                let reference = match &self.provenance.commit {
                    Some(commit) => format!("{}@{commit}", self.provenance.location),
                    None => self.provenance.location.clone(),
                };
                ImportInput::directory(&self.local_root)
                    .with_origin(ImportOrigin::new(OriginKind::Git).with_reference(reference))
            }
        };
        Ok(input)
    }
}

/// A review that keeps its prepared source alive.
///
/// [`ImportReview::workspace`] may point inside the temporary tree (a Git import
/// reads in place), so the guard is retained for as long as this value lives.
#[derive(Debug)]
pub struct SourceReview {
    /// The normal import review.
    pub review: ImportReview,
    /// Long-term provenance of the source.
    pub provenance: SourceProvenance,
    /// Root the registry read.
    pub local_root: PathBuf,
    /// Keeps remote sources alive; dropped with this value.
    cleanup_guard: CleanupGuard,
}

impl SourceReview {
    /// Guard that owns the temporary tree, when the source was remote.
    pub fn cleanup_guard(&self) -> &CleanupGuard {
        &self.cleanup_guard
    }
}

impl ImportWorkflow {
    /// Acquires a source into `cache` and validates the archive or checkout.
    ///
    /// The cache directory is created when missing. Git mirrors are reused across
    /// calls; the checkout and downloaded archive are per-call temporary trees.
    pub async fn prepare_source(
        &self,
        source: &ImportSource,
        cache: &Path,
    ) -> Result<PreparedImport, WorkflowError> {
        launcher_utils::create_dir_all(cache)?;
        match source {
            ImportSource::Path(path) => prepare_path(path),
            ImportSource::Url {
                url,
                expected_sha256,
            } => prepare_url(url, expected_sha256.as_deref(), cache).await,
            ImportSource::Git {
                repository,
                selector,
                path,
            } => {
                prepare_git(
                    repository,
                    selector,
                    path.as_deref(),
                    cache,
                    self.git_config(),
                )
                .await
            }
        }
    }

    /// Reviews a prepared source without installing anything.
    ///
    /// The returned [`SourceReview`] owns the cleanup guard, so the workspace is
    /// readable until the value is dropped.
    pub async fn review_source(
        &self,
        source: &ImportSource,
        cache: &Path,
        options: &ReviewOptions,
    ) -> Result<SourceReview, WorkflowError> {
        let prepared = self.prepare_source(source, cache).await?;
        self.review_prepared(prepared, options).await
    }

    /// Reviews an already prepared source.
    pub async fn review_prepared(
        &self,
        prepared: PreparedImport,
        options: &ReviewOptions,
    ) -> Result<SourceReview, WorkflowError> {
        let input = prepared.input()?;
        let review = self.review(&input, options).await?;
        Ok(SourceReview {
            review,
            provenance: prepared.provenance,
            local_root: prepared.local_root,
            cleanup_guard: prepared.cleanup_guard,
        })
    }

    /// Installs a source through the normal import and install flow.
    ///
    /// The temporary archive or checkout is removed after the install returns,
    /// whether it succeeded or failed.
    pub async fn install_source(
        &self,
        source: &ImportSource,
        cache: &Path,
        target: &InstallTarget,
    ) -> Result<pack_install::PackInstallOutcome, WorkflowError> {
        self.install_source_cancellable(source, cache, target, CancelToken::new())
            .await
    }

    /// Installs a source with cooperative cancellation.
    ///
    /// The cleanup guard is dropped when the call returns, so a cancelled install
    /// never leaves a downloaded archive or checkout behind.
    pub async fn install_source_cancellable(
        &self,
        source: &ImportSource,
        cache: &Path,
        target: &InstallTarget,
        cancel: CancelToken,
    ) -> Result<pack_install::PackInstallOutcome, WorkflowError> {
        let prepared = self.prepare_source(source, cache).await?;
        let input = prepared.input()?;
        let result = self
            .install_internal(&input, target, Some(&prepared.provenance), cancel)
            .await;
        drop(prepared);
        result
    }
}

fn prepare_path(path: &Path) -> Result<PreparedImport, WorkflowError> {
    let metadata = std::fs::metadata(path).map_err(|error| WorkflowError::io(path, error))?;
    if !metadata.is_dir() && !metadata.is_file() {
        return Err(WorkflowError::SourceRejected {
            reason: format!(
                "{} is neither a directory nor a regular file",
                path.display()
            ),
        });
    }
    let sha256 = if metadata.is_file() {
        Some(hash_file(HashAlgorithm::Sha256, path)?)
    } else {
        None
    };
    Ok(PreparedImport {
        local_root: path.to_path_buf(),
        cleanup_guard: CleanupGuard::none(),
        provenance: SourceProvenance {
            kind: SourceKind::Path,
            location: path.display().to_string(),
            selector: None,
            commit: None,
            sha256,
            subpath: None,
        },
    })
}

async fn prepare_url(
    raw: &str,
    expected_sha256: Option<&str>,
    cache: &Path,
) -> Result<PreparedImport, WorkflowError> {
    let url = validate_source_url(raw)?;
    let expected =
        match expected_sha256 {
            Some(digest) => Some(ContentHash::new(HashAlgorithm::Sha256, digest).map_err(
                |error| WorkflowError::SourceRejected {
                    reason: format!("expected sha256 is not a valid SHA-256 digest: {error}"),
                },
            )?),
            None => None,
        };

    let directory =
        tempfile::TempDir::new_in(cache).map_err(|error| WorkflowError::io(cache, error))?;
    let archive = directory.path().join(download_file_name(&url));
    download_archive(&url, &archive).await?;

    let actual = hash_file(HashAlgorithm::Sha256, &archive)?;
    if let Some(expected) = &expected
        && expected.as_hex() != actual
    {
        return Err(WorkflowError::SourceHashMismatch {
            expected: expected.as_hex().to_owned(),
            actual,
        });
    }
    ensure_zip_archive(&archive)?;

    Ok(PreparedImport {
        local_root: archive,
        cleanup_guard: CleanupGuard::owned(directory),
        provenance: SourceProvenance {
            kind: SourceKind::Url,
            location: sanitize_url(&url),
            selector: None,
            commit: None,
            sha256: Some(actual),
            subpath: None,
        },
    })
}

/// Rejects anything that is not HTTPS (loopback HTTP excepted) and strips
/// userinfo so no credential can reach a request, an error or provenance.
fn validate_source_url(raw: &str) -> Result<Url, WorkflowError> {
    let url = Url::parse(raw).map_err(|error| WorkflowError::SourceRejected {
        reason: format!(
            "`{}` is not a valid absolute URL: {error}",
            sanitize_raw(raw)
        ),
    })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(WorkflowError::SourceRejected {
            reason: "credentials in a download URL are not allowed".to_owned(),
        });
    }
    let Some(host) = url.host_str() else {
        return Err(WorkflowError::SourceRejected {
            reason: "the URL has no host".to_owned(),
        });
    };
    match url.scheme() {
        "https" => {}
        "http" if launcher_utils::is_loopback_host(host) => {}
        "http" => {
            return Err(WorkflowError::SourceRejected {
                reason: "only HTTPS downloads are allowed; plain HTTP is accepted for loopback \
                         mirrors only"
                    .to_owned(),
            });
        }
        other => {
            return Err(WorkflowError::SourceRejected {
                reason: format!("unsupported URL scheme `{other}`"),
            });
        }
    }
    Ok(url)
}

async fn download_archive(url: &Url, destination: &Path) -> Result<(), WorkflowError> {
    let transport = HttpTransport::new(HttpConfig {
        max_body_bytes: MAX_SOURCE_BYTES,
        ..HttpConfig::default()
    })
    .map_err(|error| WorkflowError::Boundary {
        boundary: "source download",
        detail: error.to_string(),
    })?;

    let response = transport
        .get(HttpRequest::new(url.clone()))
        .await
        .map_err(|error| WorkflowError::Boundary {
            boundary: "source download",
            detail: error.to_string(),
        })?;
    if response.status != 200 {
        return Err(WorkflowError::SourceRejected {
            reason: format!(
                "the server answered {} for {}",
                response.status,
                sanitize_url(url)
            ),
        });
    }

    let mut file = tokio::fs::File::create(destination)
        .await
        .map_err(|error| WorkflowError::io(destination, error))?;
    let mut body = response.body;
    let mut written = 0u64;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|error| WorkflowError::Boundary {
            boundary: "source download",
            detail: error.to_string(),
        })?;
        written = written.saturating_add(chunk.len() as u64);
        if written > MAX_SOURCE_BYTES {
            return Err(WorkflowError::SourceNotArchive {
                detail: format!("the archive is larger than {MAX_SOURCE_BYTES} bytes"),
            });
        }
        file.write_all(&chunk)
            .await
            .map_err(|error| WorkflowError::io(destination, error))?;
    }
    file.flush()
        .await
        .map_err(|error| WorkflowError::io(destination, error))?;
    drop(file);

    if written == 0 {
        return Err(WorkflowError::SourceNotArchive {
            detail: "the server returned an empty body".to_owned(),
        });
    }
    Ok(())
}

/// A response that is not a ZIP is an HTML error page, a login wall or a
/// plain-text notice far more often than it is a pack. Never hand it to an
/// adapter: the archive gate would only say "not a zip" after more parsing.
fn ensure_zip_archive(path: &Path) -> Result<(), WorkflowError> {
    let mut file = std::fs::File::open(path).map_err(|error| WorkflowError::io(path, error))?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)
        .map_err(|_| WorkflowError::SourceNotArchive {
            detail: "the download is shorter than a ZIP header".to_owned(),
        })?;
    let is_zip = magic == *b"PK\x03\x04"
        || magic == *b"PK\x05\x06"
        || magic == *b"PK\x06\x06"
        || magic == *b"PK\x07\x08";
    if !is_zip {
        return Err(WorkflowError::SourceNotArchive {
            detail: "the response is not a ZIP archive (an HTML or error page is not a pack)"
                .to_owned(),
        });
    }
    Ok(())
}

fn download_file_name(url: &Url) -> String {
    let candidate = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .filter(|segment| !segment.is_empty())
        .map(launcher_utils::sanitize_file_name)
        .unwrap_or_else(|| "pack.zip".to_owned());
    if candidate.is_empty() {
        "pack.zip".to_owned()
    } else {
        candidate
    }
}

fn sanitize_url(url: &Url) -> String {
    let mut safe = url.clone();
    let _ = safe.set_username("");
    let _ = safe.set_password(None);
    safe.set_query(None);
    safe.set_fragment(None);
    let mut text = safe.to_string();
    // `set_username("")` can leave a bare `@` behind on some url versions.
    if let Some(index) = text.find("://@") {
        text.replace_range(index + 3..index + 4, "");
    }
    text
}

/// Best-effort scrub for text that failed to parse as a URL.
///
/// `Url::parse` is what normally strips userinfo, so a malformed value (a space
/// in the host, a broken port) never reaches that point and would otherwise be
/// echoed with the password. Cut at `@` inside the authority by hand: the value
/// is about to appear in a rejection message that a caller may log or show.
fn sanitize_raw(raw: &str) -> String {
    let without_query = raw.split(['?', '#']).next().unwrap_or(raw);
    let Some(scheme_end) = without_query.find("://") else {
        return without_query.to_owned();
    };
    let (scheme, rest) = without_query.split_at(scheme_end + 3);
    let authority_end = rest.find(['/', '\\']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}{host}{tail}"),
        None => without_query.to_owned(),
    }
}

async fn prepare_git(
    repository: &str,
    selector: &GitSelector,
    subpath: Option<&str>,
    cache: &Path,
    git_config: &GitConfig,
) -> Result<PreparedImport, WorkflowError> {
    let remote_url = validate_git_repository(repository)?;
    let clone_url = file_url_for_local_path(&remote_url)?;
    let (ref_selector, _) = git_selector(selector)?;
    let remote = RemoteRef::new(&clone_url)
        .map_err(WorkflowError::Git)?
        .with_selector(ref_selector.clone());

    let store = MemoryStore::new();
    let repository_cache =
        RepositoryCache::with_config(cache.join(GIT_CACHE_DIR), git_config.clone());
    let cached = repository_cache
        .ensure_cloned(&remote, &store, ClonePolicy::default())
        .await
        .map_err(WorkflowError::Git)?;
    let commit = resolve(&cached, &ref_selector).map_err(WorkflowError::Git)?;

    let directory =
        tempfile::TempDir::new_in(cache).map_err(|error| WorkflowError::io(cache, error))?;
    let checkout_root = directory.path().join("checkout");
    checkout(&cached, &commit, &checkout_root, CheckoutLimits::default())
        .map_err(WorkflowError::Git)?;

    let pack_root = resolve_git_subpath(&checkout_root, subpath)?;
    let manifest = pack_root.join("pack.toml");
    if !manifest.is_file() {
        return Err(WorkflowError::MissingSourceDocument {
            document: "pack.toml",
            path: pack_root,
        });
    }

    Ok(PreparedImport {
        local_root: pack_root,
        cleanup_guard: CleanupGuard::owned(directory),
        provenance: SourceProvenance {
            kind: SourceKind::Git,
            location: sanitize_raw(&remote_url),
            selector: Some(selector.label()),
            commit: Some(commit.as_str().to_owned()),
            sha256: None,
            subpath: subpath.map(str::to_owned),
        },
    })
}

/// Git URLs are transport strings, not web pages: a query or fragment is a
/// token smuggled into the remote, not part of the repository path.
fn validate_git_repository(raw: &str) -> Result<String, WorkflowError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(WorkflowError::SourceRejected {
            reason: "the Git repository is empty".to_owned(),
        });
    }
    if raw.contains("://") {
        let url = Url::parse(raw).map_err(|error| WorkflowError::SourceRejected {
            reason: format!("`{}` is not a valid Git URL: {error}", sanitize_raw(raw)),
        })?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(WorkflowError::SourceRejected {
                reason: "credentials in a Git URL are not allowed".to_owned(),
            });
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(WorkflowError::SourceRejected {
                reason: "a Git URL may not carry a query or fragment".to_owned(),
            });
        }
    }
    Ok(raw.to_owned())
}

/// A Windows drive path (`C:\packs\demo`) is an absolute path, but the shared
/// remote parser classifies anything with a colon before a slash as scp-like.
/// Turn it into a `file://` URL first so libgit2 gets an unambiguous local
/// transport instead of a host named `C`.
fn file_url_for_local_path(raw: &str) -> Result<String, WorkflowError> {
    let path = Path::new(raw);
    if raw.contains("://") || !path.is_absolute() {
        return Ok(raw.to_owned());
    }
    Url::from_file_path(path)
        .map(|url| url.to_string())
        .map_err(|()| WorkflowError::SourceRejected {
            reason: format!("`{}` is not a usable local Git path", sanitize_raw(raw)),
        })
}

fn git_selector(selector: &GitSelector) -> Result<(RefSelector, String), WorkflowError> {
    let resolved = match selector {
        GitSelector::Default => RefSelector::Default,
        GitSelector::Branch(name) => {
            RefSelector::branch(name.clone()).map_err(WorkflowError::Git)?
        }
        GitSelector::Tag(name) => RefSelector::tag(name.clone()).map_err(WorkflowError::Git)?,
        GitSelector::Commit(id) => {
            RefSelector::Commit(CommitId::parse(id).map_err(WorkflowError::Git)?)
        }
    };
    Ok((resolved, selector.label()))
}

fn resolve_git_subpath(root: &Path, subpath: Option<&str>) -> Result<PathBuf, WorkflowError> {
    let Some(raw) = subpath else {
        return Ok(root.to_path_buf());
    };
    if raw.trim().is_empty() {
        return Err(WorkflowError::UnsafeSourcePath {
            path: raw.to_owned(),
            detail: "the pack subpath is empty".to_owned(),
        });
    }
    let relative = Path::new(raw);
    launcher_utils::validate_relative_path(relative).map_err(|error| {
        WorkflowError::UnsafeSourcePath {
            path: raw.to_owned(),
            detail: error.to_string(),
        }
    })?;
    let joined = launcher_utils::safe_join(root, relative).map_err(|error| {
        WorkflowError::UnsafeSourcePath {
            path: raw.to_owned(),
            detail: error.to_string(),
        }
    })?;
    launcher_utils::canonicalize_within(root, &joined).map_err(|error| {
        WorkflowError::UnsafeSourcePath {
            path: raw.to_owned(),
            detail: error.to_string(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_labels_are_readable() {
        assert_eq!(GitSelector::Default.label(), "HEAD");
        assert_eq!(GitSelector::Branch("main".into()).label(), "branch main");
        assert_eq!(GitSelector::Tag("v1".into()).label(), "tag v1");
        assert_eq!(
            GitSelector::Commit("a".repeat(40)).label(),
            format!("commit {}", "a".repeat(40))
        );
        assert_eq!(GitSelector::Tag("v1".into()).tag(), Some("v1"));
        assert_eq!(GitSelector::Default.tag(), None);
    }

    #[test]
    fn provenance_tag_is_only_derived_from_a_tag_selector() {
        let mut provenance = SourceProvenance {
            kind: SourceKind::Git,
            location: "https://example.org/pack.git".to_owned(),
            selector: Some("tag v1.2.3".to_owned()),
            commit: Some("a".repeat(40)),
            sha256: None,
            subpath: None,
        };
        assert_eq!(provenance.tag(), Some("v1.2.3"));
        provenance.selector = Some("branch main".to_owned());
        assert_eq!(provenance.tag(), None);
    }

    #[test]
    fn download_file_name_prefers_the_last_segment() {
        let url = Url::parse("https://example.org/packs/my%20pack.mrpack?x=1").expect("url");
        assert!(download_file_name(&url).ends_with("pack.mrpack"));
        let bare = Url::parse("https://example.org/").expect("url");
        assert_eq!(download_file_name(&bare), "pack.zip");
    }

    #[test]
    fn userinfo_is_rejected_before_any_request() {
        let error = validate_source_url("https://alice:s3cr3t@example.org/pack.zip")
            .expect_err("userinfo must be rejected");
        assert!(matches!(error, WorkflowError::SourceRejected { .. }));
        assert!(!error.to_string().contains("s3cr3t"));
    }

    #[test]
    fn git_url_query_is_rejected() {
        let error = validate_git_repository("https://example.org/pack.git?token=s3cr3t")
            .expect_err("query must be rejected");
        assert!(matches!(error, WorkflowError::SourceRejected { .. }));
        assert!(!error.to_string().contains("s3cr3t"));
    }

    #[test]
    fn a_malformed_url_never_echoes_the_password() {
        // `Url::parse` fails before the userinfo check, so the rejection text is
        // built from the raw string. It still must not carry the credential.
        let error = validate_source_url("https://alice:s3cr3t@exa mple.org/pack.zip")
            .expect_err("a space in the host is not a URL");
        assert!(matches!(error, WorkflowError::SourceRejected { .. }));
        assert!(!error.to_string().contains("s3cr3t"), "{error}");
        assert!(!format!("{error:?}").contains("s3cr3t"), "{error:?}");

        let error = validate_git_repository("https://alice:s3cr3t@exa mple.org/pack.git")
            .expect_err("a space in the host is not a Git URL");
        assert!(matches!(error, WorkflowError::SourceRejected { .. }));
        assert!(!error.to_string().contains("s3cr3t"), "{error}");
        assert!(!format!("{error:?}").contains("s3cr3t"), "{error:?}");
    }

    #[test]
    fn subpath_traversal_is_rejected() {
        let root = std::env::temp_dir();
        let error =
            resolve_git_subpath(&root, Some("../outside")).expect_err("traversal must be rejected");
        assert!(matches!(error, WorkflowError::UnsafeSourcePath { .. }));
    }
}
