//! Read-only repository operations: refs, trees, blobs and history.
//!
//! Every path that comes out of a tree is treated as hostile. Git allows more
//! in a tree entry name than the launcher is willing to write to disk, and a
//! crafted tree can contain `..`, an absolute-looking name, a reserved Windows
//! device or a Unicode bidi override. [`list_tree`] and the checkout path run
//! every entry through `launcher_utils::validate_relative_path`.

use std::fmt;
use std::path::Path;

use launcher_utils::validate_relative_path;

use crate::cache::CachedRepository;
use crate::error::{GitError, from_git2_local};
use crate::remote::RefSelector;

/// A full object id, SHA-1 (40 hex) or SHA-256 (64 hex).
///
/// Abbreviated ids are rejected on purpose: the caller asked to verify a commit
/// id, and a prefix is ambiguous by definition.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CommitId(String);

impl CommitId {
    /// Validate and normalize a full object id.
    pub fn parse(value: &str) -> Result<Self, GitError> {
        let value = value.trim();
        let length = value.len();
        if length != 40 && length != 64 {
            return Err(GitError::Invalid {
                reason: format!("object id must be 40 or 64 hex characters, got {length}"),
            });
        }
        if !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(GitError::Invalid {
                reason: "object id contains a non-hex character".to_owned(),
            });
        }
        Ok(Self(value.to_ascii_lowercase()))
    }

    /// The full lowercase hex string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// First seven characters, for logs and `describe()`.
    pub fn short(&self) -> &str {
        &self.0[..7]
    }
}

impl fmt::Display for CommitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for CommitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CommitId").field(&self.0).finish()
    }
}

/// One local branch and where it points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchInfo {
    /// Short branch name (`main`).
    pub name: String,
    /// Commit at the tip.
    pub target: CommitId,
    /// Whether this is the branch HEAD currently points at.
    pub is_head: bool,
}

/// One tag, annotated or lightweight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagInfo {
    /// Short tag name (`v1.2.0`).
    pub name: String,
    /// Commit the tag ultimately peels to.
    pub target: CommitId,
    /// Tag object id for an annotated tag, `None` for a lightweight tag.
    pub tag_object: Option<CommitId>,
    /// Whether this is an annotated tag.
    pub annotated: bool,
    /// Annotated tag message, truncated to a bounded size.
    pub message: Option<String>,
}

/// A file read out of a commit, already bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContent {
    /// Normalized repository path.
    pub path: String,
    /// Number of bytes in the blob.
    pub size: u64,
    /// The bytes themselves.
    pub data: Vec<u8>,
}

impl FileContent {
    /// Borrow the bytes as UTF-8 when the file is text.
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.data).ok()
    }
}

/// What kind of tree entry this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeEntryKind {
    /// Regular file.
    Blob,
    /// File with the executable bit.
    Executable,
    /// Directory.
    Tree,
    /// Symbolic link. Listed but never materialized by checkout.
    Symlink,
    /// Submodule gitlink. Listed but not checked out.
    Submodule,
}

/// One entry in a recursive tree listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// Repository-relative path with `/` separators.
    pub path: String,
    /// File/directory kind.
    pub kind: TreeEntryKind,
    /// Blob size for files, `0` for trees and gitlinks.
    pub size: u64,
    /// Object id as lowercase hex.
    pub id: String,
}

/// Bounds for [`list_tree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeLimits {
    /// Maximum entries to return. Large enough for any real pack, small enough
    /// that a hostile tree cannot make the walk run forever.
    pub max_entries: usize,
}

impl Default for TreeLimits {
    fn default() -> Self {
        Self {
            max_entries: 100_000,
        }
    }
}

/// One commit's metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    /// Full commit id.
    pub id: CommitId,
    /// First line of the message.
    pub summary: String,
    /// Full message.
    pub message: String,
    /// Author identity.
    pub author: CommitIdentity,
    /// Committer identity.
    pub committer: CommitIdentity,
    /// Parent commit ids in order.
    pub parents: Vec<CommitId>,
}

/// Name, email and timestamp attached to a commit or tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitIdentity {
    /// Display name.
    pub name: String,
    /// Email address.
    pub email: String,
    /// Seconds since the Unix epoch.
    pub time_unix: i64,
    /// Timezone offset in minutes east of UTC.
    pub offset_minutes: i32,
}

/// Resolve a selector against a cached repository.
pub fn resolve(repo: &CachedRepository, selector: &RefSelector) -> Result<CommitId, GitError> {
    let repository = repo.open()?;
    resolve_in(&repository, selector)
}

pub(crate) fn resolve_in(
    repository: &git2::Repository,
    selector: &RefSelector,
) -> Result<CommitId, GitError> {
    match selector {
        RefSelector::Default => {
            let head = repository
                .head()
                .map_err(|error| from_git2_local(&error, "the remote HEAD"))?;
            let commit = head
                .peel_to_commit()
                .map_err(|error| from_git2_local(&error, "the remote HEAD commit"))?;
            Ok(commit_id(commit.id()))
        }
        RefSelector::Branch(name) => {
            let branch = repository
                .find_branch(name, git2::BranchType::Local)
                .or_else(|_| {
                    repository.find_branch(&format!("origin/{name}"), git2::BranchType::Remote)
                })
                .map_err(|_| GitError::NotFound {
                    what: format!("branch `{name}`"),
                })?;
            let commit = branch
                .get()
                .peel_to_commit()
                .map_err(|error| from_git2_local(&error, &format!("branch `{name}`")))?;
            Ok(commit_id(commit.id()))
        }
        RefSelector::Tag(name) => {
            let object = repository
                .revparse_single(&format!("refs/tags/{name}"))
                .map_err(|_| GitError::NotFound {
                    what: format!("tag `{name}`"),
                })?;
            let commit = object
                .peel_to_commit()
                .map_err(|error| from_git2_local(&error, &format!("tag `{name}`")))?;
            Ok(commit_id(commit.id()))
        }
        RefSelector::Commit(id) => {
            let oid = git2::Oid::from_str(id.as_str()).map_err(|_| GitError::Invalid {
                reason: format!("`{id}` is not an object id this libgit2 build understands"),
            })?;
            let commit = repository
                .find_commit(oid)
                .map_err(|_| GitError::NotFound {
                    what: format!("commit {}", id.short()),
                })?;
            Ok(commit_id(commit.id()))
        }
    }
}

/// List local branches, sorted by name.
pub fn list_branches(repo: &CachedRepository) -> Result<Vec<BranchInfo>, GitError> {
    let repository = repo.open()?;
    let head_name = repository
        .head()
        .ok()
        .and_then(|head| head.shorthand().ok().map(str::to_owned));

    let mut branches = Vec::new();
    let iter = repository
        .branches(Some(git2::BranchType::Local))
        .map_err(|error| from_git2_local(&error, "local branches"))?;
    for item in iter {
        let (branch, _) = item.map_err(|error| from_git2_local(&error, "local branches"))?;
        let Some(name) = branch.name().ok().flatten().map(str::to_owned) else {
            continue;
        };
        let Ok(target) = branch.get().peel_to_commit() else {
            continue;
        };
        branches.push(BranchInfo {
            is_head: head_name.as_deref() == Some(name.as_str()),
            name,
            target: commit_id(target.id()),
        });
    }
    branches.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(branches)
}

/// List tags, annotated and lightweight, sorted by name.
pub fn list_tags(repo: &CachedRepository) -> Result<Vec<TagInfo>, GitError> {
    let repository = repo.open()?;
    let names = repository
        .tag_names(None)
        .map_err(|error| from_git2_local(&error, "tags"))?;

    let mut tags = Vec::new();
    for item in names.iter() {
        let Some(name) = item.ok().flatten() else {
            continue;
        };
        let Ok(object) = repository.revparse_single(&format!("refs/tags/{name}")) else {
            continue;
        };
        let Ok(commit) = object.peel_to_commit() else {
            continue;
        };
        let annotated = object.as_tag().is_some();
        let tag_object = annotated.then(|| commit_id(object.id()));
        let message = object
            .as_tag()
            .and_then(|tag| tag.message().ok().flatten())
            .map(|text| text.chars().take(4096).collect());
        tags.push(TagInfo {
            name: name.to_owned(),
            target: commit_id(commit.id()),
            tag_object,
            annotated,
            message,
        });
    }
    tags.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(tags)
}

/// Read one file from a commit.
///
/// `max_bytes` is checked against the blob's declared size before any content
/// is allocated, so a huge blob cannot exhaust memory just by being read.
pub fn read_file_at(
    repo: &CachedRepository,
    commit: &CommitId,
    path: impl AsRef<Path>,
    max_bytes: u64,
) -> Result<FileContent, GitError> {
    let repository = repo.open()?;
    let path = path.as_ref();
    validate_relative_path(path).map_err(|_| GitError::UnsafePath {
        path: path.display().to_string(),
    })?;

    let commit = find_commit(&repository, commit)?;
    let tree = commit
        .tree()
        .map_err(|error| from_git2_local(&error, "the commit tree"))?;
    let entry = tree.get_path(path).map_err(|_| GitError::NotFound {
        what: format!(
            "`{}` in commit {}",
            path.display(),
            commit_id(commit.id()).short()
        ),
    })?;
    let object = entry
        .to_object(&repository)
        .map_err(|error| from_git2_local(&error, "the tree entry"))?;
    let blob = object.as_blob().ok_or(GitError::Unsupported {
        feature: "reading a non-file tree entry as a file",
    })?;

    let size = blob.size() as u64;
    if size > max_bytes {
        return Err(GitError::TooLarge {
            path: path.display().to_string(),
            size,
            limit: max_bytes,
        });
    }
    let data = blob.content().to_vec();
    if data.len() as u64 > max_bytes {
        return Err(GitError::TooLarge {
            path: path.display().to_string(),
            size: data.len() as u64,
            limit: max_bytes,
        });
    }

    Ok(FileContent {
        path: path.to_string_lossy().replace('\\', "/"),
        size,
        data,
    })
}

/// Recursively list a commit's tree.
pub fn list_tree(
    repo: &CachedRepository,
    commit: &CommitId,
    limits: TreeLimits,
) -> Result<Vec<TreeEntry>, GitError> {
    let repository = repo.open()?;
    let commit = find_commit(&repository, commit)?;
    let tree = commit
        .tree()
        .map_err(|error| from_git2_local(&error, "the commit tree"))?;

    let mut out = Vec::new();
    walk_tree(&repository, &tree, Path::new(""), limits, &mut out)?;
    Ok(out)
}

fn walk_tree(
    repository: &git2::Repository,
    tree: &git2::Tree<'_>,
    prefix: &Path,
    limits: TreeLimits,
    out: &mut Vec<TreeEntry>,
) -> Result<(), GitError> {
    for entry in tree {
        if out.len() >= limits.max_entries {
            return Err(GitError::TooLarge {
                path: prefix.display().to_string(),
                size: out.len() as u64,
                limit: limits.max_entries as u64,
            });
        }

        let name = entry.name().map_err(|_| GitError::UnsafePath {
            path: format!("{}<non-utf8 entry>", prefix.display()),
        })?;
        let relative = prefix.join(name);
        validate_relative_path(&relative).map_err(|_| GitError::UnsafePath {
            path: relative.display().to_string(),
        })?;

        let object_type = entry.kind();
        let size = if matches!(object_type, Some(git2::ObjectType::Blob)) {
            repository
                .find_blob(entry.id())
                .map_err(|error| from_git2_local(&error, "a tree blob"))?
                .size() as u64
        } else {
            0
        };

        let kind = match object_type {
            Some(git2::ObjectType::Tree) => TreeEntryKind::Tree,
            Some(git2::ObjectType::Blob) => {
                if entry.filemode() == i32::from(git2::FileMode::Link) {
                    TreeEntryKind::Symlink
                } else if entry.filemode() == i32::from(git2::FileMode::BlobExecutable) {
                    TreeEntryKind::Executable
                } else {
                    TreeEntryKind::Blob
                }
            }
            Some(git2::ObjectType::Commit) => TreeEntryKind::Submodule,
            _ => {
                return Err(GitError::Unsupported {
                    feature: "an unknown tree entry kind",
                });
            }
        };

        out.push(TreeEntry {
            path: relative.to_string_lossy().replace('\\', "/"),
            kind,
            size,
            id: entry.id().to_string(),
        });

        if object_type == Some(git2::ObjectType::Tree) {
            let subtree = repository
                .find_tree(entry.id())
                .map_err(|error| from_git2_local(&error, "a subtree"))?;
            walk_tree(repository, &subtree, &relative, limits, out)?;
        }
    }
    Ok(())
}

/// Walk commit history from `start`, newest first.
pub fn log(
    repo: &CachedRepository,
    start: &CommitId,
    limit: usize,
) -> Result<Vec<CommitInfo>, GitError> {
    let repository = repo.open()?;
    let start_commit = find_commit(&repository, start)?;
    let mut walk = repository
        .revwalk()
        .map_err(|error| from_git2_local(&error, "the commit walk"))?;
    walk.set_sorting(git2::Sort::TIME)
        .map_err(|error| from_git2_local(&error, "the commit walk"))?;
    walk.push(start_commit.id())
        .map_err(|error| from_git2_local(&error, "the commit walk"))?;

    let mut out = Vec::new();
    for oid in walk.take(limit) {
        let oid = oid.map_err(|error| from_git2_local(&error, "the commit walk"))?;
        let commit = repository
            .find_commit(oid)
            .map_err(|error| from_git2_local(&error, "a commit"))?;
        out.push(commit_info(&commit));
    }
    Ok(out)
}

/// Verify that a full object id exists and is a commit.
///
/// The returned id is the repository's own rendering, so a caller that supplied
/// uppercase hex still sees the canonical lowercase form.
pub fn verify_commit(repo: &CachedRepository, provided: &str) -> Result<CommitInfo, GitError> {
    let id = CommitId::parse(provided)?;
    let repository = repo.open()?;
    let commit = find_commit(&repository, &id)?;
    let canonical = commit_id(commit.id());
    if canonical != id {
        return Err(GitError::Corrupt {
            detail: format!("object id rendered as {canonical}, expected {id}"),
        });
    }
    Ok(commit_info(&commit))
}

fn find_commit<'a>(
    repository: &'a git2::Repository,
    id: &CommitId,
) -> Result<git2::Commit<'a>, GitError> {
    let oid = git2::Oid::from_str(id.as_str()).map_err(|_| GitError::Invalid {
        reason: format!("`{id}` is not an object id this libgit2 build understands"),
    })?;
    repository.find_commit(oid).map_err(|_| GitError::NotFound {
        what: format!("commit {}", id.short()),
    })
}

fn commit_id(oid: git2::Oid) -> CommitId {
    CommitId(oid.to_string())
}

fn commit_info(commit: &git2::Commit<'_>) -> CommitInfo {
    CommitInfo {
        id: commit_id(commit.id()),
        summary: commit.summary().ok().flatten().unwrap_or("").to_owned(),
        message: commit.message().unwrap_or("").to_owned(),
        author: identity(commit.author()),
        committer: identity(commit.committer()),
        parents: commit.parent_ids().map(commit_id).collect(),
    }
}

fn identity(signature: git2::Signature<'_>) -> CommitIdentity {
    let time = signature.when();
    CommitIdentity {
        name: signature.name().unwrap_or("").to_owned(),
        email: signature.email().unwrap_or("").to_owned(),
        time_unix: time.seconds(),
        offset_minutes: time.offset_minutes(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_id_accepts_both_full_lengths() {
        assert!(CommitId::parse(&"a".repeat(40)).is_ok());
        assert!(CommitId::parse(&"A".repeat(64)).is_ok());
        assert!(CommitId::parse(&"a".repeat(39)).is_err());
        assert!(CommitId::parse(&"z".repeat(40)).is_err());
        assert!(CommitId::parse(" main").is_err());
    }

    #[test]
    fn uppercase_is_normalized() {
        let id = CommitId::parse(&"AB".repeat(20)).unwrap();
        assert_eq!(id.as_str(), "ab".repeat(20));
        assert_eq!(id.short(), "abababa");
    }
}
