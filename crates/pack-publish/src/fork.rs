//! Fork/upstream comparison.
//!
//! A fork is a real clone, not a URL rewrite. [`clone_upstream`] caches a bare
//! clone with `repository-git`, resolves the requested branch, and reads
//! `pack.toml`/`pack.lock.json` at that commit. The comparison then uses
//! `pack-lock` for the semantic lock diff and `pack-diff` for the release-level
//! changelog, so a fork can accept selected upstream artifacts or overrides
//! without copying the whole upstream tree.
//!
//! The upstream record written by a fork publish is `.clyro/upstream.json`. It
//! contains the sanitized clone URL, the compared commit and the lock digest, never
//! a token.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use credential_store::MemoryStore;
use launcher_utils::{HashAlgorithm, hash_reader};
use pack_core::io;
use pack_core::model::artifact::Artifact;
use pack_core::model::hashes::ArtifactHashes;
use pack_core::model::lock::{OverrideEntry, PackLock};
use pack_core::model::manifest::PackManifest;
use pack_core::model::source::ArtifactSource;
use pack_diff::{
    OverrideFile, ReleaseInfo, ReleaseSnapshot, diff_releases, render_release_markdown,
};
use pack_lock::{LockDiff, LockDigest, OverrideScope, compare_locks, diff_locks};
use repository_api::{FileChange, validate_repository_path};
use repository_git::{
    CachedRepository, ClonePolicy, CommitId, RefSelector, RemoteRef, RepositoryCache, resolve,
};
use serde::{Deserialize, Serialize};

use crate::error::{PublishError, PublishResult};

/// Default ceiling for a lock read from an upstream clone.
pub const MAX_UPSTREAM_LOCK_BYTES: u64 = 64 * 1024 * 1024;
/// Default ceiling for an upstream `pack.toml`.
pub const MAX_UPSTREAM_MANIFEST_BYTES: u64 = 1024 * 1024;
/// Default ceiling for one selected upstream payload (override or embedded file).
pub const MAX_UPSTREAM_PAYLOAD_BYTES: u64 = 50 * 1024 * 1024;

/// Reads repository-relative bytes from the upstream tree being compared.
///
/// Selective apply never copies a whole upstream tree: it asks for exactly the
/// override and embedded-object paths that the caller selected.
pub trait ForkContentSource {
    /// Reads one repository-relative path at the compared upstream commit.
    fn read(&self, path: &str) -> PublishResult<Vec<u8>>;
}

/// [`ForkContentSource`] backed by a cached bare clone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitForkContent {
    repository: CachedRepository,
    commit: CommitId,
    max_bytes: u64,
}

impl GitForkContent {
    /// Builds a reader for one commit.
    pub fn new(repository: CachedRepository, commit: CommitId) -> Self {
        Self {
            repository,
            commit,
            max_bytes: MAX_UPSTREAM_PAYLOAD_BYTES,
        }
    }

    /// Changes the per-file ceiling.
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }
}

impl ForkContentSource for GitForkContent {
    fn read(&self, path: &str) -> PublishResult<Vec<u8>> {
        validate_repository_path(path)?;
        let file =
            repository_git::read_file_at(&self.repository, &self.commit, path, self.max_bytes)?;
        Ok(file.data)
    }
}

/// An upstream snapshot plus a reader for the same commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamClone {
    /// Parsed documents at the commit.
    pub snapshot: UpstreamSnapshot,
    /// Bounded reader for selected payloads at the same commit.
    pub content: GitForkContent,
}

/// Where to clone the upstream from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamSource {
    /// URL or absolute local path accepted by `repository-git`.
    pub url: String,
    /// Branch to compare. `None` uses the remote default branch.
    pub branch: Option<String>,
}

impl UpstreamSource {
    /// Builds a source for the default branch.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            branch: None,
        }
    }

    /// Pins a branch.
    pub fn with_branch(mut self, branch: impl Into<String>) -> Self {
        self.branch = Some(branch.into());
        self
    }
}

/// A parsed upstream at one immutable commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamSnapshot {
    /// Sanitized clone URL.
    pub repository: String,
    /// Branch that was resolved, when one was requested.
    pub branch: Option<String>,
    /// Full commit id.
    pub commit: String,
    /// Upstream `pack.toml`.
    pub manifest: PackManifest,
    /// Upstream `pack.lock.json`.
    pub lock: PackLock,
}

/// Record written into a fork repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkRecord {
    /// Schema version this record was written against.
    pub schema_version: u32,
    /// Sanitized upstream clone URL.
    pub upstream: String,
    /// Branch that was compared, when one was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Commit the comparison used.
    pub commit: String,
    /// Canonical digest of the upstream lock.
    pub lock_digest: String,
}

/// Which side of the comparison a selectable row describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ForkRowKind {
    /// A lock artifact.
    Artifact,
    /// A lock override file.
    Override,
}

/// State of one row relative to the local lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ForkRowState {
    /// Upstream has it, local does not.
    UpstreamOnly,
    /// Both have it, but the content or source differs.
    Updated,
    /// Local has it, upstream does not. Not selectable: accepting a removal is a
    /// separate decision.
    LocalOnly,
}

/// One artifact or override a fork can accept from upstream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkSelectableRow {
    /// Artifact or override.
    pub kind: ForkRowKind,
    /// How the row differs from local.
    pub state: ForkRowState,
    /// True when the row can be passed to [`apply_selection`].
    pub selectable: bool,
    /// Artifact id, when this row is an artifact.
    pub id: Option<String>,
    /// Instance-relative artifact target.
    pub target: Option<String>,
    /// Override layer, when this row is an override.
    pub scope: Option<OverrideScope>,
    /// Override-relative path.
    pub path: Option<String>,
    /// Upstream artifact/override size.
    pub upstream_size: Option<u64>,
    /// Local artifact/override size.
    pub local_size: Option<u64>,
    /// Upstream SHA-256, when present.
    pub upstream_sha256: Option<String>,
    /// Local SHA-256, when present.
    pub local_sha256: Option<String>,
}

/// One override selected for a selective apply.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ForkOverrideSelection {
    /// Layer the file belongs to.
    pub scope: OverrideScope,
    /// Override-relative path.
    pub path: String,
}

impl ForkOverrideSelection {
    /// Builds a selection entry.
    pub fn new(scope: OverrideScope, path: impl Into<String>) -> Self {
        Self {
            scope,
            path: path.into(),
        }
    }
}

/// The upstream rows a caller accepted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForkSelection {
    /// Artifact ids from the upstream lock.
    pub artifacts: Vec<String>,
    /// Override files from the upstream lock.
    pub overrides: Vec<ForkOverrideSelection>,
}

impl ForkSelection {
    /// Empty selection.
    pub fn new() -> Self {
        Self::default()
    }

    /// True when nothing was selected.
    pub fn is_empty(&self) -> bool {
        self.artifacts.is_empty() && self.overrides.is_empty()
    }

    /// Adds one artifact id.
    pub fn with_artifact(mut self, id: impl Into<String>) -> Self {
        self.artifacts.push(id.into());
        self
    }

    /// Adds one override file.
    pub fn with_override(mut self, scope: OverrideScope, path: impl Into<String>) -> Self {
        self.overrides.push(ForkOverrideSelection::new(scope, path));
        self
    }

    /// Builds a selection from selectable rows.
    pub fn from_rows(rows: &[ForkSelectableRow]) -> Self {
        let mut selection = Self::new();
        for row in rows.iter().filter(|row| row.selectable) {
            match row.kind {
                ForkRowKind::Artifact => {
                    if let Some(id) = &row.id {
                        selection.artifacts.push(id.clone());
                    }
                }
                ForkRowKind::Override => {
                    if let (Some(scope), Some(path)) = (row.scope, &row.path) {
                        selection
                            .overrides
                            .push(ForkOverrideSelection::new(scope, path.clone()));
                    }
                }
            }
        }
        selection
    }
}

/// Local documents plus the upstream byte source a selective apply reads.
pub struct ForkDocuments<'a> {
    /// Local `pack.toml`.
    pub manifest: PackManifest,
    /// Local lock the selection is merged into.
    pub lock: PackLock,
    /// Reader for selected payloads at the upstream commit.
    pub content: &'a dyn ForkContentSource,
}

impl<'a> ForkDocuments<'a> {
    /// Builds the apply input.
    pub fn new(manifest: PackManifest, lock: PackLock, content: &'a dyn ForkContentSource) -> Self {
        Self {
            manifest,
            lock,
            content,
        }
    }
}

/// Result of applying a selection: a valid lock, its digest and the payload changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkApply {
    /// Merged lock, re-validated and re-stamped.
    pub lock: PackLock,
    /// Canonical digest of the merged content.
    pub digest: LockDigest,
    /// Files to write: `pack.lock.json` plus selected override/embedded payloads.
    pub changes: Vec<FileChange>,
}

/// What a fork shares with its upstream and what differs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkComparison {
    /// Upstream facts.
    pub upstream: UpstreamSnapshot,
    /// Local `pack.toml` the comparison started from.
    pub local_manifest: PackManifest,
    /// Local lock the comparison started from.
    pub local_lock: PackLock,
    /// Digest of the upstream lock content.
    pub upstream_digest: LockDigest,
    /// Digest of the local lock content.
    pub local_digest: LockDigest,
    /// True when the locks describe the same content.
    pub equivalent: bool,
    /// Detailed artifact/runtime/override diff (upstream -> local).
    pub diff: LockDiff,
    /// Deterministic one-line changes from `pack-lock`.
    pub changelog: Vec<String>,
    /// Release-level Markdown from `pack-diff`.
    pub markdown: String,
}

impl ForkComparison {
    /// Builds the record a fork publish should write.
    pub fn record(&self) -> ForkRecord {
        ForkRecord {
            schema_version: 1,
            upstream: self.upstream.repository.clone(),
            branch: self.upstream.branch.clone(),
            commit: self.upstream.commit.clone(),
            lock_digest: self.upstream_digest.to_string(),
        }
    }

    /// Picks upstream artifacts by id. Unknown ids are a typed configuration error.
    pub fn select_artifacts(&self, ids: &[&str]) -> PublishResult<Vec<Artifact>> {
        let mut selected = Vec::new();
        for id in ids {
            let artifact =
                self.upstream
                    .lock
                    .artifact(id)
                    .cloned()
                    .ok_or_else(|| PublishError::Config {
                        detail: format!("upstream lock has no artifact `{id}`"),
                    })?;
            selected.push(artifact);
        }
        Ok(selected)
    }

    /// Picks upstream overrides from one layer by path.
    pub fn select_overrides(
        &self,
        scope: OverrideScope,
        paths: &[&str],
    ) -> PublishResult<Vec<OverrideEntry>> {
        let entries = match scope {
            OverrideScope::Common => &self.upstream.lock.overrides.common,
            OverrideScope::Client => &self.upstream.lock.overrides.client,
            OverrideScope::Server => &self.upstream.lock.overrides.server,
        };
        let mut selected = Vec::new();
        for path in paths {
            let entry = entries
                .iter()
                .find(|entry| entry.path == *path)
                .cloned()
                .ok_or_else(|| PublishError::Config {
                    detail: format!("upstream {} overrides have no `{path}`", scope.as_str()),
                })?;
            selected.push(entry);
        }
        Ok(selected)
    }

    /// Artifact and override rows a fork can accept from upstream.
    ///
    /// Rows are sorted: artifacts by id, then overrides by layer and path. Only
    /// upstream-only and changed rows are selectable; a local-only row is reported
    /// so the UI can explain why it is not part of "accept upstream".
    pub fn selectable_rows(&self) -> Vec<ForkSelectableRow> {
        let mut rows = Vec::new();

        let mut artifact_ids: BTreeSet<&str> = BTreeSet::new();
        artifact_ids.extend(
            self.upstream
                .lock
                .artifacts
                .iter()
                .map(|artifact| artifact.id.as_str()),
        );
        artifact_ids.extend(
            self.local_lock
                .artifacts
                .iter()
                .map(|artifact| artifact.id.as_str()),
        );
        for id in artifact_ids {
            let upstream = self.upstream.lock.artifact(id);
            let local = self.local_lock.artifact(id);
            let (state, selectable) = match (upstream, local) {
                (Some(_), None) => (ForkRowState::UpstreamOnly, true),
                (Some(upstream), Some(local)) if upstream != local => (ForkRowState::Updated, true),
                (Some(_), Some(_)) => continue,
                (None, Some(_)) => (ForkRowState::LocalOnly, false),
                (None, None) => continue,
            };
            rows.push(ForkSelectableRow {
                kind: ForkRowKind::Artifact,
                state,
                selectable,
                id: Some(id.to_owned()),
                target: upstream.or(local).map(|artifact| artifact.target.clone()),
                scope: None,
                path: None,
                upstream_size: upstream.map(|artifact| artifact.size),
                local_size: local.map(|artifact| artifact.size),
                upstream_sha256: upstream.and_then(|artifact| artifact.hashes.sha256.clone()),
                local_sha256: local.and_then(|artifact| artifact.hashes.sha256.clone()),
            });
        }

        for scope in [
            OverrideScope::Common,
            OverrideScope::Client,
            OverrideScope::Server,
        ] {
            let upstream_entries = override_entries(&self.upstream.lock, scope);
            let local_entries = override_entries(&self.local_lock, scope);
            let mut paths: BTreeSet<&str> = BTreeSet::new();
            paths.extend(upstream_entries.iter().map(|entry| entry.path.as_str()));
            paths.extend(local_entries.iter().map(|entry| entry.path.as_str()));
            for path in paths {
                let upstream = upstream_entries
                    .iter()
                    .find(|entry| entry.path.eq_ignore_ascii_case(path));
                let local = local_entries
                    .iter()
                    .find(|entry| entry.path.eq_ignore_ascii_case(path));
                let (state, selectable) = match (upstream, local) {
                    (Some(_), None) => (ForkRowState::UpstreamOnly, true),
                    (Some(upstream), Some(local)) if upstream != local => {
                        (ForkRowState::Updated, true)
                    }
                    (Some(_), Some(_)) => continue,
                    (None, Some(_)) => (ForkRowState::LocalOnly, false),
                    (None, None) => continue,
                };
                rows.push(ForkSelectableRow {
                    kind: ForkRowKind::Override,
                    state,
                    selectable,
                    id: None,
                    target: None,
                    scope: Some(scope),
                    path: Some(path.to_owned()),
                    upstream_size: upstream.map(|entry| entry.size),
                    local_size: local.map(|entry| entry.size),
                    upstream_sha256: upstream.and_then(|entry| entry.hashes.sha256.clone()),
                    local_sha256: local.and_then(|entry| entry.hashes.sha256.clone()),
                });
            }
        }

        rows
    }

    /// Local documents plus a reader for the compared upstream commit.
    pub fn documents<'a>(&self, content: &'a dyn ForkContentSource) -> ForkDocuments<'a> {
        ForkDocuments::new(
            self.local_manifest.clone(),
            self.local_lock.clone(),
            content,
        )
    }
}

/// Applies only the selected upstream artifacts and overrides to local documents.
///
/// Unselected artifacts and overrides stay exactly as they are in
/// `documents.lock`; removals are never inferred. Selected embedded/override
/// payloads are read through `documents.content` and verified against the
/// upstream size and SHA-256 before they become file changes. The merged lock is
/// sorted, validated, and re-stamped with a fresh canonical digest.
pub fn apply_selection(
    documents: &ForkDocuments<'_>,
    upstream: &PackLock,
    selection: &ForkSelection,
) -> PublishResult<ForkApply> {
    if selection.is_empty() {
        return Err(PublishError::Config {
            detail: "select at least one upstream artifact or override".to_owned(),
        });
    }

    let mut merged = documents.lock.clone();
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut seen_artifacts = BTreeSet::new();
    for id in &selection.artifacts {
        if !seen_artifacts.insert(id.as_str()) {
            return Err(PublishError::Config {
                detail: format!("artifact `{id}` was selected twice"),
            });
        }
        let artifact = upstream
            .artifact(id)
            .cloned()
            .ok_or_else(|| PublishError::Config {
                detail: format!("upstream lock has no artifact `{id}`"),
            })?;
        ensure_target_free(&merged, artifact.id.as_str(), &artifact.target)?;
        match merged
            .artifacts
            .iter_mut()
            .find(|existing| existing.id == artifact.id)
        {
            Some(existing) => *existing = artifact.clone(),
            None => merged.artifacts.push(artifact.clone()),
        }
        if let ArtifactSource::Embedded { path } = &artifact.source {
            let bytes = documents.content.read(path)?;
            verify_payload(&artifact.target, &bytes, artifact.size, &artifact.hashes)?;
            // A pack's embedded bytes live at their content digest. An upstream
            // lock is untrusted input: `pack_core` only checks that the path is
            // relative, so a crafted `path` could point at `pack.toml` (or any
            // other document) and the selective apply would merge those bytes
            // into the fork. Pin it to the content-addressed location, the same
            // rule `build_layout` enforces for a normal publish.
            let Some(digest) = artifact.hashes.sha256() else {
                return Err(PublishError::Config {
                    detail: format!(
                        "upstream embedded artifact `{}` has no SHA-256 to address its bytes",
                        artifact.id
                    ),
                });
            };
            let expected = format!("files/sha256/{digest}");
            if path != &expected {
                return Err(PublishError::Config {
                    detail: format!(
                        "upstream embedded artifact `{}` points at `{path}`, not its content-addressed path `{expected}`",
                        artifact.id
                    ),
                });
            }
            insert_change(&mut files, path, bytes)?;
        }
    }

    let mut seen_overrides = BTreeSet::new();
    for selected in &selection.overrides {
        if !seen_overrides.insert((selected.scope, selected.path.as_str())) {
            return Err(PublishError::Config {
                detail: format!(
                    "{} override `{}` was selected twice",
                    selected.scope.as_str(),
                    selected.path
                ),
            });
        }
        let entry = override_entries(upstream, selected.scope)
            .iter()
            .find(|entry| entry.path.eq_ignore_ascii_case(&selected.path))
            .cloned()
            .ok_or_else(|| PublishError::Config {
                detail: format!(
                    "upstream {} overrides have no `{}`",
                    selected.scope.as_str(),
                    selected.path
                ),
            })?;
        let repository_path = format!("overrides/{}/{}", selected.scope.as_str(), entry.path);
        let bytes = documents.content.read(&repository_path)?;
        verify_payload(&entry.path, &bytes, entry.size, &entry.hashes)?;
        insert_change(&mut files, &repository_path, bytes)?;

        let set = override_entries_mut(&mut merged, selected.scope);
        match set
            .iter_mut()
            .find(|existing| existing.path.eq_ignore_ascii_case(&entry.path))
        {
            Some(existing) => *existing = entry,
            None => set.push(entry),
        }
    }

    merged
        .artifacts
        .sort_by(|left, right| left.id.cmp(&right.id));
    merged
        .overrides
        .common
        .sort_by(|left, right| left.path.cmp(&right.path));
    merged
        .overrides
        .client
        .sort_by(|left, right| left.path.cmp(&right.path));
    merged
        .overrides
        .server
        .sort_by(|left, right| left.path.cmp(&right.path));
    if let Some(release) = merged.release.as_mut() {
        release.lock_digest = None;
    }
    pack_core::validation::validate_lock(&merged)?;
    pack_core::validation::validate_pair(&documents.manifest, &merged)?;
    let digest = pack_lock::compute_digest(&merged)?;
    if let Some(release) = merged.release.as_ref() {
        let channel = release.channel.clone();
        pack_lock::stamp_lock_release(&mut merged, channel)?;
    }

    let lock_text = io::serialize_lock(&merged)?;
    insert_change(&mut files, "pack.lock.json", lock_text.into_bytes())?;

    let mut changes = Vec::with_capacity(files.len());
    for (path, bytes) in files {
        validate_repository_path(&path)?;
        changes.push(FileChange::new(path, bytes));
    }
    Ok(ForkApply {
        lock: merged,
        digest,
        changes,
    })
}

fn override_entries(lock: &PackLock, scope: OverrideScope) -> &Vec<OverrideEntry> {
    match scope {
        OverrideScope::Common => &lock.overrides.common,
        OverrideScope::Client => &lock.overrides.client,
        OverrideScope::Server => &lock.overrides.server,
    }
}

fn override_entries_mut(lock: &mut PackLock, scope: OverrideScope) -> &mut Vec<OverrideEntry> {
    match scope {
        OverrideScope::Common => &mut lock.overrides.common,
        OverrideScope::Client => &mut lock.overrides.client,
        OverrideScope::Server => &mut lock.overrides.server,
    }
}

fn ensure_target_free(lock: &PackLock, own_id: &str, target: &str) -> PublishResult<()> {
    if let Some(existing) = lock.artifacts.iter().find(|artifact| {
        artifact.id.as_str() != own_id && artifact.target.eq_ignore_ascii_case(target)
    }) {
        return Err(PublishError::SelectionConflict {
            path: target.to_owned(),
            detail: format!("artifact `{}` already writes that target", existing.id),
        });
    }
    Ok(())
}

fn verify_payload(
    path: &str,
    bytes: &[u8],
    size: u64,
    hashes: &ArtifactHashes,
) -> PublishResult<()> {
    if bytes.len() as u64 != size {
        return Err(PublishError::ProviderMismatch {
            path: path.to_owned(),
            detail: format!(
                "upstream size changed: {} read vs {} in the lock",
                bytes.len(),
                size
            ),
        });
    }
    let expected = hashes.sha256().ok_or_else(|| PublishError::Config {
        detail: format!("upstream `{path}` has no SHA-256 to verify the copied bytes"),
    })?;
    let actual = hash_reader(HashAlgorithm::Sha256, bytes).map_err(|source| PublishError::Io {
        path: path.into(),
        source,
    })?;
    if !launcher_utils::constant_time_eq_hex(&actual, expected) {
        return Err(PublishError::ProviderMismatch {
            path: path.to_owned(),
            detail: "upstream SHA-256 changed since the lock was written".to_owned(),
        });
    }
    Ok(())
}

fn insert_change(
    files: &mut BTreeMap<String, Vec<u8>>,
    path: &str,
    bytes: Vec<u8>,
) -> PublishResult<()> {
    validate_repository_path(path)?;
    if let Some(existing) = files.get(path) {
        if existing != &bytes {
            return Err(PublishError::Config {
                detail: format!("two selected files want different bytes at `{path}`"),
            });
        }
        return Ok(());
    }
    files.insert(path.to_owned(), bytes);
    Ok(())
}

/// Clones (or reuses) the upstream and reads both documents at one commit.
pub async fn clone_upstream(
    cache_root: impl AsRef<Path>,
    source: &UpstreamSource,
) -> PublishResult<UpstreamSnapshot> {
    Ok(clone_upstream_full(cache_root, source).await?.snapshot)
}

/// Like [`clone_upstream`], but keeps the cached repository so selected
/// payloads can be read later without a second clone.
pub async fn clone_upstream_full(
    cache_root: impl AsRef<Path>,
    source: &UpstreamSource,
) -> PublishResult<UpstreamClone> {
    let remote = match &source.branch {
        Some(branch) => {
            RemoteRef::new(&source.url)?.with_selector(RefSelector::branch(branch.clone())?)
        }
        None => RemoteRef::new(&source.url)?,
    };
    let store = MemoryStore::new();
    let cache = RepositoryCache::new(cache_root.as_ref());
    let cached = cache
        .ensure_cloned(&remote, &store, ClonePolicy::default())
        .await?;
    let commit = resolve(&cached, &remote.selector)?;

    let manifest_file =
        repository_git::read_file_at(&cached, &commit, "pack.toml", MAX_UPSTREAM_MANIFEST_BYTES)?;
    let lock_file =
        repository_git::read_file_at(&cached, &commit, "pack.lock.json", MAX_UPSTREAM_LOCK_BYTES)?;
    let manifest_text =
        std::str::from_utf8(&manifest_file.data).map_err(|error| PublishError::Config {
            detail: format!("upstream pack.toml is not UTF-8: {error}"),
        })?;
    let lock_text = std::str::from_utf8(&lock_file.data).map_err(|error| PublishError::Config {
        detail: format!("upstream pack.lock.json is not UTF-8: {error}"),
    })?;
    let manifest = io::parse_manifest(manifest_text)?.manifest;
    let lock = io::parse_lock(lock_text)?.lock;
    pack_core::validation::validate_lock(&lock)?;
    pack_core::validation::validate_pair(&manifest, &lock)?;

    let snapshot = UpstreamSnapshot {
        repository: remote.url.display().to_owned(),
        branch: source.branch.clone(),
        commit: commit.as_str().to_owned(),
        manifest,
        lock,
    };
    Ok(UpstreamClone {
        snapshot,
        content: GitForkContent::new(cached, commit),
    })
}

/// Compares a local manifest/lock with an upstream snapshot.
pub fn compare_fork(
    local_manifest: &PackManifest,
    local_lock: &PackLock,
    upstream: &UpstreamSnapshot,
) -> PublishResult<ForkComparison> {
    let comparison = compare_locks(&upstream.lock, local_lock)?;
    let diff = diff_locks(&upstream.lock, local_lock);
    let changelog = diff.render_changelog();

    let base = snapshot(upstream.manifest.clone(), upstream.lock.clone());
    let remote = snapshot(local_manifest.clone(), local_lock.clone());
    let release_diff = diff_releases(base, remote);
    let markdown = render_release_markdown(&release_diff);

    Ok(ForkComparison {
        upstream: upstream.clone(),
        local_manifest: local_manifest.clone(),
        local_lock: local_lock.clone(),
        upstream_digest: comparison.before.clone(),
        local_digest: comparison.after.clone(),
        equivalent: comparison.equivalent,
        diff,
        changelog,
        markdown,
    })
}

fn snapshot(manifest: PackManifest, lock: PackLock) -> ReleaseSnapshot {
    let (channel, git_tag, min_launcher_version) = match lock.release.as_ref() {
        Some(release) => (
            release.channel.clone(),
            release.git_tag.clone(),
            release.min_launcher_version.clone(),
        ),
        None => (pack_core::ReleaseChannel::Stable, None, None),
    };
    let info = ReleaseInfo {
        license: manifest.license.clone(),
        sources: Vec::new(),
        channel,
        git_tag,
        min_launcher_version,
    };
    let mut overrides = Vec::new();
    for (scope, entries) in [
        (OverrideScope::Common, &lock.overrides.common),
        (OverrideScope::Client, &lock.overrides.client),
        (OverrideScope::Server, &lock.overrides.server),
    ] {
        for entry in entries {
            overrides.push(OverrideFile::from_entry(scope, entry, None));
        }
    }
    ReleaseSnapshot {
        manifest,
        lock,
        overrides,
        info,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pack_core::model::artifact::{Artifact, ArtifactKind};
    use pack_core::model::hashes::ArtifactHashes;
    use pack_core::model::lock::{LockedPack, OverrideSet, ReleaseMetadata};
    use pack_core::model::manifest::{Distribution, Links, OverrideLayout};
    use pack_core::model::runtime::{GameRef, LockedRuntime};
    use pack_core::model::source::ArtifactSource;
    use pack_core::{ArtifactId, Side};
    use repository_git::{CommitIdentity, RepositoryWriter};
    use semver::Version;
    use std::path::PathBuf;

    fn manifest() -> PackManifest {
        PackManifest {
            schema_version: 1,
            id: "com.example.pack".parse().expect("id"),
            name: "Example".to_owned(),
            version: Version::new(1, 0, 0),
            summary: None,
            description: None,
            authors: Vec::new(),
            license: Some("MIT".to_owned()),
            links: Links::default(),
            game: GameRef::minecraft("1.21.1"),
            loader: None,
            java: None,
            distribution: Distribution::default(),
            requires: Vec::new(),
            dependencies: Vec::new(),
            overrides: OverrideLayout::default(),
            icon: None,
            screenshots: Vec::new(),
        }
    }

    fn artifact(id: &str, target: &str, byte: char) -> Artifact {
        Artifact {
            id: ArtifactId::new(id).expect("id"),
            kind: ArtifactKind::Mod,
            target: target.to_owned(),
            side: Side::Both,
            required: true,
            size: 10,
            hashes: ArtifactHashes::from_sha256(byte.to_string().repeat(64)),
            source: ArtifactSource::Direct {
                url: format!("https://example.org/{id}.jar"),
            },
            metadata: None,
        }
    }

    fn lock(artifacts: Vec<Artifact>) -> PackLock {
        PackLock {
            schema_version: 1,
            stage: pack_core::LockStage::Final,
            pack: LockedPack {
                id: "com.example.pack".parse().expect("id"),
                version: Version::new(1, 0, 0),
            },
            runtime: LockedRuntime {
                game: GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts,
            overrides: OverrideSet::default(),
            release: Some(ReleaseMetadata {
                version: Version::new(1, 0, 0),
                channel: pack_core::ReleaseChannel::Stable,
                git_tag: Some("v1.0.0".to_owned()),
                lock_digest: None,
                min_launcher_version: None,
            }),
        }
    }

    fn stamped(mut lock: PackLock) -> PackLock {
        pack_lock::stamp_lock_release(&mut lock, pack_core::ReleaseChannel::Stable).expect("stamp");
        lock
    }

    #[derive(Default)]
    struct MemoryContent {
        files: BTreeMap<String, Vec<u8>>,
    }

    impl MemoryContent {
        fn with(mut self, path: &str, bytes: &[u8]) -> Self {
            self.files.insert(path.to_owned(), bytes.to_vec());
            self
        }
    }

    impl ForkContentSource for MemoryContent {
        fn read(&self, path: &str) -> PublishResult<Vec<u8>> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| PublishError::Config {
                    detail: format!("test content has no `{path}`"),
                })
        }
    }

    fn sha256(bytes: &[u8]) -> String {
        hash_reader(HashAlgorithm::Sha256, bytes).expect("hash")
    }

    fn embedded(id: &str, target: &str, repo_path: &str, bytes: &[u8]) -> Artifact {
        Artifact {
            id: ArtifactId::new(id).expect("id"),
            kind: ArtifactKind::File,
            target: target.to_owned(),
            side: Side::Both,
            required: true,
            size: bytes.len() as u64,
            hashes: ArtifactHashes::from_sha256(sha256(bytes)),
            source: ArtifactSource::Embedded {
                path: repo_path.to_owned(),
            },
            metadata: None,
        }
    }

    fn override_entry(path: &str, bytes: &[u8]) -> OverrideEntry {
        OverrideEntry {
            path: path.to_owned(),
            size: bytes.len() as u64,
            hashes: ArtifactHashes::from_sha256(sha256(bytes)),
        }
    }

    fn identity() -> CommitIdentity {
        CommitIdentity {
            name: "Test".to_owned(),
            email: "test@example.com".to_owned(),
            time_unix: 1_700_000_000,
            offset_minutes: 0,
        }
    }

    async fn upstream_repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_path = dir.path().join("upstream");
        let writer = RepositoryWriter::init(&repo_path, "main").expect("init");
        let manifest_text = io::serialize_manifest(&manifest()).expect("manifest");
        let lock_text = io::serialize_lock(&stamped(lock(vec![artifact(
            "upstream",
            "mods/upstream.jar",
            'a',
        )])))
        .expect("lock");
        writer
            .stage_bytes("pack.toml", manifest_text.as_bytes(), false)
            .expect("stage manifest");
        writer
            .stage_bytes("pack.lock.json", lock_text.as_bytes(), false)
            .expect("stage lock");
        writer
            .commit("upstream", &identity(), &identity())
            .expect("commit");
        (dir, repo_path)
    }

    #[tokio::test]
    async fn clone_reads_both_documents_and_compares() {
        let (dir, repo_path) = upstream_repo().await;
        let cache = dir.path().join("cache");
        let source =
            UpstreamSource::new(repo_path.to_string_lossy().to_string()).with_branch("main");
        let upstream = clone_upstream(&cache, &source).await.expect("clone");
        assert_eq!(upstream.branch.as_deref(), Some("main"));
        assert_eq!(upstream.lock.artifacts.len(), 1);

        let local_lock = stamped(lock(vec![
            artifact("upstream", "mods/upstream.jar", 'a'),
            artifact("local", "mods/local.jar", 'b'),
        ]));
        let comparison = compare_fork(&manifest(), &local_lock, &upstream).expect("compare");
        assert!(!comparison.equivalent);
        assert_eq!(comparison.diff.artifacts.added.len(), 1);
        assert!(!comparison.markdown.is_empty());
        assert_eq!(comparison.record().commit, upstream.commit);
        assert_eq!(comparison.record().schema_version, 1);
    }

    #[tokio::test]
    async fn selective_upstream_artifacts_can_be_applied() {
        let (dir, repo_path) = upstream_repo().await;
        let upstream = clone_upstream(
            dir.path().join("cache"),
            &UpstreamSource::new(repo_path.to_string_lossy().to_string()),
        )
        .await
        .expect("clone");
        let local = stamped(lock(vec![artifact("local", "mods/local.jar", 'b')]));
        let comparison = compare_fork(&manifest(), &local, &upstream).expect("compare");
        let content = MemoryContent::default();
        let documents = comparison.documents(&content);
        let selection = ForkSelection::new().with_artifact("upstream");
        let applied =
            apply_selection(&documents, &comparison.upstream.lock, &selection).expect("apply");
        assert!(applied.lock.artifact("upstream").is_some());
        assert!(applied.lock.artifact("local").is_some());
        assert_eq!(
            applied
                .lock
                .release
                .as_ref()
                .and_then(|r| r.lock_digest.clone()),
            Some(applied.digest.clone())
        );
        assert_eq!(
            applied.changes,
            [FileChange::new(
                "pack.lock.json",
                io::serialize_lock(&applied.lock).expect("lock")
            )]
        );
        let missing = ForkSelection::new().with_artifact("missing");
        assert_eq!(
            apply_selection(&documents, &comparison.upstream.lock, &missing)
                .expect_err("missing")
                .code(),
            "config"
        );
    }

    #[test]
    fn selectable_rows_map_to_a_selection() {
        let upstream_lock = lock(vec![
            artifact("new", "mods/new.jar", 'a'),
            artifact("changed", "mods/changed.jar", 'c'),
        ]);
        let local_lock = lock(vec![
            artifact("changed", "mods/changed.jar", 'b'),
            artifact("local", "mods/local.jar", 'd'),
        ]);
        let upstream = UpstreamSnapshot {
            repository: "https://example.org/upstream".into(),
            branch: Some("main".into()),
            commit: "a".repeat(40),
            manifest: manifest(),
            lock: upstream_lock,
        };
        let comparison = compare_fork(&manifest(), &local_lock, &upstream).expect("compare");
        let rows = comparison.selectable_rows();
        let new = rows
            .iter()
            .find(|row| row.id.as_deref() == Some("new"))
            .expect("new row");
        assert_eq!(new.state, ForkRowState::UpstreamOnly);
        assert!(new.selectable);
        let changed = rows
            .iter()
            .find(|row| row.id.as_deref() == Some("changed"))
            .expect("changed row");
        assert_eq!(changed.state, ForkRowState::Updated);
        assert!(changed.selectable);
        let local = rows
            .iter()
            .find(|row| row.id.as_deref() == Some("local"))
            .expect("local row");
        assert_eq!(local.state, ForkRowState::LocalOnly);
        assert!(!local.selectable);

        let selection = ForkSelection::from_rows(&rows);
        assert_eq!(selection.artifacts, ["changed", "new"]);
        assert!(selection.overrides.is_empty());
    }

    #[test]
    fn selective_apply_emits_verified_override_changes() {
        let override_bytes = b"enabled = true\n";
        let embedded_bytes = b"custom mod bytes";
        let embedded_path = format!("files/sha256/{}", sha256(embedded_bytes));
        let mut upstream_lock = lock(vec![embedded(
            "embedded",
            "mods/custom.jar",
            &embedded_path,
            embedded_bytes,
        )]);
        upstream_lock
            .overrides
            .common
            .push(override_entry("config/example.toml", override_bytes));

        let mut local_lock = lock(vec![artifact("local", "mods/local.jar", 'b')]);
        local_lock.overrides.common.push(OverrideEntry {
            path: "config/keep.toml".into(),
            size: 3,
            hashes: ArtifactHashes::from_sha256(sha256(b"key")),
        });
        let local_before = local_lock.clone();

        let upstream = UpstreamSnapshot {
            repository: "https://example.org/upstream".into(),
            branch: None,
            commit: "a".repeat(40),
            manifest: manifest(),
            lock: upstream_lock.clone(),
        };
        let comparison = compare_fork(&manifest(), &local_lock, &upstream).expect("compare");
        let content = MemoryContent::default()
            .with(&embedded_path, embedded_bytes)
            .with("overrides/common/config/example.toml", override_bytes);
        let documents = comparison.documents(&content);
        let selection = ForkSelection::new()
            .with_artifact("embedded")
            .with_override(OverrideScope::Common, "config/example.toml");
        let applied =
            apply_selection(&documents, &comparison.upstream.lock, &selection).expect("apply");

        assert!(applied.lock.artifact("embedded").is_some());
        assert!(applied.lock.artifact("local").is_some());
        assert_eq!(applied.lock.overrides.common[0].path, "config/example.toml");
        assert_eq!(applied.lock.overrides.common[1].path, "config/keep.toml");
        // unselected local content is untouched
        assert_eq!(
            applied.lock.artifact("local"),
            local_before.artifact("local")
        );
        assert_eq!(
            applied
                .lock
                .overrides
                .common
                .iter()
                .find(|entry| entry.path == "config/keep.toml"),
            local_before
                .overrides
                .common
                .iter()
                .find(|entry| entry.path == "config/keep.toml")
        );
        assert_eq!(
            pack_lock::compute_digest(&applied.lock).expect("digest"),
            applied.digest
        );
        assert_eq!(
            applied
                .lock
                .release
                .as_ref()
                .and_then(|r| r.lock_digest.clone()),
            Some(applied.digest)
        );
        assert!(
            applied
                .changes
                .iter()
                .any(|file| file.path == embedded_path)
        );
        assert!(
            applied
                .changes
                .iter()
                .any(|file| file.path == "overrides/common/config/example.toml")
        );
        assert!(
            applied
                .changes
                .iter()
                .any(|file| file.path == "pack.lock.json")
        );
    }

    #[test]
    fn selected_artifact_target_collision_is_a_typed_conflict() {
        let upstream_lock = lock(vec![artifact("upstream", "mods/shared.jar", 'a')]);
        let local_lock = lock(vec![artifact("local", "mods/shared.jar", 'b')]);
        let upstream = UpstreamSnapshot {
            repository: "https://example.org/upstream".into(),
            branch: None,
            commit: "a".repeat(40),
            manifest: manifest(),
            lock: upstream_lock,
        };
        let comparison = compare_fork(&manifest(), &local_lock, &upstream).expect("compare");
        let content = MemoryContent::default();
        let documents = comparison.documents(&content);
        let selection = ForkSelection::new().with_artifact("upstream");
        let error = apply_selection(&documents, &comparison.upstream.lock, &selection)
            .expect_err("collision");
        assert_eq!(error.code(), "selection_conflict");
        assert!(error.to_string().contains("mods/shared.jar"));
    }

    #[test]
    fn a_selected_embedded_payload_must_be_content_addressed() {
        // an upstream lock is untrusted: without this gate the merge would write
        // the payload over whatever repository path it names, `pack.toml` included
        let bytes = b"not a pack";
        let upstream_lock = lock(vec![embedded(
            "embedded",
            "mods/custom.jar",
            "pack.toml",
            bytes,
        )]);
        let upstream = UpstreamSnapshot {
            repository: "https://example.org/upstream".into(),
            branch: None,
            commit: "a".repeat(40),
            manifest: manifest(),
            lock: upstream_lock,
        };
        let comparison = compare_fork(&manifest(), &lock(Vec::new()), &upstream).expect("compare");
        let content = MemoryContent::default().with("pack.toml", bytes);
        let documents = comparison.documents(&content);
        let selection = ForkSelection::new().with_artifact("embedded");
        let error = apply_selection(&documents, &comparison.upstream.lock, &selection)
            .expect_err("a non content-addressed path must be refused");
        assert_eq!(error.code(), "config");
        assert!(error.to_string().contains("content-addressed"), "{error}");
    }

    #[test]
    fn copied_payload_is_verified_against_the_upstream_lock() {
        let bytes = b"real bytes";
        let path = format!("files/sha256/{}", sha256(bytes));
        let mut upstream_lock = lock(vec![embedded("embedded", "mods/custom.jar", &path, bytes)]);
        // break the declared digest without changing the bytes
        upstream_lock.artifacts[0].hashes = ArtifactHashes::from_sha256("0".repeat(64));
        let upstream = UpstreamSnapshot {
            repository: "https://example.org/upstream".into(),
            branch: None,
            commit: "a".repeat(40),
            manifest: manifest(),
            lock: upstream_lock,
        };
        let comparison = compare_fork(&manifest(), &lock(Vec::new()), &upstream).expect("compare");
        let content = MemoryContent::default().with(&path, bytes);
        let documents = comparison.documents(&content);
        let selection = ForkSelection::new().with_artifact("embedded");
        let error = apply_selection(&documents, &comparison.upstream.lock, &selection)
            .expect_err("digest mismatch");
        assert_eq!(error.code(), "provider_mismatch");
    }

    #[tokio::test]
    async fn a_missing_upstream_file_is_a_git_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_path = dir.path().join("empty");
        RepositoryWriter::init(&repo_path, "main").expect("init");
        let source = UpstreamSource::new(repo_path.to_string_lossy().to_string());
        let error = clone_upstream(dir.path().join("cache"), &source)
            .await
            .expect_err("missing files");
        assert_eq!(error.code(), "git");
    }
}
