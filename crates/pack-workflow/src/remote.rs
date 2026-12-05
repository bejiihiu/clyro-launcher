//! Remote pack releases.
//!
//! An update compares against an *immutable* remote state. A channel is only a
//! pointer: it resolves to one tag, and the tag resolves to one commit. Documents
//! are always read at that commit, never at a moving branch head.
//!
//! Two implementations are provided: [`RepositoryRemote`] over the hosting
//! provider contract (GitHub/GitLab) and [`GitPackRemote`] over a local clone
//! cache. Both parse and validate the documents with the same code, so a Git
//! repository and a hosted repository cannot drift in how they are interpreted.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use pack_core::{PackLock, PackManifest, ReleaseChannel};
use pack_lock::LockDigest;
use pack_sync::OverrideScope;
use repository_api::{ReleaseSelector, RepositoryProvider, RepositoryRef};
use repository_git::{CachedRepository, CommitId, RefSelector, read_file_at, resolve};
use semver::Version;

use crate::error::WorkflowError;

/// Largest `pack.toml` or `pack.lock.json` accepted from a remote.
pub const MAX_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;
/// Largest override file accepted from a remote.
pub const MAX_OVERRIDE_BYTES: u64 = 64 * 1024 * 1024;

/// How the caller asks for a remote release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteSelector {
    /// The host's latest release, with a tag fallback.
    Latest,
    /// One exact tag.
    Tag(String),
    /// A channel pointer from `.clyro/channels.json`.
    Channel(ReleaseChannel),
}

impl RemoteSelector {
    /// Channel this selector follows, when it follows one.
    pub const fn channel(&self) -> Option<&ReleaseChannel> {
        match self {
            Self::Channel(channel) => Some(channel),
            _ => None,
        }
    }

    /// Human label for logs and reviews.
    pub fn label(&self) -> String {
        match self {
            Self::Latest => "latest".to_owned(),
            Self::Tag(tag) => format!("tag {tag}"),
            Self::Channel(channel) => format!("channel {channel}"),
        }
    }
}

/// A remote release read at an immutable commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRemote {
    /// Immutable commit the documents were read at.
    pub reference: String,
    /// Tag that produced the commit, when the selector used one.
    pub tag: Option<String>,
    /// Commit id, when the transport reported one.
    pub commit: Option<String>,
    /// Parsed `pack.toml`.
    pub manifest: PackManifest,
    /// Parsed `pack.lock.json`.
    pub lock: PackLock,
    /// Canonical digest of the lock.
    pub digest: LockDigest,
}

impl ResolvedRemote {
    /// Builds a release from already-parsed documents and validates it.
    pub fn new(
        reference: impl Into<String>,
        tag: Option<String>,
        commit: Option<String>,
        manifest: PackManifest,
        lock: PackLock,
    ) -> Result<Self, WorkflowError> {
        let digest = validate_remote(&manifest, &lock)?;
        Ok(Self {
            reference: reference.into(),
            tag,
            commit,
            manifest,
            lock,
            digest,
        })
    }

    /// Parses both documents and validates them against each other.
    pub fn from_documents(
        reference: impl Into<String>,
        tag: Option<String>,
        commit: Option<String>,
        manifest_bytes: &[u8],
        lock_bytes: &[u8],
    ) -> Result<Self, WorkflowError> {
        let manifest_text = decode(manifest_bytes, "pack.toml")?;
        let lock_text = decode(lock_bytes, "pack.lock.json")?;
        let manifest = pack_core::io::parse_manifest(manifest_text)?.manifest;
        let lock = pack_core::io::parse_lock(lock_text)?.lock;
        Self::new(reference, tag, commit, manifest, lock)
    }

    /// Pack version of the release.
    pub fn version(&self) -> &Version {
        &self.lock.pack.version
    }

    /// Digest in the document form (`sha256:<hex>`).
    pub fn digest_string(&self) -> String {
        self.digest.to_string()
    }
}

fn validate_remote(manifest: &PackManifest, lock: &PackLock) -> Result<LockDigest, WorkflowError> {
    if lock.stage.is_draft() {
        return Err(WorkflowError::DraftRelease {
            pack: lock.pack.id.to_string(),
            version: lock.pack.version.to_string(),
        });
    }
    if lock.pack.id != manifest.id {
        return Err(WorkflowError::InconsistentRemote {
            detail: format!(
                "pack.toml describes `{}` but the lock describes `{}`",
                manifest.id, lock.pack.id
            ),
        });
    }
    if lock.pack.version != manifest.version {
        return Err(WorkflowError::InconsistentRemote {
            detail: format!(
                "pack.toml version {} does not match lock version {}",
                manifest.version, lock.pack.version
            ),
        });
    }
    let verification = pack_lock::verify_lock(manifest, lock);
    if let Some(issue) = verification.errors().next() {
        return Err(WorkflowError::LockVerify {
            detail: issue.message.clone(),
        });
    }
    let digest = pack_lock::digest::compute(lock)?;
    if let Some(release) = &lock.release {
        if release.version != lock.pack.version {
            return Err(WorkflowError::InconsistentRemote {
                detail: format!(
                    "release block says {} but the lock says {}",
                    release.version, lock.pack.version
                ),
            });
        }
        if let Some(expected) = &release.lock_digest
            && expected != &digest
        {
            return Err(WorkflowError::LockDigestMismatch {
                expected: expected.to_string(),
                actual: digest.to_string(),
            });
        }
    }
    Ok(digest)
}

fn decode<'a>(bytes: &'a [u8], label: &str) -> Result<&'a str, WorkflowError> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(WorkflowError::InvalidInput {
            detail: format!("{label} is larger than {MAX_DOCUMENT_BYTES} bytes"),
        });
    }
    std::str::from_utf8(bytes).map_err(|error| WorkflowError::InvalidInput {
        detail: format!("{label} is not UTF-8: {error}"),
    })
}

/// Read access to a remote pack repository.
///
/// The trait is the seam tests replace with an in-memory repository; production
/// uses [`RepositoryRemote`] or [`GitPackRemote`]. All returned documents are
/// parsed and validated by [`ResolvedRemote`], so an implementation only moves
/// bytes.
#[async_trait]
pub trait PackRemote: Send + Sync {
    /// Resolves a selector to an immutable release and reads its documents.
    async fn resolve(&self, selector: &RemoteSelector) -> Result<ResolvedRemote, WorkflowError>;

    /// Reads one pack-owned file (embedded content, release metadata).
    async fn read_pack_file(
        &self,
        release: &ResolvedRemote,
        path: &str,
    ) -> Result<Vec<u8>, WorkflowError>;

    /// Reads one override file at the release reference.
    async fn read_override(
        &self,
        release: &ResolvedRemote,
        scope: OverrideScope,
        path: &str,
    ) -> Result<Vec<u8>, WorkflowError>;
}

/// Remote over a hosting provider (GitHub, GitLab).
pub struct RepositoryRemote {
    provider: Arc<dyn RepositoryProvider>,
    repository: RepositoryRef,
}

impl RepositoryRemote {
    /// Wraps a provider and a repository reference.
    pub fn new(provider: Arc<dyn RepositoryProvider>, repository: RepositoryRef) -> Self {
        Self {
            provider,
            repository,
        }
    }

    /// Repository this remote reads from.
    pub fn repository(&self) -> &RepositoryRef {
        &self.repository
    }

    fn selector(&self, selector: &RemoteSelector) -> ReleaseSelector {
        match selector {
            RemoteSelector::Latest => ReleaseSelector::Latest,
            RemoteSelector::Tag(tag) => ReleaseSelector::Tag(tag.clone()),
            RemoteSelector::Channel(channel) => ReleaseSelector::Channel(channel.clone()),
        }
    }
}

#[async_trait]
impl PackRemote for RepositoryRemote {
    async fn resolve(&self, selector: &RemoteSelector) -> Result<ResolvedRemote, WorkflowError> {
        let release = self
            .provider
            .fetch_release(&self.repository, self.selector(selector))
            .await?;
        let reference = release.commit.clone();
        let manifest = self
            .provider
            .read_file(&self.repository, "pack.toml", Some(&reference))
            .await?;
        let lock = self
            .provider
            .read_file(&self.repository, "pack.lock.json", Some(&reference))
            .await?;
        ResolvedRemote::from_documents(
            reference.clone(),
            Some(release.tag.clone()),
            Some(release.commit),
            &manifest.bytes,
            &lock.bytes,
        )
    }

    async fn read_pack_file(
        &self,
        release: &ResolvedRemote,
        path: &str,
    ) -> Result<Vec<u8>, WorkflowError> {
        validate_remote_path(path)?;
        let content = self
            .provider
            .read_file(&self.repository, path, Some(&release.reference))
            .await?;
        Ok(content.bytes)
    }

    async fn read_override(
        &self,
        release: &ResolvedRemote,
        scope: OverrideScope,
        path: &str,
    ) -> Result<Vec<u8>, WorkflowError> {
        self.read_pack_file(release, &override_path(scope, path))
            .await
    }
}

/// Remote over a local bare clone.
///
/// The cache is cloned and fetched by the caller (the launcher does that once per
/// repository); this type only reads immutable commits out of it.
pub struct GitPackRemote {
    repository: CachedRepository,
}

impl GitPackRemote {
    /// Wraps an already cloned repository.
    pub fn new(repository: CachedRepository) -> Self {
        Self { repository }
    }

    /// Clone cache this remote reads from.
    pub fn repository(&self) -> &CachedRepository {
        &self.repository
    }

    fn resolve_tag(&self, tag: &str) -> Result<CommitId, WorkflowError> {
        Ok(resolve(
            &self.repository,
            &RefSelector::Tag(tag.to_owned()),
        )?)
    }

    fn read_at(&self, commit: &CommitId, path: &Path) -> Result<Vec<u8>, WorkflowError> {
        Ok(read_file_at(&self.repository, commit, path, MAX_OVERRIDE_BYTES)?.data)
    }

    fn channel_tag(&self, channel: &ReleaseChannel) -> Result<String, WorkflowError> {
        let head = resolve(&self.repository, &RefSelector::Default)?;
        let bytes = self.read_at(&head, Path::new(repository_api::CHANNEL_POINTER_PATH))?;
        let pointers = repository_api::ChannelPointers::parse(&bytes)?;
        pointers
            .tag_for(channel)
            .map(str::to_owned)
            .ok_or_else(|| WorkflowError::MissingContent {
                path: repository_api::CHANNEL_POINTER_PATH.to_owned(),
                detail: format!("channel `{channel}` has no pointer"),
            })
    }
}

#[async_trait]
impl PackRemote for GitPackRemote {
    async fn resolve(&self, selector: &RemoteSelector) -> Result<ResolvedRemote, WorkflowError> {
        let (tag, commit) = match selector {
            RemoteSelector::Latest => {
                return Err(WorkflowError::InvalidInput {
                    detail:
                        "a local Git remote has no host release ordering; select a tag or channel"
                            .to_owned(),
                });
            }
            RemoteSelector::Tag(tag) => (tag.clone(), self.resolve_tag(tag)?),
            RemoteSelector::Channel(channel) => {
                let tag = self.channel_tag(channel)?;
                let commit = self.resolve_tag(&tag)?;
                (tag, commit)
            }
        };
        let manifest = self.read_at(&commit, Path::new("pack.toml"))?;
        let lock = self.read_at(&commit, Path::new("pack.lock.json"))?;
        ResolvedRemote::from_documents(
            commit.as_str(),
            Some(tag),
            Some(commit.to_string()),
            &manifest,
            &lock,
        )
    }

    async fn read_pack_file(
        &self,
        release: &ResolvedRemote,
        path: &str,
    ) -> Result<Vec<u8>, WorkflowError> {
        let commit = CommitId::parse(&release.reference)?;
        self.read_at(&commit, Path::new(path))
    }

    async fn read_override(
        &self,
        release: &ResolvedRemote,
        scope: OverrideScope,
        path: &str,
    ) -> Result<Vec<u8>, WorkflowError> {
        self.read_pack_file(release, &override_path(scope, path))
            .await
    }
}

/// Repository-relative path of one override file.
fn override_path(scope: OverrideScope, path: &str) -> String {
    format!("overrides/{}/{}", scope.as_str(), path)
}

/// Rejects absolute, parent-traversing and otherwise unsafe remote paths before
/// a provider is asked to read them.
fn validate_remote_path(path: &str) -> Result<(), WorkflowError> {
    launcher_utils::validate_relative_path(Path::new(path)).map_err(|error| {
        WorkflowError::InvalidInput {
            detail: format!("unsafe remote path `{path}`: {error}"),
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_describe_themselves() {
        assert_eq!(RemoteSelector::Latest.label(), "latest");
        assert_eq!(
            RemoteSelector::Channel(ReleaseChannel::Beta).label(),
            "channel beta"
        );
        assert_eq!(
            RemoteSelector::Tag("v1.0.0".to_owned()).label(),
            "tag v1.0.0"
        );
    }

    #[test]
    fn override_paths_are_layered() {
        assert_eq!(
            override_path(OverrideScope::Client, "options.txt"),
            "overrides/client/options.txt"
        );
    }
}
