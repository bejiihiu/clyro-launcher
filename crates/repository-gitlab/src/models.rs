//! Wire models for the GitLab REST API (`/api/v4`).
//!
//! Only the fields this crate reads or writes are modelled. Unknown fields are
//! ignored, so a new GitLab response field cannot break a release read.

use serde::{Deserialize, Serialize};

/// A commit pointer.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct CommitRefWire {
    pub id: String,
}

/// `GET /projects/:id`.
#[derive(Debug, Deserialize)]
pub(crate) struct ProjectWire {
    pub default_branch: Option<String>,
    pub visibility: String,
    pub description: Option<String>,
    pub web_url: String,
}

/// One branch.
#[derive(Debug, Deserialize)]
pub(crate) struct BranchWire {
    pub name: String,
    pub commit: CommitRefWire,
    #[serde(default)]
    pub protected: bool,
}

/// One tag.
#[derive(Debug, Deserialize)]
pub(crate) struct TagWire {
    pub name: String,
    pub commit: CommitRefWire,
}

/// `GET /projects/:id/repository/files/:path`.
#[derive(Debug, Deserialize)]
pub(crate) struct FileWire {
    pub file_path: String,
    pub encoding: String,
    pub content: String,
    #[serde(default)]
    pub commit_id: Option<String>,
}

/// One release asset link.
#[derive(Debug, Deserialize)]
pub(crate) struct ReleaseLinkWire {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub direct_asset_url: Option<String>,
}

/// The `assets` object of a release.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ReleaseAssetsWire {
    #[serde(default)]
    pub links: Vec<ReleaseLinkWire>,
}

/// The `_links` object of a release.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ReleaseLinksWire {
    #[serde(rename = "self", default)]
    pub self_url: Option<String>,
}

/// A release.
#[derive(Debug, Deserialize)]
pub(crate) struct ReleaseWire {
    pub tag_name: String,
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub upcoming_release: bool,
    #[serde(default)]
    pub assets: ReleaseAssetsWire,
    #[serde(rename = "_links", default)]
    pub links: ReleaseLinksWire,
}

/// Response of `POST /repository/commits`.
#[derive(Debug, Deserialize)]
pub(crate) struct CreatedCommitWire {
    pub id: String,
}

/// Response of `POST /projects/:id/uploads`.
#[derive(Debug, Deserialize)]
pub(crate) struct UploadWire {
    pub full_path: String,
}

/// One commit action.
///
/// `content` and `encoding` are only sent for create/update actions; a delete
/// action is just `action` plus `file_path`.
#[derive(Debug, Serialize)]
pub(crate) struct CommitAction<'a> {
    pub action: &'a str,
    pub file_path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoding: Option<&'a str>,
}

/// Body of `POST /repository/commits`.
#[derive(Debug, Serialize)]
pub(crate) struct CreateCommit<'a> {
    pub branch: &'a str,
    pub commit_message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_branch: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_sha: Option<&'a str>,
    pub author_name: &'a str,
    pub author_email: &'a str,
    pub actions: &'a [CommitAction<'a>],
}

/// Body of `POST /repository/tags`.
#[derive(Debug, Serialize)]
pub(crate) struct CreateTag<'a> {
    pub tag_name: &'a str,
    #[serde(rename = "ref")]
    pub ref_: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<&'a str>,
}

/// Body of `POST /releases`.
#[derive(Debug, Serialize)]
pub(crate) struct CreateRelease<'a> {
    pub tag_name: &'a str,
    pub name: &'a str,
    pub description: &'a str,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_: Option<&'a str>,
}

/// Body of `POST /releases/:tag/assets/links`.
#[derive(Debug, Serialize)]
pub(crate) struct CreateReleaseLink<'a> {
    pub name: &'a str,
    pub url: &'a str,
}
