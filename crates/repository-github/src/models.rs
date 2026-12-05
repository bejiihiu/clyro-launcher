//! Wire models for the GitHub REST API.
//!
//! Only the fields this crate actually uses are modelled; unknown fields are
//! ignored on purpose, so a new GitHub response field cannot break a release
//! read. Everything is private: callers get the neutral types from
//! `repository-api`.

use serde::{Deserialize, Serialize};

/// `GET /repos/{owner}/{repo}`.
#[derive(Debug, Deserialize)]
pub(crate) struct RepositoryWire {
    pub default_branch: String,
    pub private: bool,
    pub description: Option<String>,
    pub html_url: String,
}

/// A commit pointer as it appears on branches and tags.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CommitRefWire {
    pub sha: String,
}

/// One entry of `GET /repos/{owner}/{repo}/branches`.
#[derive(Debug, Deserialize)]
pub(crate) struct BranchWire {
    pub name: String,
    pub commit: CommitRefWire,
    #[serde(default)]
    pub protected: bool,
}

/// One entry of `GET /repos/{owner}/{repo}/tags`.
#[derive(Debug, Deserialize)]
pub(crate) struct TagWire {
    pub name: String,
    pub commit: CommitRefWire,
}

/// `GET /repos/{owner}/{repo}/git/ref/{ref}`.
#[derive(Debug, Deserialize)]
pub(crate) struct RefWire {
    pub object: GitObjectWire,
}

/// A git object pointer inside a ref.
#[derive(Debug, Deserialize)]
pub(crate) struct GitObjectWire {
    #[serde(rename = "type")]
    pub kind: String,
    pub sha: String,
}

/// `GET /repos/{owner}/{repo}/git/tags/{tag_sha}` (an annotated tag object).
#[derive(Debug, Deserialize)]
pub(crate) struct AnnotatedTagWire {
    pub object: GitObjectWire,
}

/// `GET /repos/{owner}/{repo}/git/commits/{commit_sha}`.
#[derive(Debug, Deserialize)]
pub(crate) struct GitCommitWire {
    pub tree: CommitRefWire,
}

/// `POST /repos/{owner}/{repo}/git/blobs`.
#[derive(Debug, Deserialize)]
pub(crate) struct BlobWire {
    pub sha: String,
}

/// `POST /repos/{owner}/{repo}/git/trees`.
#[derive(Debug, Deserialize)]
pub(crate) struct TreeWire {
    pub sha: String,
}

/// `POST /repos/{owner}/{repo}/git/commits`.
#[derive(Debug, Deserialize)]
pub(crate) struct CreatedCommitWire {
    pub sha: String,
}

/// `POST /repos/{owner}/{repo}/git/tags`.
#[derive(Debug, Deserialize)]
pub(crate) struct CreatedTagWire {
    pub sha: String,
}

/// One release asset.
#[derive(Debug, Deserialize)]
pub(crate) struct ReleaseAssetWire {
    pub name: String,
    pub browser_download_url: Option<String>,
    pub size: u64,
    pub content_type: Option<String>,
}

/// A release.
#[derive(Debug, Deserialize)]
pub(crate) struct ReleaseWire {
    pub id: u64,
    pub tag_name: String,
    pub name: Option<String>,
    pub body: Option<String>,
    #[serde(default)]
    pub prerelease: bool,
    pub html_url: Option<String>,
    #[serde(default)]
    pub assets: Vec<ReleaseAssetWire>,
}

/// `GET /repos/{owner}/{repo}/contents/{path}`.
#[derive(Debug, Deserialize)]
pub(crate) struct ContentsWire {
    #[serde(rename = "type")]
    pub kind: String,
    pub encoding: Option<String>,
    pub content: Option<String>,
    pub sha: String,
    pub size: u64,
}

/// `GET /repos/{owner}/{repo}/git/blobs/{sha}`.
#[derive(Debug, Deserialize)]
pub(crate) struct GitBlobWire {
    pub encoding: String,
    pub content: String,
}

/// `GET /repos/{owner}/{repo}/commits/{ref}`.
#[derive(Debug, Deserialize)]
pub(crate) struct CommitInfoWire {
    pub sha: String,
}

/// One entry of a `POST /git/trees` request.
///
/// `sha: null` with a `base_tree` is how the Git Data API deletes a file, so the
/// field is serialized even when it is `None`.
#[derive(Debug, Serialize)]
pub(crate) struct TreeEntry<'a> {
    pub path: &'a str,
    pub mode: &'a str,
    #[serde(rename = "type")]
    pub kind: &'a str,
    pub sha: Option<&'a str>,
}

/// Body of `POST /git/trees`.
#[derive(Debug, Serialize)]
pub(crate) struct CreateTree<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_tree: Option<&'a str>,
    pub tree: &'a [TreeEntry<'a>],
}

/// A commit identity on the wire.
#[derive(Debug, Serialize)]
pub(crate) struct GitIdentity<'a> {
    pub name: &'a str,
    pub email: &'a str,
}

/// Body of `POST /git/commits`.
#[derive(Debug, Serialize)]
pub(crate) struct CreateCommit<'a> {
    pub message: &'a str,
    pub tree: &'a str,
    pub parents: &'a [&'a str],
    pub author: &'a GitIdentity<'a>,
    pub committer: &'a GitIdentity<'a>,
}

/// Body of `PATCH /git/ref/heads/{branch}`.
#[derive(Debug, Serialize)]
pub(crate) struct UpdateRef<'a> {
    pub sha: &'a str,
    pub force: bool,
}

/// Body of `POST /git/refs`.
#[derive(Debug, Serialize)]
pub(crate) struct CreateRef<'a> {
    #[serde(rename = "ref")]
    pub reference: &'a str,
    pub sha: &'a str,
}

/// Body of `POST /git/tags`.
#[derive(Debug, Serialize)]
pub(crate) struct CreateTag<'a> {
    pub tag: &'a str,
    pub message: &'a str,
    pub object: &'a str,
    #[serde(rename = "type")]
    pub kind: &'a str,
    pub tagger: &'a GitIdentity<'a>,
}

/// Body of `POST /releases`.
#[derive(Debug, Serialize)]
pub(crate) struct CreateRelease<'a> {
    pub tag_name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_commitish: Option<&'a str>,
    pub name: &'a str,
    pub body: &'a str,
    pub draft: bool,
    pub prerelease: bool,
    pub generate_release_notes: bool,
}

/// Body of `POST /user/repos` and `POST /orgs/{org}/repos`.
#[derive(Debug, Serialize)]
pub(crate) struct CreateRepositoryBody<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub private: bool,
    pub auto_init: bool,
}
