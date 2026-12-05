//! Pack and Git-release fixtures shared by import/update scenarios.
//!
//! The locks are real `pack-core` documents and the releases are real local Git
//! repositories read through `repository-git`. Only the artifact bytes live on the
//! HTTP fixture origin.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use credential_store::MemoryStore;
use pack_core::{
    Artifact, ArtifactHashes, ArtifactId, ArtifactKind, ArtifactSource, GameRef, LockStage,
    LockedPack, LockedRuntime, OverrideEntry, OverrideSet, PackLock, PackManifest, Side,
};
use pack_workflow::{GitPackRemote, PackRemote};
use repository_git::{
    CachedRepository, ClonePolicy, CommitId, CommitIdentity, RefSelector, RemoteRef,
    RepositoryCache, RepositoryWriter, TagMode, TagSpec,
};
use semver::Version;

use crate::fixtures::sha256;

/// Minimal `pack.toml` with no declared dependencies.
pub fn manifest(id: &str, version: &str, game: &str) -> PackManifest {
    pack_core::io::parse_manifest(&format!(
        r#"
schema_version = 1
id = "{id}"
name = "E2E Pack"
version = "{version}"
[game]
id = "minecraft"
version = "{game}"
"#
    ))
    .expect("manifest fixture should parse")
    .manifest
}

/// Build a sorted, final lock.
pub fn lock(
    id: &str,
    version: &str,
    game: &str,
    mut artifacts: Vec<Artifact>,
    mut overrides: OverrideSet,
) -> PackLock {
    artifacts.sort_by(|left, right| left.id.cmp(&right.id));
    overrides
        .common
        .sort_by(|left, right| left.path.cmp(&right.path));
    overrides
        .client
        .sort_by(|left, right| left.path.cmp(&right.path));
    overrides
        .server
        .sort_by(|left, right| left.path.cmp(&right.path));
    PackLock {
        schema_version: 1,
        stage: LockStage::Final,
        pack: LockedPack {
            id: pack_core::PackId::new(id).expect("pack id"),
            version: Version::parse(version).expect("pack version"),
        },
        runtime: LockedRuntime {
            game: GameRef::minecraft(game),
            loader: None,
            java: None,
        },
        artifacts,
        overrides,
        release: None,
    }
}

/// A final artifact served from a direct URL.
pub fn direct_artifact(id: &str, target: &str, url: &str, bytes: &[u8]) -> Artifact {
    Artifact {
        id: ArtifactId::new(id).expect("artifact id"),
        kind: ArtifactKind::Mod,
        target: target.to_owned(),
        side: Side::Both,
        required: true,
        size: bytes.len() as u64,
        hashes: ArtifactHashes::from_sha256(sha256(bytes)),
        source: ArtifactSource::Direct {
            url: url.to_owned(),
        },
        metadata: None,
    }
}

/// A common override entry.
pub fn override_entry(path: &str, bytes: &[u8]) -> OverrideEntry {
    OverrideEntry {
        path: path.to_owned(),
        size: bytes.len() as u64,
        hashes: ArtifactHashes::from_sha256(sha256(bytes)),
    }
}

/// Write a native pack directory (`pack.toml`, `pack.lock.json`, common overrides).
pub fn write_native_pack(
    root: &Path,
    manifest: &PackManifest,
    lock: &PackLock,
    overrides: &[(&str, &[u8])],
) {
    std::fs::create_dir_all(root).expect("pack root");
    let manifest_text = pack_core::io::serialize_manifest(manifest).expect("serialize manifest");
    let lock_text = pack_core::io::serialize_lock(lock).expect("serialize lock");
    std::fs::write(root.join("pack.toml"), manifest_text).expect("write pack.toml");
    std::fs::write(root.join("pack.lock.json"), lock_text).expect("write pack.lock.json");
    for (path, bytes) in overrides {
        let target = root.join("overrides").join("common").join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("override dir");
        }
        std::fs::write(target, bytes).expect("write override");
    }
}

/// Deterministic Git identity for fixture commits.
pub fn git_identity() -> CommitIdentity {
    CommitIdentity {
        name: "E2E".to_owned(),
        email: "e2e@example.invalid".to_owned(),
        time_unix: 1_700_000_000,
        offset_minutes: 0,
    }
}

/// Stage one release tree (`pack.toml`, lock and common overrides) in a writer.
pub fn stage_release(
    writer: &RepositoryWriter,
    manifest: &PackManifest,
    lock: &PackLock,
    overrides: &[(&str, &[u8])],
) {
    let manifest_text = pack_core::io::serialize_manifest(manifest).expect("serialize manifest");
    let lock_text = pack_core::io::serialize_lock(lock).expect("serialize lock");
    writer
        .stage_bytes("pack.toml", manifest_text.as_bytes(), false)
        .expect("stage pack.toml");
    writer
        .stage_bytes("pack.lock.json", lock_text.as_bytes(), false)
        .expect("stage pack.lock.json");
    for (path, bytes) in overrides {
        let relative = PathBuf::from("overrides/common").join(path);
        writer
            .stage_bytes(&relative, bytes, false)
            .expect("stage override");
    }
}

/// Commit the staged tree and create a lightweight tag.
pub fn commit_and_tag(writer: &RepositoryWriter, message: &str, tag: &str) -> CommitId {
    let identity = git_identity();
    let commit = writer
        .commit(message, &identity, &identity)
        .expect("commit release");
    writer
        .tag(&TagSpec {
            name: tag.to_owned(),
            target: commit.clone(),
            mode: TagMode::Lightweight,
            force: false,
        })
        .expect("tag release");
    commit
}

/// Clone a working repository into a read cache and wrap it as a pack remote.
pub async fn open_git_remote(work: &Path, cache_root: &Path) -> Arc<dyn PackRemote> {
    let cache = RepositoryCache::new(cache_root);
    let url = file_url(work);
    let remote = RemoteRef::new(url)
        .expect("file remote")
        .with_selector(RefSelector::Default);
    let cloned: CachedRepository = cache
        .ensure_cloned(&remote, &MemoryStore::new(), ClonePolicy::default())
        .await
        .expect("clone fixture repository");
    Arc::new(GitPackRemote::new(cloned))
}

/// Convert a local directory into a `file://` URL that `git2` accepts on Windows too.
pub fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}
