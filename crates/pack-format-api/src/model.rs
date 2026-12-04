//! The universal target of every importer.
//!
//! External formats differ in what they call things, not in what they mean. The
//! importer keeps the parsed manifest and lock, points at the actual content files,
//! and records where it all came from. Bytes never live in this struct: an archive
//! import materializes into a caller-provided staging directory, a directory import
//! reads in place, and every entry carries the size and SHA-256 a consumer needs to
//! verify before touching an instance.

use std::path::PathBuf;

use pack_core::{ArtifactHashes, ArtifactId, PackLock, PackManifest};

use crate::error::FormatKind;
use crate::input::ImportOrigin;

/// One file on disk, relative to the tree it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackFile {
    /// `/`-separated path relative to its tree root.
    pub path: String,
    /// Exact size in bytes.
    pub size: u64,
    /// Verification hashes. SHA-256 is always present.
    pub hashes: ArtifactHashes,
}

impl PackFile {
    /// Builds a file record from a path, size and SHA-256 digest.
    pub fn new(path: impl Into<String>, size: u64, sha256: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            size,
            hashes: ArtifactHashes::from_sha256(sha256),
        }
    }

    /// The SHA-256 digest, if present.
    pub fn sha256(&self) -> Option<&str> {
        self.hashes.sha256()
    }
}

/// One override layer: a root directory plus the files found under it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideTree {
    /// Absolute directory the files live in.
    pub root: PathBuf,
    /// Files below `root`, sorted by path.
    pub files: Vec<PackFile>,
}

impl OverrideTree {
    /// Empty tree rooted at `root`.
    pub fn empty(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            files: Vec::new(),
        }
    }

    /// True when the layer has no files.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Total size of the layer.
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }
}

/// The three override layers of a pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideTrees {
    /// Applied everywhere.
    pub common: OverrideTree,
    /// Layered on for clients.
    pub client: OverrideTree,
    /// Layered on for servers.
    pub server: OverrideTree,
}

impl OverrideTrees {
    /// Three empty layers, each rooted at `root` plus its conventional name.
    pub fn empty(root: impl AsRef<std::path::Path>) -> Self {
        let root = root.as_ref();
        Self {
            common: OverrideTree::empty(root.join("common")),
            client: OverrideTree::empty(root.join("client")),
            server: OverrideTree::empty(root.join("server")),
        }
    }

    /// All files across the three layers.
    pub fn all_files(&self) -> impl Iterator<Item = &PackFile> {
        self.common
            .files
            .iter()
            .chain(self.client.files.iter())
            .chain(self.server.files.iter())
    }

    /// True when every layer is empty.
    pub fn is_empty(&self) -> bool {
        self.common.is_empty() && self.client.is_empty() && self.server.is_empty()
    }

    /// Total bytes across all layers.
    pub fn total_bytes(&self) -> u64 {
        self.common.total_bytes() + self.client.total_bytes() + self.server.total_bytes()
    }
}

/// A file carried inside the pack and referenced by an artifact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbeddedFile {
    /// Pack-root-relative path, exactly as the lock source declares it.
    pub path: String,
    /// Exact size in bytes.
    pub size: u64,
    /// Verification hashes.
    pub hashes: ArtifactHashes,
    /// Artifact that references this file, when the import knows it.
    pub artifact_id: Option<ArtifactId>,
}

impl EmbeddedFile {
    /// The SHA-256 digest, if present.
    pub fn sha256(&self) -> Option<&str> {
        self.hashes.sha256()
    }
}

/// Where an imported pack came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provenance {
    /// Format that was recognized.
    pub format: FormatKind,
    /// Caller-supplied origin, when there was one.
    pub origin: Option<ImportOrigin>,
}

/// The normalized pack every importer returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedPack {
    /// `pack.toml`, parsed, migrated and validated.
    pub manifest: PackManifest,
    /// `pack.lock.json`, parsed, migrated and validated.
    pub lock: PackLock,
    /// Override content with real files on disk.
    pub overrides: OverrideTrees,
    /// Files carried inside the pack.
    pub embedded: Vec<EmbeddedFile>,
    /// Auxiliary repository files (the `files/` tree) that are not artifacts.
    pub repository_files: Vec<PackFile>,
    /// Non-fatal import notes, safe to show to a user.
    pub warnings: Vec<String>,
    /// Format and origin.
    pub provenance: Provenance,
    /// Root the paths in `overrides`, `embedded` and `repository_files` resolve
    /// against.
    pub content_root: PathBuf,
}

impl NormalizedPack {
    /// Projects the pack into the form exporters consume. Warnings and provenance
    /// stay with the importer; publishing only needs the model and the content.
    pub fn into_resolved(self) -> ResolvedPack {
        ResolvedPack {
            manifest: self.manifest,
            lock: self.lock,
            overrides: self.overrides,
            embedded: self.embedded,
            repository_files: self.repository_files,
            content_root: self.content_root,
        }
    }

    /// Borrowing projection, for callers that still need the warnings.
    pub fn resolved(&self) -> ResolvedPack {
        ResolvedPack {
            manifest: self.manifest.clone(),
            lock: self.lock.clone(),
            overrides: self.overrides.clone(),
            embedded: self.embedded.clone(),
            repository_files: self.repository_files.clone(),
            content_root: self.content_root.clone(),
        }
    }
}

/// A pack with its lock resolved and its files materialized, ready to export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPack {
    /// `pack.toml`.
    pub manifest: PackManifest,
    /// `pack.lock.json`.
    pub lock: PackLock,
    /// Override content.
    pub overrides: OverrideTrees,
    /// Embedded content.
    pub embedded: Vec<EmbeddedFile>,
    /// Auxiliary repository files, paths relative to `content_root`.
    pub repository_files: Vec<PackFile>,
    /// Root that relative paths resolve against.
    pub content_root: PathBuf,
}

impl ResolvedPack {
    /// Total bytes of content that travel with the pack.
    pub fn content_bytes(&self) -> u64 {
        self.overrides.total_bytes()
            + self.embedded.iter().map(|file| file.size).sum::<u64>()
            + self
                .repository_files
                .iter()
                .map(|file| file.size)
                .sum::<u64>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_trees_add_up() {
        let mut trees = OverrideTrees::empty("root");
        trees
            .common
            .files
            .push(PackFile::new("a", 10, "a".repeat(64)));
        trees
            .client
            .files
            .push(PackFile::new("b", 5, "b".repeat(64)));
        trees
            .server
            .files
            .push(PackFile::new("c", 2, "c".repeat(64)));
        assert_eq!(trees.total_bytes(), 17);
        assert_eq!(trees.all_files().count(), 3);
        assert!(!trees.is_empty());
    }

    #[test]
    fn empty_trees_are_rooted_at_the_conventional_paths() {
        let trees = OverrideTrees::empty("pack");
        assert!(trees.is_empty());
        assert_eq!(trees.common.root, PathBuf::from("pack/common"));
        assert_eq!(trees.server.root, PathBuf::from("pack/server"));
    }
}
