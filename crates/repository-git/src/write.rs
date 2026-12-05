//! Writing side: stage files, commit, tag and push.
//!
//! The writer owns a normal (non-bare) repository, usually a temporary publish
//! checkout. The cache is never mutated by this module.
//!
//! Safety rules:
//! - every staged path goes through `launcher_utils::safe_join` and the shared
//!   relative-path validator;
//! - symbolic links in a staged directory are rejected, not followed;
//! - `.git` is never staged;
//! - a push is fast-forward-only unless the caller explicitly sets `force`;
//! - auth/transport errors never carry the token.

use std::path::{Path, PathBuf};

use launcher_utils::{atomic_write, create_dir_all, safe_join, validate_relative_path};
use walkdir::WalkDir;

use crate::config::GitConfig;
use crate::error::{GitError, from_git2, redact_detail};
use crate::read::{CommitId, CommitIdentity};
use crate::remote::{LoadedAuth, LoadedCredentials, RemoteRef};

/// Bounds for `stage_directory_from`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageLimits {
    /// Maximum size of one file.
    pub max_file_bytes: u64,
    /// Maximum sum of all staged files.
    pub max_total_bytes: u64,
    /// Maximum number of files.
    pub max_entries: usize,
}

impl Default for StageLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 512 * 1024 * 1024,
            max_total_bytes: 4 * 1024 * 1024 * 1024,
            max_entries: 100_000,
        }
    }
}

/// Lightweight or annotated tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagMode {
    /// Just a ref to the commit.
    Lightweight,
    /// A tag object with a message and tagger.
    Annotated {
        /// Tag message.
        message: String,
        /// Who created the tag.
        tagger: CommitIdentity,
    },
}

/// A tag to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagSpec {
    /// Short tag name (`v1.2.0`).
    pub name: String,
    /// Commit the tag points at.
    pub target: CommitId,
    /// Lightweight or annotated.
    pub mode: TagMode,
    /// Replace an existing tag when true.
    pub force: bool,
}

/// One local ref to push to a remote ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushRefSpec {
    /// Full local ref (`refs/heads/main`, `refs/tags/v1.2.0`).
    pub local: String,
    /// Full remote ref.
    pub remote: String,
}

impl PushRefSpec {
    /// Push a branch to the branch of the same name.
    pub fn branch(name: impl Into<String>) -> Result<Self, GitError> {
        let name = name.into();
        validate_ref_name("refs/heads/", &name)?;
        Ok(Self {
            local: format!("refs/heads/{name}"),
            remote: format!("refs/heads/{name}"),
        })
    }

    /// Push a tag to the tag of the same name.
    pub fn tag(name: impl Into<String>) -> Result<Self, GitError> {
        let name = name.into();
        validate_ref_name("refs/tags/", &name)?;
        Ok(Self {
            local: format!("refs/tags/{name}"),
            remote: format!("refs/tags/{name}"),
        })
    }
}

/// Result of a push that the remote accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushReport {
    /// Full ref names the remote reported as updated.
    pub refs: Vec<String>,
}

/// A normal repository used to build and publish a pack.
pub struct RepositoryWriter {
    repository: git2::Repository,
    workdir: PathBuf,
    config: GitConfig,
}

impl RepositoryWriter {
    /// Create a new repository at `path` with `branch` as the initial branch.
    ///
    /// The transport starts in automatic proxy mode.
    pub fn init(path: impl AsRef<Path>, branch: &str) -> Result<Self, GitError> {
        Self::init_with_config(path, branch, GitConfig::new())
    }

    /// Create a new repository with explicit transport settings.
    pub fn init_with_config(
        path: impl AsRef<Path>,
        branch: &str,
        config: GitConfig,
    ) -> Result<Self, GitError> {
        validate_ref_name("refs/heads/", branch)?;
        let path = path.as_ref();
        create_dir_all(path)?;
        let mut options = git2::RepositoryInitOptions::new();
        options.initial_head(branch);
        options.no_reinit(false);
        let repository = git2::Repository::init_opts(path, &options)
            .map_err(|error| local_error(&error, path))?;
        Self::from_repository(repository, config)
    }

    /// Open an existing non-bare repository.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, GitError> {
        Self::open_with_config(path, GitConfig::new())
    }

    /// Open an existing repository with explicit transport settings.
    pub fn open_with_config(path: impl AsRef<Path>, config: GitConfig) -> Result<Self, GitError> {
        let path = path.as_ref();
        let repository = git2::Repository::open(path).map_err(|error| local_error(&error, path))?;
        Self::from_repository(repository, config)
    }

    fn from_repository(repository: git2::Repository, config: GitConfig) -> Result<Self, GitError> {
        let workdir = repository.workdir().ok_or_else(|| GitError::Invalid {
            reason: "publishing requires a repository with a working tree".to_owned(),
        })?;
        Ok(Self {
            workdir: workdir.to_path_buf(),
            repository,
            config,
        })
    }

    /// Working tree root.
    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// Transport settings used for push.
    pub fn config(&self) -> &GitConfig {
        &self.config
    }

    /// Replaces the transport settings.
    pub fn set_config(&mut self, config: GitConfig) {
        self.config = config;
    }

    /// Stage bytes as a file at a repository-relative path.
    pub fn stage_bytes(
        &self,
        relative: impl AsRef<Path>,
        bytes: &[u8],
        executable: bool,
    ) -> Result<(), GitError> {
        let relative = normalize_stage_path(relative.as_ref())?;
        let target = safe_join(&self.workdir, &relative).map_err(|_| GitError::UnsafePath {
            path: relative.display().to_string(),
        })?;
        atomic_write(&target, bytes)?;
        set_executable(&target, executable)?;

        let index_path = relative
            .iter()
            .map(|component| component.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let mut index = self
            .repository
            .index()
            .map_err(|error| local_error(&error, &self.workdir))?;
        index
            .add_path(Path::new(&index_path))
            .map_err(|error| local_error(&error, &target))?;
        index
            .write()
            .map_err(|error| local_error(&error, &self.workdir))?;
        Ok(())
    }

    /// Copy one file from disk into the repository and stage it.
    pub fn stage_file_from(
        &self,
        source: impl AsRef<Path>,
        relative: impl AsRef<Path>,
        max_bytes: u64,
    ) -> Result<(), GitError> {
        let source = source.as_ref();
        let metadata =
            std::fs::symlink_metadata(source).map_err(|error| GitError::io(source, error))?;
        if metadata.file_type().is_symlink() {
            return Err(GitError::UnsafePath {
                path: source.display().to_string(),
            });
        }
        if !metadata.is_file() {
            return Err(GitError::Invalid {
                reason: format!("{} is not a regular file", source.display()),
            });
        }
        if metadata.len() > max_bytes {
            return Err(GitError::TooLarge {
                path: source.display().to_string(),
                size: metadata.len(),
                limit: max_bytes,
            });
        }
        let bytes = std::fs::read(source).map_err(|error| GitError::io(source, error))?;
        if bytes.len() as u64 > max_bytes {
            return Err(GitError::TooLarge {
                path: source.display().to_string(),
                size: bytes.len() as u64,
                limit: max_bytes,
            });
        }
        self.stage_bytes(relative, &bytes, is_executable(&metadata))
    }

    /// Recursively stage a directory. `.git` directories are skipped.
    pub fn stage_directory_from(
        &self,
        source_root: impl AsRef<Path>,
        limits: StageLimits,
    ) -> Result<Vec<String>, GitError> {
        let source_root = source_root.as_ref();
        let mut staged = Vec::new();
        let mut total = 0u64;

        for entry in WalkDir::new(source_root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                !(entry.file_type().is_dir()
                    && is_git_component(entry.file_name().to_string_lossy().as_ref()))
            })
        {
            let entry = entry.map_err(|error| {
                let path = error
                    .path()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| source_root.to_path_buf());
                GitError::io(path, std::io::Error::other(error.to_string()))
            })?;

            let relative =
                entry
                    .path()
                    .strip_prefix(source_root)
                    .map_err(|_| GitError::UnsafePath {
                        path: entry.path().display().to_string(),
                    })?;
            if relative.as_os_str().is_empty() {
                continue;
            }

            let file_type = entry.file_type();
            if file_type.is_symlink() {
                return Err(GitError::UnsafePath {
                    path: entry.path().display().to_string(),
                });
            }
            if file_type.is_dir() {
                continue;
            }
            if !file_type.is_file() {
                return Err(GitError::Unsupported {
                    feature: "staging a non-file filesystem entry",
                });
            }

            let metadata = entry.metadata().map_err(|error| {
                GitError::io(entry.path(), std::io::Error::other(error.to_string()))
            })?;
            if metadata.len() > limits.max_file_bytes {
                return Err(GitError::TooLarge {
                    path: entry.path().display().to_string(),
                    size: metadata.len(),
                    limit: limits.max_file_bytes,
                });
            }
            total = total.saturating_add(metadata.len());
            if total > limits.max_total_bytes {
                return Err(GitError::TooLarge {
                    path: entry.path().display().to_string(),
                    size: total,
                    limit: limits.max_total_bytes,
                });
            }
            if staged.len() >= limits.max_entries {
                return Err(GitError::TooLarge {
                    path: entry.path().display().to_string(),
                    size: staged.len() as u64,
                    limit: limits.max_entries as u64,
                });
            }

            let relative = normalize_stage_path(relative)?;
            self.stage_file_from(entry.path(), &relative, limits.max_file_bytes)?;
            staged.push(relative.to_string_lossy().replace('\\', "/"));
        }

        staged.sort();
        Ok(staged)
    }

    /// Create a commit from the current index.
    ///
    /// `commit` updates `HEAD`, so the matching branch moves atomically with the
    /// new commit. An unborn HEAD (first commit) is handled without a parent.
    pub fn commit(
        &self,
        message: &str,
        author: &CommitIdentity,
        committer: &CommitIdentity,
    ) -> Result<CommitId, GitError> {
        if message.trim().is_empty() {
            return Err(GitError::Invalid {
                reason: "commit message is empty".to_owned(),
            });
        }
        if message.contains('\0') {
            return Err(GitError::Invalid {
                reason: "commit message contains a NUL byte".to_owned(),
            });
        }

        let mut index = self
            .repository
            .index()
            .map_err(|error| local_error(&error, &self.workdir))?;
        index
            .write()
            .map_err(|error| local_error(&error, &self.workdir))?;
        let tree_id = index
            .write_tree()
            .map_err(|error| local_error(&error, &self.workdir))?;
        let tree = self
            .repository
            .find_tree(tree_id)
            .map_err(|error| local_error(&error, &self.workdir))?;

        let parent = match self.repository.head() {
            Ok(head) => Some(
                head.peel_to_commit()
                    .map_err(|error| local_error(&error, &self.workdir))?,
            ),
            Err(error)
                if matches!(
                    error.code(),
                    git2::ErrorCode::UnbornBranch | git2::ErrorCode::NotFound
                ) =>
            {
                None
            }
            Err(error) => return Err(local_error(&error, &self.workdir)),
        };
        let parents: Vec<&git2::Commit<'_>> = parent.iter().collect();

        let author_signature = signature(author)?;
        let committer_signature = signature(committer)?;
        let oid = self
            .repository
            .commit(
                Some("HEAD"),
                &author_signature,
                &committer_signature,
                message,
                &tree,
                &parents,
            )
            .map_err(|error| local_error(&error, &self.workdir))?;
        CommitId::parse(&oid.to_string())
    }

    /// Create a lightweight or annotated tag.
    pub fn tag(&self, spec: &TagSpec) -> Result<CommitId, GitError> {
        validate_ref_name("refs/tags/", &spec.name)?;
        let oid = git2::Oid::from_str(spec.target.as_str()).map_err(|_| GitError::Invalid {
            reason: format!("`{}` is not a commit id", spec.target),
        })?;
        let commit = self
            .repository
            .find_commit(oid)
            .map_err(|_| GitError::NotFound {
                what: format!("commit {}", spec.target.short()),
            })?;

        let tag_oid = match &spec.mode {
            TagMode::Lightweight => {
                self.repository
                    .tag_lightweight(&spec.name, commit.as_object(), spec.force)
            }
            TagMode::Annotated { message, tagger } => {
                if message.trim().is_empty() {
                    return Err(GitError::Invalid {
                        reason: "annotated tag message is empty".to_owned(),
                    });
                }
                let signature = signature(tagger)?;
                self.repository.tag(
                    &spec.name,
                    commit.as_object(),
                    &signature,
                    message,
                    spec.force,
                )
            }
        }
        .map_err(|error| local_error(&error, &self.workdir))?;

        CommitId::parse(&tag_oid.to_string())
    }

    /// Fast-forward-only push unless `force` is true.
    pub fn push(
        &self,
        remote: &RemoteRef,
        refspecs: &[PushRefSpec],
        credentials: &LoadedCredentials,
        force: bool,
    ) -> Result<PushReport, GitError> {
        if refspecs.is_empty() {
            return Err(GitError::Invalid {
                reason: "push needs at least one refspec".to_owned(),
            });
        }

        let mut specs = Vec::with_capacity(refspecs.len());
        for spec in refspecs {
            validate_full_ref(&spec.local)?;
            validate_full_ref(&spec.remote)?;
            specs.push(format!(
                "{}{}:{}",
                if force { "+" } else { "" },
                spec.local,
                spec.remote
            ));
        }

        let mut git_remote =
            self.repository
                .remote_anonymous(remote.url.raw())
                .map_err(|error| {
                    from_git2(
                        &error,
                        remote.url.display(),
                        Some(remote.url.raw()),
                        !credentials.is_anonymous(),
                        &credentials.secrets(),
                    )
                })?;

        let rejections = std::sync::Mutex::new(Vec::new());
        let mut options = git2::PushOptions::new();
        {
            let mut callbacks = git2::RemoteCallbacks::new();
            callbacks.credentials(credentials_callback(credentials));
            callbacks.push_update_reference(|refname, status| {
                if let Some(status) = status {
                    let mut list = rejections
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    list.push((refname.to_owned(), status.to_owned()));
                }
                Ok(())
            });
            options.remote_callbacks(callbacks);
            self.config.apply_push(&mut options);
        }

        let push_result = git_remote.push(&specs, Some(&mut options));
        drop(options);
        drop(git_remote);
        push_result.map_err(|error| {
            from_git2(
                &error,
                remote.url.display(),
                Some(remote.url.raw()),
                !credentials.is_anonymous(),
                &credentials.secrets(),
            )
        })?;

        let rejections = rejections
            .into_inner()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some((refname, status)) = rejections.into_iter().next() {
            return Err(classify_push_rejection(
                &refname,
                &status,
                remote,
                &credentials.secrets(),
            ));
        }

        Ok(PushReport {
            refs: specs
                .iter()
                .map(|spec| spec.trim_start_matches('+').to_owned())
                .collect(),
        })
    }

    /// Whether the working tree or index has changes.
    pub fn is_dirty(&self) -> Result<bool, GitError> {
        let statuses = self
            .repository
            .statuses(None)
            .map_err(|error| local_error(&error, &self.workdir))?;
        Ok(statuses
            .iter()
            .any(|entry| entry.status() != git2::Status::CURRENT))
    }

    /// Fail with [`GitError::Dirty`] when the tree has changes.
    pub fn ensure_clean(&self) -> Result<(), GitError> {
        if self.is_dirty()? {
            return Err(GitError::Dirty {
                detail: format!("{} has uncommitted changes", self.workdir.display()),
            });
        }
        Ok(())
    }
}

fn validate_ref_name(prefix: &str, name: &str) -> Result<(), GitError> {
    if name.is_empty() {
        return Err(GitError::Invalid {
            reason: "ref name is empty".to_owned(),
        });
    }
    let full = format!("{prefix}{name}");
    if !git2::Reference::is_valid_name(&full) {
        return Err(GitError::Invalid {
            reason: format!("`{name}` is not a valid git ref name"),
        });
    }
    Ok(())
}

fn validate_full_ref(name: &str) -> Result<(), GitError> {
    if !name.starts_with("refs/heads/") && !name.starts_with("refs/tags/") {
        return Err(GitError::Invalid {
            reason: format!("`{name}` is not a branch or tag ref"),
        });
    }
    if !git2::Reference::is_valid_name(name) {
        return Err(GitError::Invalid {
            reason: format!("`{name}` is not a valid git ref name"),
        });
    }
    Ok(())
}

fn normalize_stage_path(path: &Path) -> Result<PathBuf, GitError> {
    validate_relative_path(path).map_err(|_| GitError::UnsafePath {
        path: path.display().to_string(),
    })?;
    let mut normalized = PathBuf::new();
    for component in path
        .to_string_lossy()
        .split(['/', '\\'])
        .filter(|component| !component.is_empty() && *component != ".")
    {
        if is_git_component(component) {
            return Err(GitError::UnsafePath {
                path: path.display().to_string(),
            });
        }
        normalized.push(component);
    }
    if normalized.as_os_str().is_empty() {
        return Err(GitError::UnsafePath {
            path: path.display().to_string(),
        });
    }
    Ok(normalized)
}

fn is_git_component(component: &str) -> bool {
    component.eq_ignore_ascii_case(".git")
}

fn signature(identity: &CommitIdentity) -> Result<git2::Signature<'static>, GitError> {
    if identity.name.trim().is_empty() {
        return Err(GitError::Invalid {
            reason: "git identity name is empty".to_owned(),
        });
    }
    if identity.email.trim().is_empty() {
        return Err(GitError::Invalid {
            reason: "git identity email is empty".to_owned(),
        });
    }
    let time = git2::Time::new(identity.time_unix, identity.offset_minutes);
    git2::Signature::new(&identity.name, &identity.email, &time).map_err(|error| {
        GitError::Invalid {
            reason: redact_detail(error.message(), &[], None, None),
        }
    })
}

fn local_error(error: &git2::Error, path: &Path) -> GitError {
    GitError::Backend {
        category: crate::error::GitErrorCategory::Corrupt,
        detail: format!(
            "{}: {}",
            path.display(),
            redact_detail(error.message(), &[], None, None)
        ),
    }
}

fn credentials_callback<'a>(
    credentials: &'a LoadedCredentials,
) -> impl Fn(&str, Option<&str>, git2::CredentialType) -> Result<git2::Cred, git2::Error> + 'a {
    move |_url, username_from_url, _allowed| {
        let username = credentials
            .username()
            .or(username_from_url)
            .unwrap_or("git");
        match credentials.auth() {
            LoadedAuth::None => Err(git2::Error::from_str(
                "authentication required but no credential source was configured",
            )),
            LoadedAuth::UserPass(secret) => {
                git2::Cred::userpass_plaintext(username, secret.expose())
            }
            LoadedAuth::SshAgent => git2::Cred::ssh_key_from_agent(username),
        }
    }
}

fn classify_push_rejection(
    refname: &str,
    status: &str,
    remote: &RemoteRef,
    secrets: &[&str],
) -> GitError {
    let detail = redact_detail(
        status,
        secrets,
        Some(remote.url.raw()),
        Some(remote.url.display()),
    );
    let lower = detail.to_ascii_lowercase();
    if lower.contains("denied")
        || lower.contains("permission")
        || lower.contains("forbidden")
        || lower.contains("401")
        || lower.contains("403")
        || lower.contains("authent")
    {
        GitError::AuthDenied {
            remote: remote.url.display().to_owned(),
        }
    } else {
        GitError::Conflict {
            detail: format!("{refname}: {detail}"),
        }
    }
}

#[cfg(target_os = "windows")]
fn set_executable(path: &Path, _executable: bool) -> Result<(), GitError> {
    let _ = path;
    Ok(())
}

#[cfg(unix)]
fn set_executable(path: &Path, executable: bool) -> Result<(), GitError> {
    use std::os::unix::fs::PermissionsExt;

    if executable {
        let mut permissions = std::fs::metadata(path)
            .map_err(|error| GitError::io(path, error))?
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).map_err(|error| GitError::io(path, error))?;
    }
    Ok(())
}

#[cfg(not(any(unix, target_os = "windows")))]
fn set_executable(_path: &Path, _executable: bool) -> Result<(), GitError> {
    Ok(())
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &std::fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_paths_reject_git_and_traversal() {
        assert!(normalize_stage_path(Path::new("mods/a.jar")).is_ok());
        assert!(normalize_stage_path(Path::new("../a.jar")).is_err());
        assert!(normalize_stage_path(Path::new(".git/config")).is_err());
        assert!(normalize_stage_path(Path::new("mods/.GIT/config")).is_err());
        assert!(normalize_stage_path(Path::new("C:/x")).is_err());
    }

    #[test]
    fn push_refspecs_validate_names() {
        assert!(PushRefSpec::branch("main").is_ok());
        assert!(PushRefSpec::branch("bad name").is_err());
        assert!(PushRefSpec::tag("v1.0.0").is_ok());
        assert!(PushRefSpec::tag("bad:tag").is_err());
    }
}
