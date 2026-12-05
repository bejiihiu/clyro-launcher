//! The [`RepositoryProvider`] implementation and the publish flow.
//!
//! Publishing uses the Git Data API, not the Contents API:
//!
//! 1. resolve the branch head (the parent commit),
//! 2. create one blob per changed file,
//! 3. create one tree with `base_tree` set to the parent tree,
//! 4. create one commit with that tree,
//! 5. fast-forward the branch ref (`force = false`),
//! 6. create the tag object and ref,
//! 7. create the release and upload its assets.
//!
//! The Contents API writes one commit per file and would expose a half-published
//! pack to anyone reading the branch, so it is not used anywhere.

use async_trait::async_trait;
use repository_api::{
    BranchInfo, CHANNEL_POINTER_PATH, ChannelPointers, FileContent, PackReleaseInfo,
    PublishRequest, PublishedRelease, ReleaseAssetInfo, ReleaseSelector, RepositoryError,
    RepositoryInfo, RepositoryProvider, RepositoryProviderKind, RepositoryRef, RepositoryResult,
    TagInfo, repository_path_from_path, validate_owner, validate_repository_name,
    validate_repository_path,
};
use reqwest::Method;
use serde_json::json;
use url::Url;

use crate::client::{GitHubClient, PROVIDER, Resource, SendOptions, decode_base64, encode_base64};
use crate::models::{
    AnnotatedTagWire, BlobWire, BranchWire, CommitInfoWire, ContentsWire, CreateCommit, CreateRef,
    CreateRelease, CreateRepositoryBody, CreateTag, CreateTree, CreatedCommitWire, CreatedTagWire,
    GitBlobWire, GitCommitWire, GitIdentity, RefWire, ReleaseAssetWire, ReleaseWire,
    RepositoryWire, TagWire, TreeEntry, TreeWire, UpdateRef,
};

/// Name used when a release asset has no host-provided download URL.
const RELEASES_DOWNLOAD_PATH: &str = "releases/download";

/// Release page path used when the API omits `html_url`.
const RELEASE_PAGE_PATH: &str = "releases/tag";

/// Optional repository creation used by the publish wizard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateRepositoryRequest {
    /// Organisation to create the repository in. `None` means the token owner.
    pub owner: Option<String>,
    /// Repository name.
    pub name: String,
    /// Short description.
    pub description: String,
    /// Private repository.
    pub private: bool,
}

impl CreateRepositoryRequest {
    /// A private repository in the token owner's account.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            owner: None,
            name: name.into(),
            description: String::new(),
            private: true,
        }
    }

    /// Validates the request before the API call.
    pub fn validate(&self) -> RepositoryResult<()> {
        validate_repository_name(&self.name)?;
        if let Some(owner) = &self.owner {
            validate_owner(owner)?;
            if owner.contains('/') {
                return Err(RepositoryError::validation(
                    "a GitHub organisation is a single name, not a path",
                ));
            }
        }
        if self.description.chars().count() > 350 {
            return Err(RepositoryError::validation(
                "a repository description is limited to 350 characters",
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl RepositoryProvider for GitHubClient {
    fn provider(&self) -> RepositoryProviderKind {
        PROVIDER
    }

    async fn inspect(&self, repository: &RepositoryRef) -> RepositoryResult<RepositoryInfo> {
        repository.validate()?;
        self.ensure_provider(repository)?;
        let wire: RepositoryWire = self
            .get_json(
                repo_url(self, repository, &[])?,
                "inspect the repository",
                Resource {
                    kind: "repository",
                    id: &repository.full_name(),
                },
            )
            .await?;
        Ok(RepositoryInfo {
            default_branch: wire.default_branch,
            private: wire.private,
            description: wire.description,
            web_url: parse_url(&wire.html_url, "repository web URL")?,
        })
    }

    async fn branches(&self, repository: &RepositoryRef) -> RepositoryResult<Vec<BranchInfo>> {
        repository.validate()?;
        self.ensure_provider(repository)?;
        let mut url = repo_url(self, repository, &["branches"])?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let wires: Vec<BranchWire> = self
            .get_collection(
                url,
                "list the branches",
                Resource {
                    kind: "branch",
                    id: &repository.full_name(),
                },
            )
            .await?;
        Ok(wires
            .into_iter()
            .map(|wire| BranchInfo {
                name: wire.name,
                commit: wire.commit.sha,
                protected: wire.protected,
            })
            .collect())
    }

    async fn tags(&self, repository: &RepositoryRef) -> RepositoryResult<Vec<TagInfo>> {
        repository.validate()?;
        self.ensure_provider(repository)?;
        let mut url = repo_url(self, repository, &["tags"])?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let wires: Vec<TagWire> = self
            .get_collection(
                url,
                "list the tags",
                Resource {
                    kind: "tag",
                    id: &repository.full_name(),
                },
            )
            .await?;
        Ok(wires
            .into_iter()
            .map(|wire| TagInfo {
                name: wire.name,
                commit: wire.commit.sha,
            })
            .collect())
    }

    async fn fetch_release(
        &self,
        repository: &RepositoryRef,
        selector: ReleaseSelector,
    ) -> RepositoryResult<PackReleaseInfo> {
        repository.validate()?;
        self.ensure_provider(repository)?;
        selector.validate()?;
        match selector {
            ReleaseSelector::Latest => match self.latest_release(repository).await {
                Ok(release) => self.release_info(repository, release).await,
                Err(RepositoryError::NotFound { .. }) => {
                    // a repository with tags but no releases is still usable; the
                    // git tag is the documented baseline for a pack version
                    let tag = self.newest_tag(repository).await?;
                    self.release_from_tag(repository, &tag).await
                }
                Err(error) => Err(error),
            },
            ReleaseSelector::Tag(tag) => match self.release_by_tag(repository, &tag).await {
                Ok(release) => self.release_info(repository, release).await,
                Err(RepositoryError::NotFound { .. }) => {
                    self.release_from_tag(repository, &tag).await
                }
                Err(error) => Err(error),
            },
            ReleaseSelector::Channel(channel) => {
                let pointers = self.channel_pointers(repository).await?;
                let tag = pointers
                    .tag_for(&channel)
                    .ok_or_else(|| RepositoryError::NotFound {
                        provider: PROVIDER,
                        kind: "channel",
                        id: channel.as_str().to_owned(),
                    })?;
                let tag = tag.to_owned();
                match self.release_by_tag(repository, &tag).await {
                    Ok(release) => self.release_info(repository, release).await,
                    Err(RepositoryError::NotFound { .. }) => {
                        self.release_from_tag(repository, &tag).await
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    async fn publish(&self, request: &PublishRequest) -> RepositoryResult<PublishedRelease> {
        request.validate()?;
        self.ensure_provider(&request.repository)?;
        self.require_authorization("publish").await?;
        let repository = &request.repository;

        let head = self.branch_head(repository, &request.branch).await?;
        let parent = match (&head, &request.base_commit) {
            (Some(head), Some(base)) if head != base => {
                return Err(RepositoryError::Conflict {
                    provider: PROVIDER,
                    detail: format!(
                        "the branch `{}` moved: the request is based on {base}, the head is {head}",
                        request.branch
                    ),
                });
            }
            (None, Some(base)) => {
                return Err(RepositoryError::Conflict {
                    provider: PROVIDER,
                    detail: format!(
                        "the branch `{}` does not exist, so base {base} cannot be a fast-forward",
                        request.branch
                    ),
                });
            }
            (Some(head), _) => Some(head.clone()),
            (None, None) => None,
        };

        let mut deletion_paths = Vec::with_capacity(request.deletions.len());
        if !request.deletions.is_empty() {
            if parent.is_none() {
                return Err(RepositoryError::validation(
                    "cannot delete files while the branch has no commits",
                ));
            }
            for path in &request.deletions {
                let normalized = repository_path_from_path(path)?;
                // GitHub refuses to delete a missing path, and a pruning request
                // may race with an earlier publish. A path that is already gone
                // is a no-op, not a failure.
                if self
                    .file_exists(repository, &normalized, &request.branch)
                    .await?
                {
                    deletion_paths.push(normalized);
                } else {
                    tracing::debug!(
                        path = %normalized,
                        "skipping a deletion for a file that is already absent"
                    );
                }
            }
        }
        if request.files.is_empty()
            && deletion_paths.is_empty()
            && request.tag.is_none()
            && request.release.is_none()
        {
            return Err(RepositoryError::validation(
                "every requested deletion is already absent, so there is nothing to commit",
            ));
        }

        let commit_sha = if request.files.is_empty() && deletion_paths.is_empty() {
            // a tag-only or release-only publish does not need an empty commit;
            // the branch head is already the target
            parent.clone().ok_or_else(|| {
                RepositoryError::validation(
                    "a tag or release needs at least one file when the branch has no commits",
                )
            })?
        } else {
            let base_tree = match &parent {
                Some(commit) => Some(self.commit_tree(repository, commit).await?),
                None => None,
            };
            let mut tree_entries = Vec::with_capacity(request.files.len() + deletion_paths.len());
            let mut blob_shas = Vec::with_capacity(request.files.len());
            for file in &request.files {
                let sha = self.create_blob(repository, &file.bytes).await?;
                blob_shas.push(sha);
            }
            for (file, sha) in request.files.iter().zip(&blob_shas) {
                tree_entries.push(TreeEntry {
                    path: &file.path,
                    mode: "100644",
                    kind: "blob",
                    sha: Some(sha.as_str()),
                });
            }
            for path in &deletion_paths {
                tree_entries.push(TreeEntry {
                    path,
                    mode: "100644",
                    kind: "blob",
                    sha: None,
                });
            }

            let tree_sha = match &base_tree {
                Some(tree) => {
                    self.create_tree(repository, Some(tree), &tree_entries)
                        .await?
                }
                None => self.create_tree(repository, None, &tree_entries).await?,
            };

            let parents: Vec<&str> = parent.iter().map(String::as_str).collect();
            let commit = self
                .create_commit(
                    repository,
                    &request.commit_message,
                    &tree_sha,
                    &parents,
                    &request.author.name,
                    &request.author.email,
                )
                .await?;
            self.update_branch(
                repository,
                &request.branch,
                &commit,
                parent.is_some(),
                request.force,
            )
            .await?;
            commit
        };

        let mut tag_name = None;
        if let Some(tag) = &request.tag {
            self.create_tag(
                repository,
                tag,
                &commit_sha,
                &request.author.name,
                &request.author.email,
            )
            .await?;
            tag_name = Some(tag.name.clone());
        }

        let mut release_url = None;
        let mut assets = Vec::new();
        if let Some(release) = &request.release {
            let tag = tag_name
                .as_deref()
                .ok_or_else(|| RepositoryError::validation("a release needs a tag to attach to"))?;
            let (id, url) = self
                .create_release(repository, tag, &commit_sha, release)
                .await?;
            release_url = Some(url);
            for asset in &release.assets {
                let uploaded = self
                    .upload_release_asset(repository, id, tag, asset)
                    .await?;
                assets.push(uploaded);
            }
        }

        Ok(PublishedRelease {
            commit: commit_sha,
            tag: tag_name,
            release_url,
            assets,
        })
    }

    async fn read_file(
        &self,
        repository: &RepositoryRef,
        path: &str,
        reference: Option<&str>,
    ) -> RepositoryResult<FileContent> {
        repository.validate()?;
        self.ensure_provider(repository)?;
        validate_repository_path(path)?;
        if let Some(reference) = reference
            && reference.trim().is_empty()
        {
            return Err(RepositoryError::validation(
                "the reference must not be empty",
            ));
        }

        let mut segments = vec![
            "repos",
            repository.owner.as_str(),
            repository.name.as_str(),
            "contents",
        ];
        segments.extend(path.split('/'));
        let mut url = self.api(&segments)?;
        if let Some(reference) = reference {
            url.query_pairs_mut().append_pair("ref", reference);
        }

        let value: serde_json::Value = self
            .get_json(
                url,
                "read a file",
                Resource {
                    kind: "file",
                    id: path,
                },
            )
            .await?;
        if value.is_array() {
            return Err(RepositoryError::parse(
                PROVIDER,
                path,
                "the path is a directory, not a file",
            ));
        }
        let wire: ContentsWire = serde_json::from_value(value).map_err(|error| {
            RepositoryError::parse(
                PROVIDER,
                path,
                format!("unexpected contents shape: {error}"),
            )
        })?;
        if wire.kind != "file" {
            return Err(RepositoryError::parse(
                PROVIDER,
                path,
                format!("the path is a `{}`, not a file", wire.kind),
            ));
        }

        let bytes = match wire.encoding.as_deref() {
            Some("base64") => decode_base64(wire.content.as_deref().unwrap_or_default())?,
            Some("none") | None if wire.size > 0 => self.blob_bytes(repository, &wire.sha).await?,
            _ => Vec::new(),
        };
        let commit = self.commit_id(repository, reference).await?;
        Ok(FileContent {
            path: path.to_owned(),
            commit,
            bytes,
        })
    }
}

impl GitHubClient {
    /// Creates a repository for the publish wizard.
    ///
    /// Requires a token with `repo` scope (or `administration:write` for a
    /// fine-grained token).
    pub async fn create_repository(
        &self,
        request: &CreateRepositoryRequest,
    ) -> RepositoryResult<RepositoryInfo> {
        request.validate()?;
        self.require_authorization("create a repository").await?;
        let body = CreateRepositoryBody {
            name: &request.name,
            description: &request.description,
            private: request.private,
            auto_init: false,
        };
        let value = serde_json::to_value(body).map_err(|error| {
            RepositoryError::validation(format!("cannot encode the repository request: {error}"))
        })?;
        let url = match &request.owner {
            Some(owner) => self.api(&["orgs", owner, "repos"])?,
            None => self.api(&["user", "repos"])?,
        };
        let wire: RepositoryWire = self
            .json(
                Method::POST,
                url,
                "create a repository",
                Resource {
                    kind: "repository",
                    id: &request.name,
                },
                Some(&value),
                SendOptions::write_once(),
            )
            .await?;
        Ok(RepositoryInfo {
            default_branch: wire.default_branch,
            private: wire.private,
            description: wire.description,
            web_url: parse_url(&wire.html_url, "repository web URL")?,
        })
    }

    fn ensure_provider(&self, repository: &RepositoryRef) -> RepositoryResult<()> {
        if repository.provider == PROVIDER {
            Ok(())
        } else {
            Err(RepositoryError::validation(format!(
                "this client speaks GitHub, not {}",
                repository.provider
            )))
        }
    }

    async fn latest_release(&self, repository: &RepositoryRef) -> RepositoryResult<ReleaseWire> {
        let url = repo_url(self, repository, &["releases", "latest"])?;
        self.get_json(
            url,
            "read the latest release",
            Resource {
                kind: "release",
                id: "latest",
            },
        )
        .await
    }

    async fn release_by_tag(
        &self,
        repository: &RepositoryRef,
        tag: &str,
    ) -> RepositoryResult<ReleaseWire> {
        let url = repo_url(self, repository, &["releases", "tags", tag])?;
        self.get_json(
            url,
            "read a release by tag",
            Resource {
                kind: "release",
                id: tag,
            },
        )
        .await
    }

    async fn newest_tag(&self, repository: &RepositoryRef) -> RepositoryResult<String> {
        let mut url = repo_url(self, repository, &["tags"])?;
        url.query_pairs_mut().append_pair("per_page", "1");
        let wires: Vec<TagWire> = self
            .get_collection(
                url,
                "list the tags",
                Resource {
                    kind: "tag",
                    id: &repository.full_name(),
                },
            )
            .await?;
        wires
            .into_iter()
            .next()
            .map(|wire| wire.name)
            .ok_or_else(|| RepositoryError::NotFound {
                provider: PROVIDER,
                kind: "release",
                id: "latest".to_owned(),
            })
    }

    async fn release_info(
        &self,
        repository: &RepositoryRef,
        release: ReleaseWire,
    ) -> RepositoryResult<PackReleaseInfo> {
        let commit = self.tag_commit(repository, &release.tag_name).await?;
        let mut assets = Vec::new();
        for asset in &release.assets {
            match asset_info(repository, &release.tag_name, asset) {
                Some(info) => assets.push(info),
                None => tracing::debug!(
                    asset = %asset.name,
                    "github asset has no download URL, skipping"
                ),
            }
        }
        Ok(PackReleaseInfo {
            tag: release.tag_name.clone(),
            name: release.name.unwrap_or_else(|| release.tag_name.clone()),
            body: release.body.unwrap_or_default(),
            prerelease: release.prerelease,
            assets,
            commit,
        })
    }

    async fn release_from_tag(
        &self,
        repository: &RepositoryRef,
        tag: &str,
    ) -> RepositoryResult<PackReleaseInfo> {
        let commit = self.tag_commit(repository, tag).await?;
        Ok(PackReleaseInfo {
            tag: tag.to_owned(),
            name: tag.to_owned(),
            body: String::new(),
            prerelease: false,
            assets: Vec::new(),
            commit,
        })
    }

    async fn channel_pointers(
        &self,
        repository: &RepositoryRef,
    ) -> RepositoryResult<ChannelPointers> {
        let file = self
            .read_file(repository, CHANNEL_POINTER_PATH, None)
            .await?;
        ChannelPointers::parse(&file.bytes)
    }

    async fn file_exists(
        &self,
        repository: &RepositoryRef,
        path: &str,
        reference: &str,
    ) -> RepositoryResult<bool> {
        let mut segments = vec![
            "repos",
            repository.owner.as_str(),
            repository.name.as_str(),
            "contents",
        ];
        segments.extend(path.split('/'));
        let mut url = self.api(&segments)?;
        url.query_pairs_mut().append_pair("ref", reference);
        match self
            .get_json::<serde_json::Value>(
                url,
                "check a file",
                Resource {
                    kind: "file",
                    id: path,
                },
            )
            .await
        {
            Ok(value) => Ok(!value.is_array()),
            Err(RepositoryError::NotFound { .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn branch_head(
        &self,
        repository: &RepositoryRef,
        branch: &str,
    ) -> RepositoryResult<Option<String>> {
        let url = ref_url(self, repository, "heads", branch)?;
        match self
            .get_json::<RefWire>(
                url,
                "resolve the branch",
                Resource {
                    kind: "branch",
                    id: branch,
                },
            )
            .await
        {
            Ok(wire) => Ok(Some(wire.object.sha)),
            Err(RepositoryError::NotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn commit_tree(
        &self,
        repository: &RepositoryRef,
        commit: &str,
    ) -> RepositoryResult<String> {
        let url = repo_url(self, repository, &["git", "commits", commit])?;
        let wire: GitCommitWire = self
            .get_json(
                url,
                "read the base commit",
                Resource {
                    kind: "commit",
                    id: commit,
                },
            )
            .await?;
        Ok(wire.tree.sha)
    }

    async fn create_blob(
        &self,
        repository: &RepositoryRef,
        bytes: &[u8],
    ) -> RepositoryResult<String> {
        let url = repo_url(self, repository, &["git", "blobs"])?;
        let body = match std::str::from_utf8(bytes) {
            Ok(text) => json!({ "content": text, "encoding": "utf-8" }),
            Err(_) => json!({ "content": encode_base64(bytes), "encoding": "base64" }),
        };
        let wire: BlobWire = self
            .json(
                Method::POST,
                url,
                "create a blob",
                Resource {
                    kind: "blob",
                    id: "file",
                },
                Some(&body),
                SendOptions::idempotent_write(),
            )
            .await?;
        Ok(wire.sha)
    }

    async fn create_tree(
        &self,
        repository: &RepositoryRef,
        base_tree: Option<&str>,
        entries: &[TreeEntry<'_>],
    ) -> RepositoryResult<String> {
        let url = repo_url(self, repository, &["git", "trees"])?;
        let body = CreateTree {
            base_tree,
            tree: entries,
        };
        let value = serde_json::to_value(&body).map_err(|error| {
            RepositoryError::validation(format!("cannot encode the tree request: {error}"))
        })?;
        let wire: TreeWire = self
            .json(
                Method::POST,
                url,
                "create a tree",
                Resource {
                    kind: "tree",
                    id: "publish",
                },
                Some(&value),
                SendOptions::idempotent_write(),
            )
            .await?;
        Ok(wire.sha)
    }

    async fn create_commit(
        &self,
        repository: &RepositoryRef,
        message: &str,
        tree: &str,
        parents: &[&str],
        name: &str,
        email: &str,
    ) -> RepositoryResult<String> {
        let url = repo_url(self, repository, &["git", "commits"])?;
        let identity = GitIdentity { name, email };
        let body = CreateCommit {
            message,
            tree,
            parents,
            author: &identity,
            committer: &identity,
        };
        let value = serde_json::to_value(&body).map_err(|error| {
            RepositoryError::validation(format!("cannot encode the commit request: {error}"))
        })?;
        let wire: CreatedCommitWire = self
            .json(
                Method::POST,
                url,
                "create a commit",
                Resource {
                    kind: "commit",
                    id: "publish",
                },
                Some(&value),
                // a retry can leave an unreachable duplicate commit, never a
                // wrong tree: the parent, tree and message are fixed
                SendOptions::idempotent_write(),
            )
            .await?;
        Ok(wire.sha)
    }

    async fn update_branch(
        &self,
        repository: &RepositoryRef,
        branch: &str,
        commit: &str,
        existed: bool,
        force: bool,
    ) -> RepositoryResult<()> {
        if !existed {
            // create the first branch of an empty repository; no fast-forward to check
            let url = repo_url(self, repository, &["git", "refs"])?;
            let reference = format!("refs/heads/{branch}");
            let body = CreateRef {
                reference: &reference,
                sha: commit,
            };
            let value = serde_json::to_value(&body).map_err(|error| {
                RepositoryError::validation(format!("cannot encode the ref request: {error}"))
            })?;
            let _: RefWire = self
                .json(
                    Method::POST,
                    url,
                    "create the branch",
                    Resource {
                        kind: "branch",
                        id: branch,
                    },
                    Some(&value),
                    SendOptions::idempotent_write(),
                )
                .await?;
            return Ok(());
        }

        let url = ref_url(self, repository, "heads", branch)?;
        let body = UpdateRef { sha: commit, force };
        let value = serde_json::to_value(&body).map_err(|error| {
            RepositoryError::validation(format!("cannot encode the ref update: {error}"))
        })?;
        let _: crate::models::RefWire = self
            .json(
                Method::PATCH,
                url,
                "update the branch",
                Resource {
                    kind: "branch",
                    id: branch,
                },
                Some(&value),
                SendOptions {
                    idempotent: true,
                    cache: false,
                    conflict_on_422: true,
                },
            )
            .await?;
        Ok(())
    }

    async fn create_tag(
        &self,
        repository: &RepositoryRef,
        tag: &repository_api::TagRequest,
        commit: &str,
        name: &str,
        email: &str,
    ) -> RepositoryResult<()> {
        let reference = format!("refs/tags/{}", tag.name);
        let target = if tag.annotated {
            let url = repo_url(self, repository, &["git", "tags"])?;
            let tagger = GitIdentity { name, email };
            let body = CreateTag {
                tag: &tag.name,
                message: &tag.message,
                object: commit,
                kind: "commit",
                tagger: &tagger,
            };
            let value = serde_json::to_value(&body).map_err(|error| {
                RepositoryError::validation(format!("cannot encode the tag request: {error}"))
            })?;
            let wire: CreatedTagWire = self
                .json(
                    Method::POST,
                    url,
                    "create an annotated tag",
                    Resource {
                        kind: "tag",
                        id: &tag.name,
                    },
                    Some(&value),
                    SendOptions::write_once(),
                )
                .await?;
            wire.sha
        } else {
            commit.to_owned()
        };

        let url = repo_url(self, repository, &["git", "refs"])?;
        let body = CreateRef {
            reference: &reference,
            sha: &target,
        };
        let value = serde_json::to_value(&body).map_err(|error| {
            RepositoryError::validation(format!("cannot encode the tag ref: {error}"))
        })?;
        let _: RefWire = self
            .json(
                Method::POST,
                url,
                "create the tag ref",
                Resource {
                    kind: "tag",
                    id: &tag.name,
                },
                Some(&value),
                SendOptions {
                    idempotent: false,
                    cache: false,
                    conflict_on_422: true,
                },
            )
            .await?;
        Ok(())
    }

    async fn create_release(
        &self,
        repository: &RepositoryRef,
        tag: &str,
        commit: &str,
        release: &repository_api::ReleaseRequest,
    ) -> RepositoryResult<(u64, Url)> {
        let url = repo_url(self, repository, &["releases"])?;
        let body = CreateRelease {
            tag_name: tag,
            target_commitish: Some(commit),
            name: &release.name,
            body: &release.body,
            draft: false,
            prerelease: release.prerelease,
            generate_release_notes: false,
        };
        let value = serde_json::to_value(&body).map_err(|error| {
            RepositoryError::validation(format!("cannot encode the release request: {error}"))
        })?;
        let wire: ReleaseWire = self
            .json(
                Method::POST,
                url,
                "create a release",
                Resource {
                    kind: "release",
                    id: tag,
                },
                Some(&value),
                SendOptions::write_once(),
            )
            .await?;
        let release_url = match wire.html_url.as_deref() {
            Some(raw) => parse_url(raw, "release URL")?,
            None => repository
                .url
                .join(&format!("{RELEASE_PAGE_PATH}/{tag}"))
                .map_err(|error| {
                    RepositoryError::parse(PROVIDER, "release", format!("bad release URL: {error}"))
                })?,
        };
        Ok((wire.id, release_url))
    }

    async fn upload_release_asset(
        &self,
        repository: &RepositoryRef,
        release_id: u64,
        tag: &str,
        asset: &repository_api::ReleaseAsset,
    ) -> RepositoryResult<ReleaseAssetInfo> {
        let mut url = self.upload_endpoint(&[
            "repos",
            &repository.owner,
            &repository.name,
            "releases",
            &release_id.to_string(),
            "assets",
        ])?;
        url.query_pairs_mut().append_pair("name", &asset.name);
        let bytes = self
            .upload_asset(url, &asset.content_type, &asset.bytes)
            .await?;
        let wire: ReleaseAssetWire = serde_json::from_slice(&bytes).map_err(|error| {
            RepositoryError::parse(
                PROVIDER,
                asset.name.as_str(),
                format!("invalid asset response: {error}"),
            )
        })?;
        match asset_info(repository, tag, &wire) {
            Some(info) => Ok(info),
            None => Ok(ReleaseAssetInfo {
                name: asset.name.clone(),
                download_url: repository
                    .url
                    .join(&format!(
                        "{RELEASES_DOWNLOAD_PATH}/{tag}/{}",
                        path_segment(&asset.name)
                    ))
                    .map_err(|error| {
                        RepositoryError::parse(
                            PROVIDER,
                            asset.name.as_str(),
                            format!("bad asset URL: {error}"),
                        )
                    })?,
                size: asset.bytes.len() as u64,
                content_type: Some(asset.content_type.clone()),
            }),
        }
    }

    /// Reads the full blob bytes for a file too large for the contents endpoint.
    async fn blob_bytes(&self, repository: &RepositoryRef, sha: &str) -> RepositoryResult<Vec<u8>> {
        let url = repo_url(self, repository, &["git", "blobs", sha])?;
        let wire: GitBlobWire = self
            .get_json(
                url,
                "read a blob",
                Resource {
                    kind: "file",
                    id: sha,
                },
            )
            .await?;
        if wire.encoding != "base64" {
            return Err(RepositoryError::parse(
                PROVIDER,
                sha,
                format!("unexpected blob encoding `{}`", wire.encoding),
            ));
        }
        decode_base64(&wire.content)
    }

    async fn tag_commit(&self, repository: &RepositoryRef, tag: &str) -> RepositoryResult<String> {
        let url = ref_url(self, repository, "tags", tag)?;
        let reference: crate::models::RefWire = self
            .get_json(
                url,
                "resolve the tag",
                Resource {
                    kind: "tag",
                    id: tag,
                },
            )
            .await?;
        if reference.object.kind != "tag" {
            return Ok(reference.object.sha);
        }
        let url = repo_url(self, repository, &["git", "tags", &reference.object.sha])?;
        let annotated: AnnotatedTagWire = self
            .get_json(
                url,
                "read the annotated tag",
                Resource {
                    kind: "tag",
                    id: tag,
                },
            )
            .await?;
        Ok(annotated.object.sha)
    }

    /// Commit a reference resolves to. A full commit id is already the answer.
    async fn commit_id(
        &self,
        repository: &RepositoryRef,
        reference: Option<&str>,
    ) -> RepositoryResult<String> {
        let reference = match reference {
            Some(reference) if is_full_commit(reference) => return Ok(reference.to_owned()),
            Some(reference) => reference.to_owned(),
            None => {
                let wire: RepositoryWire = self
                    .get_json(
                        repo_url(self, repository, &[])?,
                        "inspect the repository",
                        Resource {
                            kind: "repository",
                            id: &repository.full_name(),
                        },
                    )
                    .await?;
                wire.default_branch
            }
        };

        let mut segments = vec![
            "repos",
            repository.owner.as_str(),
            repository.name.as_str(),
            "commits",
        ];
        segments.extend(reference.split('/'));
        let url = self.api(&segments)?;
        let wire: CommitInfoWire = self
            .get_json(
                url,
                "resolve a commit",
                Resource {
                    kind: "commit",
                    id: &reference,
                },
            )
            .await?;
        Ok(wire.sha)
    }
}

fn repo_url(
    client: &GitHubClient,
    repository: &RepositoryRef,
    tail: &[&str],
) -> RepositoryResult<Url> {
    let mut segments = vec!["repos", repository.owner.as_str(), repository.name.as_str()];
    segments.extend_from_slice(tail);
    client.api(&segments)
}

/// Builds `/repos/{owner}/{repo}/git/ref/{namespace}/{name}`, keeping `/` in a
/// ref name as a path separator because GitHub routes nested refs that way.
fn ref_url(
    client: &GitHubClient,
    repository: &RepositoryRef,
    namespace: &str,
    name: &str,
) -> RepositoryResult<Url> {
    let mut segments = vec![
        "repos",
        repository.owner.as_str(),
        repository.name.as_str(),
        "git",
        "ref",
        namespace,
    ];
    segments.extend(name.split('/'));
    client.api(&segments)
}

fn asset_info(
    repository: &RepositoryRef,
    tag: &str,
    asset: &ReleaseAssetWire,
) -> Option<ReleaseAssetInfo> {
    let download_url = match asset.browser_download_url.as_deref() {
        Some(raw) => Url::parse(raw).ok(),
        None => repository
            .url
            .join(&format!(
                "{RELEASES_DOWNLOAD_PATH}/{tag}/{}",
                path_segment(&asset.name)
            ))
            .ok(),
    }?;
    Some(ReleaseAssetInfo {
        name: asset.name.clone(),
        download_url,
        size: asset.size,
        content_type: asset.content_type.clone(),
    })
}

fn parse_url(raw: &str, what: &str) -> RepositoryResult<Url> {
    Url::parse(raw).map_err(|error| {
        RepositoryError::parse(PROVIDER, what, format!("unexpected URL `{raw}`: {error}"))
    })
}

/// Percent-encodes one path segment for the download URL.
fn path_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn is_full_commit(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_path_segments_are_encoded() {
        assert_eq!(path_segment("pack.lpack"), "pack.lpack");
        assert_eq!(path_segment("a b.zip"), "a%20b.zip");
        assert_eq!(path_segment("a/b"), "a%2Fb");
    }

    #[test]
    fn full_commit_detection() {
        assert!(is_full_commit(&"a".repeat(40)));
        assert!(is_full_commit(&"A".repeat(64)));
        assert!(!is_full_commit("main"));
        assert!(!is_full_commit(&"g".repeat(40)));
    }

    #[test]
    fn repository_creation_is_validated() {
        let mut request = CreateRepositoryRequest::new("pack");
        request.validate().expect("valid");
        request.owner = Some("org/sub".to_owned());
        assert!(request.validate().is_err());
        request.owner = None;
        request.name = "pack.git".to_owned();
        assert!(request.validate().is_err());
    }
}
