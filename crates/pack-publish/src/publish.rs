//! Publishing a plan through a repository provider.
//!
//! One publish is one multi-file commit plus an annotated `v<semver>` tag and an
//! optional release. The branch head is pinned in `base_commit`, so a concurrent
//! writer turns into a typed stale-base error instead of a silent overwrite. Force
//! is off by default. Channel pointers live in `.clyro/channels.json` and are
//! merged into the existing map, so publishing `beta` does not drop `stable`.
//!
//! Hosting-specific `create_repository` calls stay behind [`RepositoryCreator`]:
//! `repository-api` intentionally has no create method in its provider trait, and
//! this crate must not grow a GitHub/GitLab dependency just for repository
//! creation.

use std::sync::Arc;

use async_trait::async_trait;
use repository_api::{
    CHANNEL_POINTER_PATH, ChannelPointers, CommitAuthor, FileChange, PublishRequest,
    PublishedRelease, ReleaseAsset, ReleaseRequest, ReleaseSelector, RepositoryError,
    RepositoryInfo, RepositoryProvider, RepositoryRef, RepositoryResult, TagRequest,
    validate_repository_path, validate_tag_name,
};
use semver::Version;

use crate::error::{PublishError, PublishResult};
use crate::fork::ForkRecord;
use crate::layout::{LayoutOptions, build_layout, build_layout_with_prune};
use crate::plan::PublishPlan;

/// Repository creation is host-specific and not part of the neutral provider trait.
#[async_trait]
pub trait RepositoryCreator: Send + Sync {
    /// Creates a repository and returns its metadata.
    async fn create_repository(
        &self,
        repository: &RepositoryRef,
        private: bool,
        description: Option<&str>,
    ) -> RepositoryResult<RepositoryInfo>;
}

/// Release-specific overrides. Everything is optional because the plan already
/// carries a version, a channel and a generated changelog.
#[derive(Clone, Debug, Default)]
pub struct ReleaseSpec {
    /// Tag to create. Defaults to `v<semver>`.
    pub tag: Option<String>,
    /// Release title. Defaults to `<pack name> <version>`.
    pub name: Option<String>,
    /// Release body. Defaults to the generated `CHANGELOG.md`.
    pub body: Option<String>,
    /// Override the prerelease flag. Defaults to `channel != stable`.
    pub prerelease: Option<bool>,
    /// Assets uploaded after the release exists.
    pub assets: Vec<ReleaseAsset>,
}

/// Everything one publish needs besides the plan and the publisher identity.
#[derive(Clone, Debug, Default)]
pub struct PublishOptions {
    /// README/CHANGELOG/LICENSE overrides and size limits.
    pub layout: LayoutOptions,
    /// Tag and release overrides.
    pub release: ReleaseSpec,
    /// Explicit base commit. When absent the current branch head is pinned.
    pub base_commit: Option<String>,
    /// Commit message. Defaults to `publish <name> <version>`.
    pub commit_message: Option<String>,
    /// Upstream record written to `.clyro/upstream.json` for a fork.
    pub upstream: Option<ForkRecord>,
    /// Paths from the previous release that may be pruned when the new layout
    /// no longer writes them and they are managed by the layout (`overrides/`,
    /// `releases/`, `files/sha256/`). Empty by default, so nothing is deleted.
    pub prune_existing: Vec<String>,
}

/// Publishes plans through one repository provider.
pub struct Publisher {
    provider: Arc<dyn RepositoryProvider>,
    repository: RepositoryRef,
    branch: Option<String>,
    author: CommitAuthor,
    force: bool,
}

impl Publisher {
    /// Builds a publisher. Branch defaults to the repository's default branch.
    pub fn new(
        provider: Arc<dyn RepositoryProvider>,
        repository: RepositoryRef,
        author: CommitAuthor,
    ) -> Self {
        Self {
            provider,
            repository,
            branch: None,
            author,
            force: false,
        }
    }

    /// Targets a specific branch instead of the default one.
    pub fn with_branch(mut self, branch: impl Into<String>) -> Self {
        self.branch = Some(branch.into());
        self
    }

    /// Allows a non-fast-forward update. Off unless the caller opts in.
    pub fn with_force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// Repository this publisher targets.
    pub fn repository(&self) -> &RepositoryRef {
        &self.repository
    }

    /// Reads repository metadata.
    pub async fn inspect(&self) -> PublishResult<RepositoryInfo> {
        Ok(self.provider.inspect(&self.repository).await?)
    }

    /// Inspects the repository, creating it first when a creator is supplied.
    pub async fn ensure_repository(
        &self,
        creator: Option<&dyn RepositoryCreator>,
        private: bool,
        description: Option<&str>,
    ) -> PublishResult<RepositoryInfo> {
        match self.provider.inspect(&self.repository).await {
            Ok(info) => Ok(info),
            Err(RepositoryError::NotFound { .. }) => match creator {
                Some(creator) => Ok(creator
                    .create_repository(&self.repository, private, description)
                    .await?),
                None => Err(PublishError::RepositoryNotFound {
                    repository: self.repository.full_name(),
                }),
            },
            Err(error) => Err(error.into()),
        }
    }

    /// Current head of the target branch, or `None` for an empty repository.
    pub async fn current_base(&self) -> PublishResult<Option<String>> {
        let info = self.provider.inspect(&self.repository).await?;
        let branch = self.branch.clone().unwrap_or(info.default_branch);
        let branches = self.provider.branches(&self.repository).await?;
        if branches.is_empty() {
            return Ok(None);
        }
        let Some(found) = branches.iter().find(|candidate| candidate.name == branch) else {
            return Err(PublishError::BranchMissing {
                repository: self.repository.full_name(),
                branch,
            });
        };
        Ok(Some(found.commit.clone()))
    }

    /// Publishes the plan as one commit, tag and release.
    pub async fn publish(
        &self,
        plan: &PublishPlan,
        options: &PublishOptions,
    ) -> PublishResult<PublishedRelease> {
        let lock = plan.ensure_ready()?;
        let version = lock.pack.version.clone();
        let info = self.provider.inspect(&self.repository).await?;
        let branch = self.branch.clone().unwrap_or(info.default_branch);
        let branches = self.provider.branches(&self.repository).await?;

        let head = if branches.is_empty() {
            None
        } else {
            let Some(found) = branches.iter().find(|candidate| candidate.name == branch) else {
                return Err(PublishError::BranchMissing {
                    repository: self.repository.full_name(),
                    branch,
                });
            };
            Some(found.commit.clone())
        };
        let base_commit = options.base_commit.clone().or(head);

        let tag = options
            .release
            .tag
            .clone()
            .unwrap_or_else(|| format!("v{version}"));
        validate_tag_name(&tag)?;

        let tree = if options.prune_existing.is_empty() {
            crate::layout::LayoutTree {
                files: build_layout(plan, &options.layout)?,
                deletions: Vec::new(),
            }
        } else {
            build_layout_with_prune(plan, &options.layout, &options.prune_existing)?
        };
        let mut files = tree.files;
        let channel = lock
            .release
            .as_ref()
            .map_or(pack_core::ReleaseChannel::Stable, |release| {
                release.channel.clone()
            });
        add_channel_pointer(
            self.provider.as_ref(),
            &self.repository,
            base_commit.as_deref(),
            &channel,
            &tag,
            &mut files,
        )
        .await?;
        if let Some(upstream) = &options.upstream {
            let bytes =
                serde_json::to_vec_pretty(upstream).map_err(|error| PublishError::Encode {
                    what: "upstream.json",
                    detail: error.to_string(),
                })?;
            let mut bytes = bytes;
            if !bytes.ends_with(b"\n") {
                bytes.push(b'\n');
            }
            add_change(&mut files, ".clyro/upstream.json", bytes)?;
        }

        let release_body = options.release.body.clone().unwrap_or_else(|| {
            files
                .iter()
                .find(|file| file.path == "CHANGELOG.md")
                .map(|file| String::from_utf8_lossy(&file.bytes).into_owned())
                .unwrap_or_else(|| format!("Release {version}"))
        });
        let release_name = options
            .release
            .name
            .clone()
            .unwrap_or_else(|| format!("{} {version}", plan.manifest.name));
        let prerelease = options
            .release
            .prerelease
            .unwrap_or(!matches!(channel, pack_core::ReleaseChannel::Stable));

        let mut request = PublishRequest::new(
            self.repository.clone(),
            branch,
            options
                .commit_message
                .clone()
                .unwrap_or_else(|| format!("publish {} {version}", plan.manifest.name)),
            self.author.clone(),
        );
        request.base_commit = base_commit;
        request.files = files;
        request.deletions = tree.deletions;
        request.tag = Some(TagRequest {
            name: tag.clone(),
            message: release_body.clone(),
            annotated: true,
        });
        request.release = Some(ReleaseRequest {
            name: release_name,
            body: release_body,
            prerelease,
            assets: options.release.assets.clone(),
        });
        request.force = self.force;
        request.validate()?;

        match self.provider.publish(&request).await {
            Ok(published) => Ok(published),
            Err(RepositoryError::Conflict { detail, .. }) => {
                Err(PublishError::StaleBase { detail })
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Publishes a plan as a fork of `comparison`'s upstream.
    ///
    /// Writes `.clyro/upstream.json` from the comparison record and uses the
    /// `pack-diff` Markdown as the release body unless the caller supplied one.
    pub async fn publish_fork(
        &self,
        plan: &PublishPlan,
        options: &PublishOptions,
        comparison: &crate::fork::ForkComparison,
    ) -> PublishResult<PublishedRelease> {
        let mut options = options.clone();
        options.upstream = Some(comparison.record());
        if options.release.body.is_none() {
            options.release.body = Some(comparison.markdown.clone());
        }
        self.publish(plan, &options).await
    }

    /// Fetches the current release for a selector, useful after a publish.
    pub async fn release(
        &self,
        selector: ReleaseSelector,
    ) -> PublishResult<repository_api::PackReleaseInfo> {
        selector.validate()?;
        Ok(self
            .provider
            .fetch_release(&self.repository, selector)
            .await?)
    }
}

async fn add_channel_pointer(
    provider: &dyn RepositoryProvider,
    repository: &RepositoryRef,
    base: Option<&str>,
    channel: &pack_core::ReleaseChannel,
    tag: &str,
    files: &mut Vec<FileChange>,
) -> PublishResult<()> {
    let existing = match base {
        Some(reference) => match provider
            .read_file(repository, CHANNEL_POINTER_PATH, Some(reference))
            .await
        {
            Ok(file) => ChannelPointers::parse(&file.bytes)?,
            Err(RepositoryError::NotFound { .. }) => ChannelPointers::default(),
            Err(error) => return Err(error.into()),
        },
        None => ChannelPointers::default(),
    };
    let mut entries = existing.entries().clone();
    entries.insert(channel.as_str().to_owned(), tag.to_owned());
    let pointers = ChannelPointers::new(entries)?;
    let mut text = pointers.to_json()?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    add_change(files, CHANNEL_POINTER_PATH, text.into_bytes())
}

fn add_change(files: &mut Vec<FileChange>, path: &str, bytes: Vec<u8>) -> PublishResult<()> {
    validate_repository_path(path)?;
    if files
        .iter()
        .any(|file| file.path.eq_ignore_ascii_case(path))
    {
        return Err(PublishError::Config {
            detail: format!("repository path `{path}` appears twice"),
        });
    }
    files.push(FileChange::new(path, bytes));
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(())
}

/// Version used for the default tag name.
pub fn default_tag(version: &Version) -> String {
    format!("v{version}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matching::{FileOrigin, MatchReport, MatchedFile};
    use crate::plan::{PlanOptions, PublishIdentity, build_plan};
    use crate::scan::{ScanOptions, scan_game_dir};
    use pack_core::GameRef;
    use repository_api::{BranchInfo, FileContent, PackReleaseInfo, ReleaseAssetInfo, TagInfo};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeRepository {
        branches: Vec<BranchInfo>,
        files: BTreeMap<String, Vec<u8>>,
        requests: Mutex<Vec<PublishRequest>>,
        conflict: bool,
    }

    impl FakeRepository {
        fn with_head() -> Self {
            Self {
                branches: vec![BranchInfo {
                    name: "main".into(),
                    commit: "a".repeat(40),
                    protected: false,
                }],
                ..Self::default()
            }
        }

        fn requests(&self) -> Vec<PublishRequest> {
            self.requests.lock().expect("lock").clone()
        }
    }

    #[async_trait]
    impl RepositoryProvider for FakeRepository {
        fn provider(&self) -> repository_api::RepositoryProviderKind {
            repository_api::RepositoryProviderKind::GitHub
        }

        async fn inspect(&self, repository: &RepositoryRef) -> RepositoryResult<RepositoryInfo> {
            Ok(RepositoryInfo {
                default_branch: "main".into(),
                private: false,
                description: Some(repository.full_name()),
                web_url: repository.url.clone(),
            })
        }

        async fn branches(&self, _repository: &RepositoryRef) -> RepositoryResult<Vec<BranchInfo>> {
            Ok(self.branches.clone())
        }

        async fn tags(&self, _repository: &RepositoryRef) -> RepositoryResult<Vec<TagInfo>> {
            Ok(Vec::new())
        }

        async fn fetch_release(
            &self,
            _repository: &RepositoryRef,
            _selector: ReleaseSelector,
        ) -> RepositoryResult<PackReleaseInfo> {
            Err(RepositoryError::NotFound {
                provider: repository_api::RepositoryProviderKind::GitHub,
                kind: "release",
                id: "latest".into(),
            })
        }

        async fn publish(&self, request: &PublishRequest) -> RepositoryResult<PublishedRelease> {
            if self.conflict {
                return Err(RepositoryError::Conflict {
                    provider: repository_api::RepositoryProviderKind::GitHub,
                    detail: "ref moved".into(),
                });
            }
            self.requests.lock().expect("lock").push(request.clone());
            Ok(PublishedRelease {
                commit: "b".repeat(40),
                tag: request.tag.as_ref().map(|tag| tag.name.clone()),
                release_url: None,
                assets: request
                    .release
                    .as_ref()
                    .map(|release| {
                        release
                            .assets
                            .iter()
                            .map(|asset| ReleaseAssetInfo {
                                name: asset.name.clone(),
                                download_url: request.repository.url.clone(),
                                size: asset.bytes.len() as u64,
                                content_type: Some(asset.content_type.clone()),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        }

        async fn read_file(
            &self,
            _repository: &RepositoryRef,
            path: &str,
            _reference: Option<&str>,
        ) -> RepositoryResult<FileContent> {
            match self.files.get(path) {
                Some(bytes) => Ok(FileContent {
                    path: path.to_owned(),
                    commit: "a".repeat(40),
                    bytes: bytes.clone(),
                }),
                None => Err(RepositoryError::NotFound {
                    provider: repository_api::RepositoryProviderKind::GitHub,
                    kind: "file",
                    id: path.into(),
                }),
            }
        }
    }

    fn plan() -> PublishPlan {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("mods")).expect("dirs");
        std::fs::write(dir.path().join("mods/example.jar"), b"jar").expect("write");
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
        build_plan(&scan, &matches, &PlanOptions::new(identity)).expect("plan")
    }

    fn publisher(provider: Arc<FakeRepository>) -> Publisher {
        Publisher::new(
            provider,
            RepositoryRef::github("bejiihiu", "pack").expect("repo"),
            CommitAuthor::new("Publisher", "publisher@example.com"),
        )
    }

    #[tokio::test]
    async fn publish_pins_the_head_and_emits_tag_release_and_channel() {
        let provider = Arc::new(FakeRepository::with_head());
        let published = publisher(provider.clone())
            .publish(&plan(), &PublishOptions::default())
            .await
            .expect("publish");
        assert_eq!(published.tag.as_deref(), Some("v1.0.0"));
        let requests = provider.requests();
        let request = &requests[0];
        assert_eq!(request.branch, "main");
        assert_eq!(
            request.base_commit.as_deref(),
            Some("a".repeat(40).as_str())
        );
        assert!(!request.force);
        let tag = request.tag.as_ref().expect("tag");
        assert_eq!(tag.name, "v1.0.0");
        assert!(tag.annotated);
        assert!(request.release.is_some());
        assert!(request.files.iter().any(|file| file.path == "pack.toml"));
        let channels = request
            .files
            .iter()
            .find(|file| file.path == CHANNEL_POINTER_PATH)
            .expect("channels");
        let pointers = ChannelPointers::parse(&channels.bytes).expect("parse");
        assert_eq!(
            pointers.tag_for(&pack_core::ReleaseChannel::Stable),
            Some("v1.0.0")
        );
    }

    #[tokio::test]
    async fn channel_pointers_are_merged_not_replaced() {
        let mut provider = FakeRepository::with_head();
        provider.files.insert(
            CHANNEL_POINTER_PATH.into(),
            br#"{"stable":"v0.9.0"}"#.to_vec(),
        );
        let provider = Arc::new(provider);
        let mut options = PublishOptions::default();
        options.release.tag = Some("v1.0.0-beta.1".into());
        let mut plan = plan();
        plan.lock
            .as_mut()
            .expect("lock")
            .release
            .as_mut()
            .expect("release")
            .channel = pack_core::ReleaseChannel::Beta;
        publisher(provider.clone())
            .publish(&plan, &options)
            .await
            .expect("publish");
        let requests = provider.requests();
        let channels = requests[0]
            .files
            .iter()
            .find(|file| file.path == CHANNEL_POINTER_PATH)
            .expect("channels");
        let pointers = ChannelPointers::parse(&channels.bytes).expect("parse");
        assert_eq!(
            pointers.tag_for(&pack_core::ReleaseChannel::Stable),
            Some("v0.9.0")
        );
        assert_eq!(
            pointers.tag_for(&pack_core::ReleaseChannel::Beta),
            Some("v1.0.0-beta.1")
        );
    }

    #[tokio::test]
    async fn pruning_is_opt_in_and_only_touches_managed_paths() {
        let provider = Arc::new(FakeRepository::with_head());
        let options = PublishOptions {
            prune_existing: vec![
                "releases/0.9.0.json".into(),
                "overrides/common/old.toml".into(),
                "README.md".into(),
                "pack.toml".into(),
            ],
            ..PublishOptions::default()
        };
        publisher(provider.clone())
            .publish(&plan(), &options)
            .await
            .expect("publish");
        let requests = provider.requests();
        assert_eq!(
            requests[0].deletions,
            [
                std::path::PathBuf::from("overrides/common/old.toml"),
                std::path::PathBuf::from("releases/0.9.0.json"),
            ]
        );

        let provider = Arc::new(FakeRepository::with_head());
        publisher(provider.clone())
            .publish(&plan(), &PublishOptions::default())
            .await
            .expect("publish without pruning");
        assert!(provider.requests()[0].deletions.is_empty());
    }

    #[tokio::test]
    async fn publish_fork_records_the_upstream_and_uses_the_diff_body() {
        let provider = Arc::new(FakeRepository::with_head());
        let plan = plan();
        let lock = plan.lock.as_ref().expect("lock").clone();
        let digest = pack_lock::compute_digest(&lock).expect("digest");
        let comparison = crate::fork::ForkComparison {
            upstream: crate::fork::UpstreamSnapshot {
                repository: "https://github.com/upstream/pack".into(),
                branch: Some("main".into()),
                commit: "c".repeat(40),
                manifest: plan.manifest.clone(),
                lock: lock.clone(),
            },
            local_manifest: plan.manifest.clone(),
            local_lock: lock.clone(),
            upstream_digest: digest.clone(),
            local_digest: digest,
            equivalent: true,
            diff: pack_lock::LockDiff::default(),
            changelog: Vec::new(),
            markdown: "## Upstream changes\n".to_owned(),
        };
        publisher(provider.clone())
            .publish_fork(&plan, &PublishOptions::default(), &comparison)
            .await
            .expect("fork publish");
        let requests = provider.requests();
        let request = &requests[0];
        let upstream = request
            .files
            .iter()
            .find(|file| file.path == ".clyro/upstream.json")
            .expect("upstream record");
        let record: crate::fork::ForkRecord =
            serde_json::from_slice(&upstream.bytes).expect("record");
        assert_eq!(record.upstream, "https://github.com/upstream/pack");
        assert_eq!(record.commit, "c".repeat(40));
        assert_eq!(
            request.release.as_ref().expect("release").body,
            "## Upstream changes\n"
        );
    }

    #[tokio::test]
    async fn a_conflict_is_reported_as_a_stale_base() {
        let provider = Arc::new(FakeRepository {
            conflict: true,
            ..FakeRepository::with_head()
        });
        let error = publisher(provider)
            .publish(&plan(), &PublishOptions::default())
            .await
            .expect_err("conflict");
        assert_eq!(error.code(), "stale_base");
    }

    #[tokio::test]
    async fn a_missing_branch_is_typed() {
        let provider = Arc::new(FakeRepository::with_head());
        let error = publisher(provider)
            .with_branch("release")
            .publish(&plan(), &PublishOptions::default())
            .await
            .expect_err("missing branch");
        assert_eq!(error.code(), "branch_missing");
    }

    #[tokio::test]
    async fn ensure_repository_uses_the_creator_only_when_missing() {
        struct Missing(Arc<FakeRepository>);
        #[async_trait]
        impl RepositoryProvider for Missing {
            fn provider(&self) -> repository_api::RepositoryProviderKind {
                repository_api::RepositoryProviderKind::GitHub
            }
            async fn inspect(&self, _: &RepositoryRef) -> RepositoryResult<RepositoryInfo> {
                Err(RepositoryError::NotFound {
                    provider: repository_api::RepositoryProviderKind::GitHub,
                    kind: "repository",
                    id: "pack".into(),
                })
            }
            async fn branches(
                &self,
                repository: &RepositoryRef,
            ) -> RepositoryResult<Vec<BranchInfo>> {
                self.0.branches(repository).await
            }
            async fn tags(&self, _: &RepositoryRef) -> RepositoryResult<Vec<TagInfo>> {
                Ok(Vec::new())
            }
            async fn fetch_release(
                &self,
                _: &RepositoryRef,
                _: ReleaseSelector,
            ) -> RepositoryResult<PackReleaseInfo> {
                Err(RepositoryError::NotFound {
                    provider: repository_api::RepositoryProviderKind::GitHub,
                    kind: "release",
                    id: "latest".into(),
                })
            }
            async fn publish(&self, _: &PublishRequest) -> RepositoryResult<PublishedRelease> {
                Err(RepositoryError::Unsupported {
                    provider: repository_api::RepositoryProviderKind::GitHub,
                    capability: "publish",
                })
            }
            async fn read_file(
                &self,
                _: &RepositoryRef,
                _: &str,
                _: Option<&str>,
            ) -> RepositoryResult<FileContent> {
                Err(RepositoryError::NotFound {
                    provider: repository_api::RepositoryProviderKind::GitHub,
                    kind: "file",
                    id: "x".into(),
                })
            }
        }

        struct Creator(Arc<Mutex<bool>>);
        #[async_trait]
        impl RepositoryCreator for Creator {
            async fn create_repository(
                &self,
                repository: &RepositoryRef,
                _private: bool,
                _description: Option<&str>,
            ) -> RepositoryResult<RepositoryInfo> {
                *self.0.lock().expect("lock") = true;
                Ok(RepositoryInfo {
                    default_branch: "main".into(),
                    private: false,
                    description: None,
                    web_url: repository.url.clone(),
                })
            }
        }

        let provider = Arc::new(FakeRepository::with_head());
        let publisher = Publisher::new(
            Arc::new(Missing(provider)),
            RepositoryRef::github("bejiihiu", "new-pack").expect("repo"),
            CommitAuthor::new("Publisher", "publisher@example.com"),
        );
        let created = Arc::new(Mutex::new(false));
        let info = publisher
            .ensure_repository(Some(&Creator(created.clone())), true, Some("desc"))
            .await
            .expect("created");
        assert_eq!(info.default_branch, "main");
        assert!(*created.lock().expect("lock"));
    }
}
