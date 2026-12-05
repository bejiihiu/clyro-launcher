//! The [`RepositoryProvider`] implementation and the publish flow.
//!
//! Publishing uses one Commits API call with an `actions` array, so all files
//! land in one commit. The Contents API equivalents are never used: a pack is
//! `pack.toml`, `pack.lock.json` and a tree of overrides, and a reader must never
//! see half of it.
//!
//! GitLab cannot rewrite history through the Commits API, so
//! [`PublishRequest::force`](repository_api::PublishRequest::force) only disables
//! the client-side stale-base check; the commit still lands on top of the current
//! branch head.

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use repository_api::{
    BranchInfo, CHANNEL_POINTER_PATH, ChannelPointers, FileContent, PackReleaseInfo,
    PublishRequest, PublishedRelease, ReleaseAsset, ReleaseAssetInfo, ReleaseSelector,
    RepositoryError, RepositoryInfo, RepositoryProvider, RepositoryProviderKind, RepositoryRef,
    RepositoryResult, TagInfo, TagRequest, repository_path_from_path, validate_repository_path,
};
use reqwest::Method;
use url::Url;

use crate::client::{GitLabClient, PROVIDER, Resource, SendOptions};
use crate::models::{
    BranchWire, CommitAction, CreateCommit, CreateRelease, CreateReleaseLink, CreateTag,
    CreatedCommitWire, FileWire, ProjectWire, ReleaseLinkWire, ReleaseWire, TagWire, UploadWire,
};

#[async_trait]
impl RepositoryProvider for GitLabClient {
    fn provider(&self) -> RepositoryProviderKind {
        PROVIDER
    }

    async fn inspect(&self, repository: &RepositoryRef) -> RepositoryResult<RepositoryInfo> {
        repository.validate()?;
        self.ensure_provider(repository)?;
        let wire: ProjectWire = self
            .get_json(
                project_url(self, repository, &[])?,
                "inspect the project",
                Resource {
                    kind: "project",
                    id: &repository.full_name(),
                },
            )
            .await?;
        Ok(RepositoryInfo {
            default_branch: wire.default_branch.unwrap_or_default(),
            // GitLab has three levels: public, internal, private. Anything that is
            // not public is hidden from anonymous users, which is what the UI
            // means by "private".
            private: wire.visibility != "public",
            description: wire.description,
            web_url: parse_url(&wire.web_url, "project web URL")?,
        })
    }

    async fn branches(&self, repository: &RepositoryRef) -> RepositoryResult<Vec<BranchInfo>> {
        repository.validate()?;
        self.ensure_provider(repository)?;
        let mut url = project_url(self, repository, &["repository", "branches"])?;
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
                commit: wire.commit.id,
                protected: wire.protected,
            })
            .collect())
    }

    async fn tags(&self, repository: &RepositoryRef) -> RepositoryResult<Vec<TagInfo>> {
        repository.validate()?;
        self.ensure_provider(repository)?;
        let mut url = project_url(self, repository, &["repository", "tags"])?;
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
                commit: wire.commit.id,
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
            ReleaseSelector::Latest => match self.latest_release(repository).await? {
                Some(release) => self.release_info(repository, release).await,
                None => {
                    let tag = self.newest_tag(repository).await?;
                    self.release_from_tag(repository, &tag).await
                }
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
        if let (Some(base), Some(head)) = (&request.base_commit, &head)
            && base != head
            && !request.force
        {
            return Err(RepositoryError::Conflict {
                provider: PROVIDER,
                detail: format!(
                    "the branch `{}` moved: the request is based on {base}, the head is {head}",
                    request.branch
                ),
            });
        }
        if head.is_none() && request.base_commit.is_some() && !request.force {
            return Err(RepositoryError::Conflict {
                provider: PROVIDER,
                detail: format!(
                    "the branch `{}` does not exist, so the requested base cannot be a fast-forward",
                    request.branch
                ),
            });
        }

        // Files are looked up on the branch if it exists, otherwise on the ref the
        // new branch will start from. That decides create vs update.
        let lookup_ref = match &head {
            Some(_) => request.branch.clone(),
            None => match &request.base_commit {
                Some(base) => base.clone(),
                None => {
                    let default = self.default_branch(repository).await?;
                    if default.is_empty() {
                        return Err(RepositoryError::validation(
                            "the project has no default branch yet, so there is nothing to branch from",
                        ));
                    }
                    default
                }
            },
        };

        let mut deletion_paths = Vec::with_capacity(request.deletions.len());
        for path in &request.deletions {
            let normalized = repository_path_from_path(path)?;
            // a delete action for a missing file fails the whole commit; an
            // already-pruned path is a no-op instead
            if self
                .file_exists(repository, &normalized, &lookup_ref)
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
        if request.files.is_empty()
            && deletion_paths.is_empty()
            && request.tag.is_none()
            && request.release.is_none()
        {
            return Err(RepositoryError::validation(
                "every requested deletion is already absent, so there is nothing to commit",
            ));
        }

        let mut encoded = Vec::with_capacity(request.files.len());
        for file in &request.files {
            let exists = self
                .file_exists(repository, &file.path, &lookup_ref)
                .await?;
            let action = if exists { "update" } else { "create" };
            match std::str::from_utf8(&file.bytes) {
                Ok(text) => encoded.push(EncodedFile {
                    path: file.path.clone(),
                    content: text.to_owned(),
                    encoding: "text",
                    action,
                }),
                Err(_) => encoded.push(EncodedFile {
                    path: file.path.clone(),
                    content: BASE64.encode(&file.bytes),
                    encoding: "base64",
                    action,
                }),
            }
        }

        let mut actions: Vec<CommitAction> = encoded
            .iter()
            .map(|file| CommitAction {
                action: file.action,
                file_path: &file.path,
                content: Some(file.content.as_str()),
                encoding: Some(file.encoding),
            })
            .collect();
        for path in &deletion_paths {
            actions.push(CommitAction {
                action: "delete",
                file_path: path,
                content: None,
                encoding: None,
            });
        }

        let (start_branch, start_sha) = if head.is_some() {
            (None, None)
        } else {
            match &request.base_commit {
                Some(base) => (None, Some(base.as_str())),
                None => (Some(lookup_ref.as_str()), None),
            }
        };

        let commit_id = if request.files.is_empty() && deletion_paths.is_empty() {
            // a tag-only or release-only publish does not need an empty commit
            head.clone().ok_or_else(|| {
                RepositoryError::validation(
                    "a tag or release needs at least one file when the branch has no commits",
                )
            })?
        } else {
            let body = CreateCommit {
                branch: &request.branch,
                commit_message: &request.commit_message,
                start_branch,
                start_sha,
                author_name: &request.author.name,
                author_email: &request.author.email,
                actions: &actions,
            };
            let value = encode(&body, "commit")?;
            let commit: CreatedCommitWire = self
                .json(
                    Method::POST,
                    project_url(self, repository, &["repository", "commits"])?,
                    "create a commit",
                    Resource {
                        kind: "commit",
                        id: &request.branch,
                    },
                    Some(&value),
                    SendOptions::write_once(),
                )
                .await?;
            commit.id
        };

        let mut tag_name = None;
        if let Some(tag) = &request.tag {
            self.create_tag(repository, tag, &commit_id).await?;
            tag_name = Some(tag.name.clone());
        }

        let mut release_url = None;
        let mut assets = Vec::new();
        if let Some(release) = &request.release {
            let tag = tag_name
                .as_deref()
                .ok_or_else(|| RepositoryError::validation("a release needs a tag to attach to"))?;
            let url = self.publish_release(repository, tag, release).await?;
            release_url = Some(url);
            for asset in &release.assets {
                assets.push(self.publish_asset(repository, tag, asset).await?);
            }
        }

        Ok(PublishedRelease {
            commit: commit_id,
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

        let mut url = project_url(self, repository, &["repository", "files", path])?;
        if let Some(reference) = reference {
            url.query_pairs_mut().append_pair("ref", reference);
        }
        let wire: FileWire = self
            .get_json(
                url,
                "read a file",
                Resource {
                    kind: "file",
                    id: path,
                },
            )
            .await?;
        let bytes = match wire.encoding.as_str() {
            "base64" => BASE64.decode(wire.content.as_bytes()).map_err(|error| {
                RepositoryError::parse(PROVIDER, path, format!("bad base64: {error}"))
            })?,
            _ => wire.content.into_bytes(),
        };
        let commit = match wire.commit_id {
            Some(commit) => commit,
            None => self.commit_id(repository, reference).await?,
        };
        Ok(FileContent {
            path: wire.file_path,
            commit,
            bytes,
        })
    }
}

/// One file pre-encoded for the commit action.
struct EncodedFile {
    path: String,
    content: String,
    encoding: &'static str,
    action: &'static str,
}

impl GitLabClient {
    fn ensure_provider(&self, repository: &RepositoryRef) -> RepositoryResult<()> {
        if repository.provider == PROVIDER {
            Ok(())
        } else {
            Err(RepositoryError::validation(format!(
                "this client speaks GitLab, not {}",
                repository.provider
            )))
        }
    }

    async fn default_branch(&self, repository: &RepositoryRef) -> RepositoryResult<String> {
        let wire: ProjectWire = self
            .get_json(
                project_url(self, repository, &[])?,
                "inspect the project",
                Resource {
                    kind: "project",
                    id: &repository.full_name(),
                },
            )
            .await?;
        Ok(wire.default_branch.unwrap_or_default())
    }

    async fn branch_head(
        &self,
        repository: &RepositoryRef,
        branch: &str,
    ) -> RepositoryResult<Option<String>> {
        let url = project_url(self, repository, &["repository", "branches", branch])?;
        match self
            .get_json::<BranchWire>(
                url,
                "resolve the branch",
                Resource {
                    kind: "branch",
                    id: branch,
                },
            )
            .await
        {
            Ok(wire) => Ok(Some(wire.commit.id)),
            Err(RepositoryError::NotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn file_exists(
        &self,
        repository: &RepositoryRef,
        path: &str,
        reference: &str,
    ) -> RepositoryResult<bool> {
        let mut url = project_url(self, repository, &["repository", "files", path])?;
        url.query_pairs_mut().append_pair("ref", reference);
        match self
            .get_json::<FileWire>(
                url,
                "check a file",
                Resource {
                    kind: "file",
                    id: path,
                },
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(RepositoryError::NotFound { .. }) => Ok(false),
            Err(RepositoryError::Validation { detail }) if detail.contains("too large") => Ok(true),
            Err(error) => Err(error),
        }
    }

    async fn latest_release(
        &self,
        repository: &RepositoryRef,
    ) -> RepositoryResult<Option<ReleaseWire>> {
        let mut url = project_url(self, repository, &["releases"])?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("per_page", "1");
            pairs.append_pair("order_by", "released_at");
            pairs.append_pair("sort", "desc");
        }
        let wires: Vec<ReleaseWire> = self
            .get_collection(
                url,
                "read the latest release",
                Resource {
                    kind: "release",
                    id: "latest",
                },
            )
            .await?;
        Ok(wires.into_iter().next())
    }

    async fn release_by_tag(
        &self,
        repository: &RepositoryRef,
        tag: &str,
    ) -> RepositoryResult<ReleaseWire> {
        self.get_json(
            project_url(self, repository, &["releases", tag])?,
            "read a release by tag",
            Resource {
                kind: "release",
                id: tag,
            },
        )
        .await
    }

    async fn newest_tag(&self, repository: &RepositoryRef) -> RepositoryResult<String> {
        let mut url = project_url(self, repository, &["repository", "tags"])?;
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
        for link in &release.assets.links {
            assets.push(link_info(link)?);
        }
        tracing::debug!(
            upcoming = release.upcoming_release,
            tag = %release.tag_name,
            "gitlab release has no prerelease flag; the tag convention carries it"
        );
        Ok(PackReleaseInfo {
            tag: release.tag_name.clone(),
            name: release.name.unwrap_or_else(|| release.tag_name.clone()),
            body: release.description.unwrap_or_default(),
            // GitLab has no prerelease flag on a release
            prerelease: false,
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

    async fn tag_commit(&self, repository: &RepositoryRef, tag: &str) -> RepositoryResult<String> {
        let url = project_url(self, repository, &["repository", "tags", tag])?;
        match self
            .get_json::<TagWire>(
                url,
                "resolve the tag",
                Resource {
                    kind: "tag",
                    id: tag,
                },
            )
            .await
        {
            Ok(wire) => Ok(wire.commit.id),
            Err(RepositoryError::NotFound { .. }) => {
                let url = project_url(self, repository, &["repository", "commits", tag])?;
                let wire: CreatedCommitWire = self
                    .get_json(
                        url,
                        "resolve a commit",
                        Resource {
                            kind: "commit",
                            id: tag,
                        },
                    )
                    .await?;
                Ok(wire.id)
            }
            Err(error) => Err(error),
        }
    }

    async fn commit_id(
        &self,
        repository: &RepositoryRef,
        reference: Option<&str>,
    ) -> RepositoryResult<String> {
        let reference = match reference {
            Some(reference) if is_full_commit(reference) => return Ok(reference.to_owned()),
            Some(reference) => reference.to_owned(),
            None => {
                let default = self.default_branch(repository).await?;
                if default.is_empty() {
                    return Err(RepositoryError::NotFound {
                        provider: PROVIDER,
                        kind: "commit",
                        id: "default branch".to_owned(),
                    });
                }
                default
            }
        };
        let url = project_url(self, repository, &["repository", "commits", &reference])?;
        let wire: CreatedCommitWire = self
            .get_json(
                url,
                "resolve a commit",
                Resource {
                    kind: "commit",
                    id: &reference,
                },
            )
            .await?;
        Ok(wire.id)
    }

    async fn create_tag(
        &self,
        repository: &RepositoryRef,
        tag: &TagRequest,
        commit: &str,
    ) -> RepositoryResult<()> {
        let body = CreateTag {
            tag_name: &tag.name,
            ref_: commit,
            // a message is what makes a GitLab tag annotated
            message: tag.annotated.then_some(tag.message.as_str()),
        };
        let value = encode(&body, "tag")?;
        let _: serde_json::Value = self
            .json(
                Method::POST,
                project_url(self, repository, &["repository", "tags"])?,
                "create a tag",
                Resource {
                    kind: "tag",
                    id: &tag.name,
                },
                Some(&value),
                SendOptions::create_unique(),
            )
            .await?;
        Ok(())
    }

    async fn publish_release(
        &self,
        repository: &RepositoryRef,
        tag: &str,
        release: &repository_api::ReleaseRequest,
    ) -> RepositoryResult<Url> {
        let body = CreateRelease {
            tag_name: tag,
            name: &release.name,
            description: &release.body,
            ref_: None,
        };
        let value = encode(&body, "release")?;
        let wire: ReleaseWire = self
            .json(
                Method::POST,
                project_url(self, repository, &["releases"])?,
                "create a release",
                Resource {
                    kind: "release",
                    id: tag,
                },
                Some(&value),
                SendOptions::create_unique(),
            )
            .await?;
        match wire.links.self_url.as_deref() {
            Some(raw) => parse_url(raw, "release URL"),
            None => repository
                .url
                .join(&format!("-/releases/{tag}"))
                .map_err(|error| {
                    RepositoryError::parse(PROVIDER, "release", format!("bad release URL: {error}"))
                }),
        }
    }

    async fn publish_asset(
        &self,
        repository: &RepositoryRef,
        tag: &str,
        asset: &ReleaseAsset,
    ) -> RepositoryResult<ReleaseAssetInfo> {
        let upload: UploadWire = {
            let bytes = self
                .upload_file(
                    project_url(self, repository, &["uploads"])?,
                    &asset.name,
                    &asset.content_type,
                    &asset.bytes,
                )
                .await?;
            serde_json::from_slice(&bytes).map_err(|error| {
                RepositoryError::parse(
                    PROVIDER,
                    asset.name.as_str(),
                    format!("invalid upload response: {error}"),
                )
            })?
        };

        // `full_path` is absolute from the host root and already contains the
        // namespace, so joining it onto the project URL is exact.
        let download_url = repository.url.join(&upload.full_path).map_err(|error| {
            RepositoryError::parse(
                PROVIDER,
                upload.full_path.as_str(),
                format!("bad upload path: {error}"),
            )
        })?;

        let body = CreateReleaseLink {
            name: &asset.name,
            url: download_url.as_str(),
        };
        let value = encode(&body, "release link")?;
        let link_url = project_url(self, repository, &["releases", tag, "assets", "links"])?;
        let link: ReleaseLinkWire = self
            .json(
                Method::POST,
                link_url,
                "link a release asset",
                Resource {
                    kind: "release asset",
                    id: &asset.name,
                },
                Some(&value),
                SendOptions::write_once(),
            )
            .await?;

        Ok(ReleaseAssetInfo {
            name: link.name,
            download_url: parse_url(
                link.direct_asset_url.as_deref().unwrap_or(&link.url),
                "asset link URL",
            )?,
            // a GitLab release link does not carry a size
            size: asset.bytes.len() as u64,
            content_type: Some(asset.content_type.clone()),
        })
    }
}

fn project_url(
    client: &GitLabClient,
    repository: &RepositoryRef,
    tail: &[&str],
) -> RepositoryResult<Url> {
    let project = format!("{}/{}", repository.owner, repository.name);
    let mut segments: Vec<&str> = vec!["projects", &project];
    segments.extend_from_slice(tail);
    client.api(&segments)
}

fn link_info(link: &ReleaseLinkWire) -> RepositoryResult<ReleaseAssetInfo> {
    let raw = link.direct_asset_url.as_deref().unwrap_or(&link.url);
    Ok(ReleaseAssetInfo {
        name: link.name.clone(),
        download_url: parse_url(raw, "release asset URL")?,
        // the links API has no size field
        size: 0,
        content_type: None,
    })
}

fn encode<T: serde::Serialize>(value: &T, what: &str) -> RepositoryResult<serde_json::Value> {
    serde_json::to_value(value).map_err(|error| {
        RepositoryError::validation(format!("cannot encode the {what} request: {error}"))
    })
}

fn parse_url(raw: &str, what: &str) -> RepositoryResult<Url> {
    Url::parse(raw).map_err(|error| {
        RepositoryError::parse(PROVIDER, what, format!("unexpected URL `{raw}`: {error}"))
    })
}

fn is_full_commit(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_commit_detection() {
        assert!(is_full_commit(&"a".repeat(40)));
        assert!(!is_full_commit("main"));
    }

    #[test]
    fn create_release_body_uses_the_ref_key() {
        let body = CreateRelease {
            tag_name: "v1.0.0",
            name: "1.0.0",
            description: "notes",
            ref_: Some("abc"),
        };
        let value = serde_json::to_value(&body).expect("value");
        assert_eq!(value["ref"], "abc");
        assert_eq!(value["tag_name"], "v1.0.0");
    }

    #[test]
    fn a_lightweight_tag_has_no_message() {
        let body = CreateTag {
            tag_name: "v1.0.0",
            ref_: "abc",
            message: None,
        };
        let value = serde_json::to_value(&body).expect("value");
        assert!(value.get("message").is_none());
        assert_eq!(value["ref"], "abc");
    }
}
