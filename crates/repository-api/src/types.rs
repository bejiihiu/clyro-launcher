//! Neutral request and response types shared by every provider.
//!
//! None of these types carry a token. Values that may contain user data (file
//! bytes, release asset bytes) have a hand-written [`fmt::Debug`] that prints a
//! size instead of the payload, so a stray `{:?}` in a log line cannot leak a
//! private config or a server password from a pack override.

use std::fmt;
use std::path::PathBuf;

use pack_core::ReleaseChannel;
use url::Url;

use crate::error::{RepositoryError, RepositoryResult};
use crate::validate::{
    validate_branch_name, validate_deletion_path, validate_owner, validate_repository_name,
    validate_repository_path, validate_tag_name,
};

/// Host family a [`RepositoryRef`] points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RepositoryProviderKind {
    /// GitHub and GitHub Enterprise.
    GitHub,
    /// GitLab.com and self-hosted GitLab.
    GitLab,
    /// Any other Git remote that only speaks the git protocol.
    GenericGit,
}

impl RepositoryProviderKind {
    /// Stable wire token used in errors and metadata.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::GitLab => "gitlab",
            Self::GenericGit => "generic-git",
        }
    }
}

impl fmt::Display for RepositoryProviderKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Where a repository lives.
///
/// `owner` may contain `/` for GitLab subgroups (`group/subgroup`), so it is a
/// path-ish identifier, not a single name. `host` is a bare host name
/// (`github.com`); the port belongs in [`RepositoryRef::url`].
#[derive(Clone, PartialEq, Eq)]
pub struct RepositoryRef {
    /// Host family.
    pub provider: RepositoryProviderKind,
    /// Bare host name, e.g. `github.com` or `gitlab.example.org`.
    pub host: String,
    /// Account, organisation or group path.
    pub owner: String,
    /// Repository name without a `.git` suffix.
    pub name: String,
    /// Canonical clone/browse URL. Never contains a user name or password.
    pub url: Url,
}

impl RepositoryRef {
    /// Builds a reference and validates it.
    pub fn new(
        provider: RepositoryProviderKind,
        host: impl Into<String>,
        owner: impl Into<String>,
        name: impl Into<String>,
        url: Url,
    ) -> RepositoryResult<Self> {
        let repository = Self {
            provider,
            host: host.into(),
            owner: owner.into(),
            name: name.into(),
            url,
        };
        repository.validate()?;
        Ok(repository)
    }

    /// `owner/name`, the identifier every host API uses.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// `https://github.com/{owner}/{name}`.
    pub fn github(owner: impl Into<String>, name: impl Into<String>) -> RepositoryResult<Self> {
        let owner = owner.into();
        let name = name.into();
        let url = Url::parse(&format!("https://github.com/{owner}/{name}")).map_err(|error| {
            RepositoryError::Validation {
                detail: format!("cannot build a GitHub URL: {error}"),
            }
        })?;
        Self::new(
            RepositoryProviderKind::GitHub,
            "github.com",
            owner,
            name,
            url,
        )
    }

    /// `https://gitlab.com/{owner}/{name}`.
    pub fn gitlab(owner: impl Into<String>, name: impl Into<String>) -> RepositoryResult<Self> {
        let owner = owner.into();
        let name = name.into();
        let url = Url::parse(&format!("https://gitlab.com/{owner}/{name}")).map_err(|error| {
            RepositoryError::Validation {
                detail: format!("cannot build a GitLab URL: {error}"),
            }
        })?;
        Self::new(
            RepositoryProviderKind::GitLab,
            "gitlab.com",
            owner,
            name,
            url,
        )
    }

    /// Derives owner and name from a clone URL, e.g.
    /// `https://codeberg.org/user/modpack.git`.
    pub fn from_git_url(url: Url) -> RepositoryResult<Self> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(RepositoryError::Validation {
                detail: "a repository URL must use http or https".to_owned(),
            });
        }
        let segments: Vec<String> = url
            .path_segments()
            .map(|segments| {
                segments
                    .filter(|segment| !segment.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let Some((name, owner_segments)) = segments.split_last() else {
            return Err(RepositoryError::Validation {
                detail: "a repository URL must contain an owner and a name".to_owned(),
            });
        };
        if owner_segments.is_empty() {
            return Err(RepositoryError::Validation {
                detail: "a repository URL must contain an owner and a name".to_owned(),
            });
        }
        let name = name.strip_suffix(".git").unwrap_or(name);
        let host = url
            .host_str()
            .ok_or_else(|| RepositoryError::Validation {
                detail: "a repository URL must have a host".to_owned(),
            })?
            .to_owned();
        Self::new(
            RepositoryProviderKind::GenericGit,
            host,
            owner_segments.join("/"),
            name,
            url,
        )
    }

    /// Re-checks every field. Providers call this before using the reference.
    pub fn validate(&self) -> RepositoryResult<()> {
        validate_host(&self.host)?;
        validate_owner(&self.owner)?;
        if self.provider == RepositoryProviderKind::GitHub && self.owner.contains('/') {
            return Err(RepositoryError::Validation {
                detail: "a GitHub owner is a single user or organisation, not a group path"
                    .to_owned(),
            });
        }
        validate_repository_name(&self.name)?;
        if !matches!(self.url.scheme(), "http" | "https") {
            return Err(RepositoryError::Validation {
                detail: "a repository URL must use http or https".to_owned(),
            });
        }
        if self.url.username() != "" || self.url.password().is_some() {
            return Err(RepositoryError::Validation {
                detail: "a repository URL must not carry a user name or password".to_owned(),
            });
        }
        Ok(())
    }
}

impl fmt::Debug for RepositoryRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RepositoryRef")
            .field("provider", &self.provider)
            .field("host", &self.host)
            .field("owner", &self.owner)
            .field("name", &self.name)
            .field("url", &self.url.as_str())
            .finish()
    }
}

/// Repository metadata returned by [`crate::RepositoryProvider::inspect`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryInfo {
    /// Branch checked out by default.
    pub default_branch: String,
    /// Whether the repository is visible to the owner only.
    pub private: bool,
    /// Host-provided description.
    pub description: Option<String>,
    /// Browsable URL.
    pub web_url: Url,
}

/// One branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchInfo {
    /// Branch name, without `refs/heads/`.
    pub name: String,
    /// Commit the branch points at.
    pub commit: String,
    /// Whether the host reports the branch as protected.
    pub protected: bool,
}

/// One tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagInfo {
    /// Tag name, without `refs/tags/`.
    pub name: String,
    /// Commit the tag resolves to (annotated tags are peeled).
    pub commit: String,
}

/// How a release is picked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseSelector {
    /// The host's "latest release", with a git-tag fallback when none exists.
    Latest,
    /// One exact tag.
    Tag(String),
    /// A channel pointer resolved through [`crate::CHANNEL_POINTER_PATH`].
    Channel(ReleaseChannel),
}

impl ReleaseSelector {
    /// Validates the selector before any network call.
    pub fn validate(&self) -> RepositoryResult<()> {
        match self {
            Self::Latest => Ok(()),
            Self::Tag(tag) => validate_tag_name(tag),
            Self::Channel(_) => Ok(()),
        }
    }
}

/// One downloadable release asset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAssetInfo {
    /// File name as published.
    pub name: String,
    /// Direct download URL.
    pub download_url: Url,
    /// Size in bytes as reported by the host.
    ///
    /// GitLab release links do not expose a size, so a link read back from
    /// GitLab reports `0`.
    pub size: u64,
    /// MIME type, when the host knows it.
    pub content_type: Option<String>,
}

/// A release as read from the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackReleaseInfo {
    /// Tag the release belongs to.
    pub tag: String,
    /// Release title.
    pub name: String,
    /// Changelog body (Markdown).
    pub body: String,
    /// Whether the host flags this as a prerelease.
    pub prerelease: bool,
    /// Uploaded assets.
    pub assets: Vec<ReleaseAssetInfo>,
    /// Commit the tag resolves to.
    pub commit: String,
}

/// Commit author and committer identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitAuthor {
    /// Display name.
    pub name: String,
    /// Email address.
    pub email: String,
}

impl CommitAuthor {
    /// Builds an author. Validation happens in [`PublishRequest::validate`].
    pub fn new(name: impl Into<String>, email: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            email: email.into(),
        }
    }
}

/// One file written by a publish.
#[derive(Clone, PartialEq, Eq)]
pub struct FileChange {
    /// Repository-relative path, `/` separated.
    pub path: String,
    /// Full file content. Publish replaces the blob; it never patches.
    pub bytes: Vec<u8>,
}

impl FileChange {
    /// Builds a change. Validation happens in [`PublishRequest::validate`].
    pub fn new(path: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            path: path.into(),
            bytes: bytes.into(),
        }
    }
}

impl fmt::Debug for FileChange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FileChange")
            .field("path", &self.path)
            .field("bytes", &format_args!("<{} bytes>", self.bytes.len()))
            .finish()
    }
}

/// Annotated or lightweight tag to create.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagRequest {
    /// Tag name, e.g. `v1.2.0`.
    pub name: String,
    /// Tag message. Required for an annotated tag.
    pub message: String,
    /// Create a tag object instead of pointing straight at the commit.
    pub annotated: bool,
}

/// An asset attached to a release.
#[derive(Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    /// File name shown by the host. Must be a single path component.
    pub name: String,
    /// Raw bytes.
    pub bytes: Vec<u8>,
    /// MIME type, e.g. `application/octet-stream`.
    pub content_type: String,
}

impl ReleaseAsset {
    /// Builds an asset. Validation happens in [`ReleaseRequest::validate`].
    pub fn new(
        name: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
        content_type: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            bytes: bytes.into(),
            content_type: content_type.into(),
        }
    }
}

impl fmt::Debug for ReleaseAsset {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReleaseAsset")
            .field("name", &self.name)
            .field("bytes", &format_args!("<{} bytes>", self.bytes.len()))
            .field("content_type", &self.content_type)
            .finish()
    }
}

/// Release to create next to the tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseRequest {
    /// Release title.
    pub name: String,
    /// Changelog body (Markdown).
    pub body: String,
    /// Mark the release as a prerelease.
    pub prerelease: bool,
    /// Assets uploaded after the release exists.
    pub assets: Vec<ReleaseAsset>,
}

impl ReleaseRequest {
    /// Validates the release on its own.
    pub fn validate(&self) -> RepositoryResult<()> {
        if self.name.trim().is_empty() {
            return Err(RepositoryError::Validation {
                detail: "a release name must not be empty".to_owned(),
            });
        }
        if self.name.chars().count() > 512 {
            return Err(RepositoryError::Validation {
                detail: "a release name is too long".to_owned(),
            });
        }
        if self.body.len() > 120_000 {
            return Err(RepositoryError::Validation {
                detail: "a release body is too large".to_owned(),
            });
        }
        let mut seen = std::collections::BTreeSet::new();
        for asset in &self.assets {
            validate_asset_name(&asset.name)?;
            if asset.content_type.trim().is_empty() {
                return Err(RepositoryError::Validation {
                    detail: format!("release asset `{}` has no content type", asset.name),
                });
            }
            if asset.bytes.len() > MAX_ASSET_BYTES {
                return Err(RepositoryError::Validation {
                    detail: format!(
                        "release asset `{}` is {} bytes, over the {} byte limit",
                        asset.name,
                        asset.bytes.len(),
                        MAX_ASSET_BYTES
                    ),
                });
            }
            if !seen.insert(asset.name.to_ascii_lowercase()) {
                return Err(RepositoryError::Validation {
                    detail: format!("release asset `{}` appears twice", asset.name),
                });
            }
        }
        Ok(())
    }
}

/// Everything one publish needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishRequest {
    /// Target repository.
    pub repository: RepositoryRef,
    /// Branch the commit is placed on.
    pub branch: String,
    /// Commit the caller believes is the branch head. When set and the remote
    /// has moved, the publish fails with [`RepositoryError::Conflict`] instead
    /// of racing.
    pub base_commit: Option<String>,
    /// Commit message.
    pub commit_message: String,
    /// Author/committer identity.
    pub author: CommitAuthor,
    /// Files to create or replace in this commit.
    pub files: Vec<FileChange>,
    /// Repository-relative paths to remove in this commit.
    ///
    /// A path here is deleted, never patched. Providers that cannot delete a
    /// missing file (GitHub) skip a path that is not on the target branch; a
    /// deletion on a branch that does not exist is a validation error.
    pub deletions: Vec<PathBuf>,
    /// Tag to create at the new commit.
    pub tag: Option<TagRequest>,
    /// Release to create for the tag.
    pub release: Option<ReleaseRequest>,
    /// Allow a non-fast-forward branch update. Off by default.
    pub force: bool,
}

impl PublishRequest {
    /// Builds a request without tag or release.
    pub fn new(
        repository: RepositoryRef,
        branch: impl Into<String>,
        commit_message: impl Into<String>,
        author: CommitAuthor,
    ) -> Self {
        Self {
            repository,
            branch: branch.into(),
            base_commit: None,
            commit_message: commit_message.into(),
            author,
            files: Vec::new(),
            deletions: Vec::new(),
            tag: None,
            release: None,
            force: false,
        }
    }

    /// Validates every field before a provider touches the network.
    ///
    /// This is deliberately strict: a malformed path, ref or duplicate target
    /// would otherwise become a half-applied publish on the host.
    pub fn validate(&self) -> RepositoryResult<()> {
        self.repository.validate()?;
        validate_branch_name(&self.branch)?;

        if self.commit_message.trim().is_empty() {
            return Err(RepositoryError::Validation {
                detail: "a commit message must not be empty".to_owned(),
            });
        }
        if self.commit_message.len() > 10_000 {
            return Err(RepositoryError::Validation {
                detail: "a commit message is too long".to_owned(),
            });
        }
        if self
            .commit_message
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
        {
            return Err(RepositoryError::Validation {
                detail: "a commit message must not contain control characters".to_owned(),
            });
        }

        validate_author(&self.author)?;

        if let Some(base) = &self.base_commit
            && !is_full_commit_id(base)
        {
            return Err(RepositoryError::Validation {
                detail: "base_commit must be a full 40 or 64 character hex commit id".to_owned(),
            });
        }

        if self.files.is_empty()
            && self.deletions.is_empty()
            && self.tag.is_none()
            && self.release.is_none()
        {
            return Err(RepositoryError::Validation {
                detail: "a publish needs at least one file, a deletion, a tag or a release"
                    .to_owned(),
            });
        }
        if self.deletions.len() > MAX_DELETIONS {
            return Err(RepositoryError::Validation {
                detail: format!("a publish may delete at most {MAX_DELETIONS} paths"),
            });
        }

        let mut seen = std::collections::BTreeSet::new();
        let mut total = 0usize;
        for file in &self.files {
            validate_repository_path(&file.path)?;
            if file.bytes.len() > MAX_FILE_BYTES {
                return Err(RepositoryError::Validation {
                    detail: format!(
                        "file `{}` is {} bytes, over the {} byte limit",
                        file.path,
                        file.bytes.len(),
                        MAX_FILE_BYTES
                    ),
                });
            }
            total = total.saturating_add(file.bytes.len());
            if total > MAX_TOTAL_BYTES {
                return Err(RepositoryError::Validation {
                    detail: format!("the file set is over the {MAX_TOTAL_BYTES} byte limit"),
                });
            }
            if !seen.insert(file.path.to_ascii_lowercase()) {
                return Err(RepositoryError::Validation {
                    detail: format!("file `{}` appears twice", file.path),
                });
            }
        }
        for path in &self.deletions {
            let normalized = validate_deletion_path(path)?;
            let folded = normalized.to_ascii_lowercase();
            if seen.contains(&folded) {
                return Err(RepositoryError::Validation {
                    detail: format!("path `{normalized}` is both written and deleted"),
                });
            }
            if !seen.insert(folded) {
                return Err(RepositoryError::Validation {
                    detail: format!("deletion `{normalized}` appears twice"),
                });
            }
        }

        if let Some(tag) = &self.tag {
            validate_tag_name(&tag.name)?;
            if tag.annotated && tag.message.trim().is_empty() {
                return Err(RepositoryError::Validation {
                    detail: "an annotated tag needs a message".to_owned(),
                });
            }
            if tag.message.len() > 10_000 {
                return Err(RepositoryError::Validation {
                    detail: "a tag message is too long".to_owned(),
                });
            }
        }

        if let Some(release) = &self.release {
            if self.tag.is_none() {
                return Err(RepositoryError::Validation {
                    detail: "a release needs a tag to attach to".to_owned(),
                });
            }
            release.validate()?;
        }

        Ok(())
    }
}

/// Result of a successful publish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedRelease {
    /// New commit id.
    pub commit: String,
    /// Tag created at that commit, when a tag was requested.
    pub tag: Option<String>,
    /// Release page, when a release was requested and the host returned one.
    pub release_url: Option<Url>,
    /// Assets that ended up on the release.
    pub assets: Vec<ReleaseAssetInfo>,
}

/// File bytes plus the commit they belong to.
#[derive(Clone, PartialEq, Eq)]
pub struct FileContent {
    /// Path that was read.
    pub path: String,
    /// Commit the file was read at.
    pub commit: String,
    /// Full bytes.
    pub bytes: Vec<u8>,
}

impl fmt::Debug for FileContent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FileContent")
            .field("path", &self.path)
            .field("commit", &self.commit)
            .field("bytes", &format_args!("<{} bytes>", self.bytes.len()))
            .finish()
    }
}

/// Largest single file a publish may write. Packs are metadata plus overrides;
/// a big binary belongs in a release asset or a content provider.
pub const MAX_FILE_BYTES: usize = 50 * 1024 * 1024;

/// Largest total file set per publish.
pub const MAX_TOTAL_BYTES: usize = 200 * 1024 * 1024;

/// Largest number of explicit deletions in one publish.
pub const MAX_DELETIONS: usize = 10_000;

/// Largest single release asset. GitHub's documented ceiling is 2 GiB.
pub const MAX_ASSET_BYTES: usize = 2 * 1024 * 1024 * 1024;

fn validate_host(host: &str) -> RepositoryResult<()> {
    if host.is_empty() || host.len() > 253 {
        return Err(RepositoryError::Validation {
            detail: "a repository host must be 1..=253 characters".to_owned(),
        });
    }
    if host.starts_with('.') || host.ends_with('.') {
        return Err(RepositoryError::Validation {
            detail: format!("`{host}` is not a valid host name"),
        });
    }
    let valid = host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    });
    if valid {
        Ok(())
    } else {
        Err(RepositoryError::Validation {
            detail: format!("`{host}` is not a valid host name"),
        })
    }
}

fn validate_author(author: &CommitAuthor) -> RepositoryResult<()> {
    if author.name.trim().is_empty() || author.name.chars().count() > 200 {
        return Err(RepositoryError::Validation {
            detail: "a commit author needs a name of 1..=200 characters".to_owned(),
        });
    }
    if author.name.chars().any(char::is_control) {
        return Err(RepositoryError::Validation {
            detail: "a commit author name must not contain control characters".to_owned(),
        });
    }
    let email = &author.email;
    let at = email.find('@').unwrap_or(0);
    if at == 0 || at + 1 >= email.len() || email.len() > 254 {
        return Err(RepositoryError::Validation {
            detail: "a commit author needs a plausible email address".to_owned(),
        });
    }
    if email.chars().any(char::is_control) || email.contains(char::is_whitespace) {
        return Err(RepositoryError::Validation {
            detail: "a commit author email must not contain whitespace or control characters"
                .to_owned(),
        });
    }
    Ok(())
}

fn validate_asset_name(name: &str) -> RepositoryResult<()> {
    if name.is_empty() || name.len() > 200 {
        return Err(RepositoryError::Validation {
            detail: "a release asset name must be 1..=200 characters".to_owned(),
        });
    }
    if name == "." || name == ".." || name.contains(['/', '\\']) {
        return Err(RepositoryError::Validation {
            detail: format!("`{name}` is not a plain asset file name"),
        });
    }
    if name.chars().any(char::is_control) {
        return Err(RepositoryError::Validation {
            detail: "a release asset name must not contain control characters".to_owned(),
        });
    }
    Ok(())
}

fn is_full_commit_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn author() -> CommitAuthor {
        CommitAuthor::new("Clyro Publisher", "publisher@example.com")
    }

    fn repo() -> RepositoryRef {
        RepositoryRef::github("bejiihiu", "clyro-pack").expect("repository")
    }

    fn request() -> PublishRequest {
        let mut request = PublishRequest::new(repo(), "main", "publish pack", author());
        request
            .files
            .push(FileChange::new("pack.toml", "name = \"pack\"\n"));
        request
    }

    #[test]
    fn a_minimal_publish_validates() {
        request().validate().expect("valid");
    }

    #[test]
    fn file_bytes_never_appear_in_debug() {
        let mut request = request();
        request
            .files
            .push(FileChange::new("server.properties", "password=hunter2\n"));
        request.release = Some(ReleaseRequest {
            name: "1.0.0".to_owned(),
            body: "notes".to_owned(),
            prerelease: false,
            assets: vec![ReleaseAsset::new(
                "pack.lpack",
                b"secret-bytes".to_vec(),
                "application/zip",
            )],
        });
        request.tag = Some(TagRequest {
            name: "v1.0.0".to_owned(),
            message: "release".to_owned(),
            annotated: true,
        });
        request.validate().expect("valid");
        let rendered = format!("{request:?}");
        assert!(!rendered.contains("hunter2"));
        assert!(!rendered.contains("secret-bytes"));
        assert!(rendered.contains("bytes>"));
    }

    #[test]
    fn empty_publish_is_rejected() {
        let mut request = PublishRequest::new(repo(), "main", "x", author());
        assert!(request.validate().is_err());

        request.tag = Some(TagRequest {
            name: "v1.0.0".to_owned(),
            message: String::new(),
            annotated: false,
        });
        assert!(request.validate().is_ok(), "a tag-only publish is fine");
    }

    #[test]
    fn a_multiline_commit_message_is_allowed() {
        let mut request = request();
        request.commit_message = "publish pack 1.2.0\n\n- add sodium\n- drop lithium\n".to_owned();
        request.validate().expect("multiline message");
        request.commit_message = "bad\u{0007}bell".to_owned();
        assert!(request.validate().is_err());
    }

    #[test]
    fn duplicate_paths_are_rejected_case_insensitively() {
        let mut request = request();
        request.files.push(FileChange::new("Pack.toml", "x"));
        assert!(request.validate().is_err());
    }

    #[test]
    fn a_release_needs_a_tag() {
        let mut request = request();
        request.release = Some(ReleaseRequest {
            name: "1.0.0".to_owned(),
            body: String::new(),
            prerelease: false,
            assets: Vec::new(),
        });
        assert!(request.validate().is_err());
    }

    #[test]
    fn annotated_tag_needs_a_message() {
        let mut request = request();
        request.tag = Some(TagRequest {
            name: "v1.0.0".to_owned(),
            message: "  ".to_owned(),
            annotated: true,
        });
        assert!(request.validate().is_err());
    }

    #[test]
    fn base_commit_must_be_a_full_id() {
        let mut request = request();
        request.base_commit = Some("abc123".to_owned());
        assert!(request.validate().is_err());
        request.base_commit = Some("0".repeat(40));
        assert!(request.validate().is_ok());
    }

    #[test]
    fn author_email_must_look_like_one() {
        let mut request = request();
        request.author = CommitAuthor::new("Someone", "nope");
        assert!(request.validate().is_err());
    }

    #[test]
    fn a_deletion_only_publish_validates() {
        let mut request = PublishRequest::new(repo(), "main", "prune", author());
        request.deletions.push(PathBuf::from("releases/0.9.0.json"));
        request.validate().expect("deletion-only publish");
    }

    #[test]
    fn deletions_must_be_safe_relative_paths() {
        for path in [
            "../escape",
            "/absolute",
            "C:/windows",
            "pack.toml",
            "pack.lock.json",
            ".git/config",
        ] {
            let mut request = request();
            request.deletions.push(PathBuf::from(path));
            assert!(request.validate().is_err(), "`{path}` must be rejected");
        }
    }

    #[test]
    fn a_path_cannot_be_written_and_deleted() {
        let mut protected = request();
        protected.deletions.push(PathBuf::from("PACK.TOML"));
        // pack.toml is protected before the collision check, which is also fine:
        // both rules refuse it.
        assert!(protected.validate().is_err());

        let mut colliding = request();
        colliding
            .files
            .push(FileChange::new("overrides/a.toml", "x"));
        colliding.deletions.push(PathBuf::from("overrides/A.toml"));
        let error = colliding
            .validate()
            .expect_err("case-insensitive collision");
        assert!(error.to_string().contains("both written and deleted"));
    }

    #[test]
    fn duplicate_deletions_are_rejected_case_insensitively() {
        let mut request = request();
        request.deletions.push(PathBuf::from("releases/1.0.0.json"));
        request.deletions.push(PathBuf::from("Releases/1.0.0.json"));
        assert!(request.validate().is_err());
    }

    #[test]
    fn a_write_cannot_target_git_internals() {
        for path in [".git/config", "sub/.git/hooks/pre-commit", ".GIT/HEAD"] {
            let mut request = request();
            request.files.push(FileChange::new(path, "x"));
            assert!(
                request.validate().is_err(),
                "`{path}` must not be written by a publish"
            );
        }

        let mut request = request();
        request
            .files
            .push(FileChange::new(".github/workflows/ci.yml", "on: push\n"));
        request.validate().expect("a normal dot-directory is fine");
    }

    #[test]
    fn a_url_with_credentials_is_rejected() {
        let url = Url::parse("https://user:pass@github.com/o/r").expect("url");
        let error = RepositoryRef::new(RepositoryProviderKind::GitHub, "github.com", "o", "r", url)
            .expect_err("userinfo must be rejected");
        assert!(error.to_string().contains("user name"));
    }

    #[test]
    fn generic_url_splits_owner_and_name() {
        let url = Url::parse("https://codeberg.org/some/group/pack.git").expect("url");
        let repository = RepositoryRef::from_git_url(url).expect("repository");
        assert_eq!(repository.owner, "some/group");
        assert_eq!(repository.name, "pack");
        assert_eq!(repository.provider, RepositoryProviderKind::GenericGit);
    }
}
