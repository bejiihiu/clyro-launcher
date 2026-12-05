//! Content-addressed object store.
//!
//! Bytes become visible only after the size and digest have been checked. A put
//! streams into a temp file under the destination root, hashes while writing,
//! syncs, and then renames into the shard directory. Until that rename there is
//! no object at the final path, so other operations can never observe a
//! half-written file.
//!
//! Two levels of locking keep concurrent puts honest:
//!
//! - an in-process per-hash async mutex collapses tasks in this launcher;
//! - a lock file under `<objects root>/.locks/cas/` covers other processes.
//!
//! SHA-256 is the default identity. SHA-1 is accepted for legacy Mojang objects
//! and stored under `objects/sha1/`, but it is never treated as the mutable
//! identity of an object.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use launcher_db::{
    ArtifactRecord, ArtifactVerificationRecord, Database, StorageCategory, VerificationStatus,
};
use launcher_utils::{
    ContentHash, FileLock, HashAlgorithm, UtilsError, now_unix, remove_file_retry, sync_parent,
    unique_temp_name, verify_file,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, OwnedMutexGuard};
use uuid::Uuid;

use crate::error::StorageError;
use crate::layout::{object_path, object_relative_path};
use crate::links::{LinkMethod, LinkPolicy};
use crate::roots::{StorageConfig, StorageRoot, choose_destination};

/// Per-hash async locks shared by every CAS handle in one process.
#[derive(Default)]
pub(crate) struct HashLocks {
    map: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl HashLocks {
    /// Wait for exclusive access to one hash.
    ///
    /// The map keeps at most one live mutex per hash. Entries with no waiters
    /// are pruned under the map lock, so a waiter always holds its clone before
    /// the entry can disappear.
    pub(crate) async fn acquire(&self, key: String) -> OwnedMutexGuard<()> {
        let lock = {
            let mut map = self.map.lock().await;
            map.retain(|_, value| Arc::strong_count(value) > 1);
            Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
        };
        lock.lock_owned().await
    }
}

/// Content-addressed store over one storage configuration.
#[derive(Clone)]
pub struct CasStore {
    config: Arc<RwLock<StorageConfig>>,
    database: Database,
    locks: Arc<HashLocks>,
}

impl CasStore {
    /// Build a standalone CAS from a validated config.
    pub fn new(config: StorageConfig, database: Database) -> Result<Self, StorageError> {
        config.validate()?;
        Ok(Self {
            config: Arc::new(RwLock::new(config)),
            database,
            locks: Arc::new(HashLocks::default()),
        })
    }

    pub(crate) fn with_shared_config(
        config: Arc<RwLock<StorageConfig>>,
        database: Database,
        locks: Arc<HashLocks>,
    ) -> Self {
        Self {
            config,
            database,
            locks,
        }
    }

    /// Database handle behind the store.
    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Snapshot of the configured roots.
    pub fn config(&self) -> StorageConfig {
        self.config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Stream `reader` into the object store.
    ///
    /// When `expected` is present the digest and algorithm are checked; when it
    /// is absent the store computes a SHA-256 identity. A mismatch never leaves
    /// a final object behind.
    pub async fn put_reader<R>(
        &self,
        expected: Option<&ContentHash>,
        reader: R,
    ) -> Result<ArtifactRecord, StorageError>
    where
        R: AsyncRead + Unpin + Send,
    {
        let expected = expected.cloned();
        let algorithm = expected
            .as_ref()
            .map_or(HashAlgorithm::Sha256, |hash| hash.algorithm);
        ensure_algorithm(algorithm)?;
        if let Some(hash) = &expected {
            hash.validate().map_err(|error| StorageError::InvalidPath {
                path: hash.to_string(),
                reason: error.to_string(),
            })?;
        }

        if let Some(expected_hash) = &expected
            && let Some(record) = self.find_existing(expected_hash).await?
        {
            return Ok(record);
        }

        let config = self.config();
        ensure_object_roots(&config)?;
        let root = choose_destination(&config, StorageCategory::Objects, None)?.clone();

        let Some(expected_hash) = expected else {
            let temp = stream_to_temp(&root.path, algorithm, reader).await?;
            let hash = temp.hash.clone();
            let _local = self.locks.acquire(hash_key(&hash)).await;
            let _file = acquire_file_lock(&root, &hash).await?;
            return self.put_locked(temp, &hash, &root).await;
        };

        let _local = self.locks.acquire(hash_key(&expected_hash)).await;
        let _file = acquire_file_lock(&root, &expected_hash).await?;
        if let Some(record) = self.find_existing(&expected_hash).await? {
            return Ok(record);
        }

        let temp = stream_to_temp(&root.path, algorithm, reader).await?;
        if temp.hash != expected_hash {
            return Err(StorageError::HashMismatch {
                expected: expected_hash.to_string(),
                actual: temp.hash.to_string(),
            });
        }
        self.put_locked(temp, &expected_hash, &root).await
    }

    /// Put a file from disk.
    pub async fn put_file(
        &self,
        path: impl AsRef<Path>,
        expected: Option<&ContentHash>,
    ) -> Result<ArtifactRecord, StorageError> {
        let path = path.as_ref();
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|error| StorageError::io(path, error))?;
        self.put_reader(expected, file).await
    }

    /// Fetch a registered artifact when its bytes still exist.
    pub async fn get(&self, hash: &ContentHash) -> Result<Option<ArtifactRecord>, StorageError> {
        let record = self
            .database
            .artifacts()
            .get_by_hash(hash.algorithm.as_str(), &hash.hex)
            .await?;
        let Some(record) = record else {
            return Ok(None);
        };
        let path = self.resolve_record(&record)?;
        if path.is_file() {
            Ok(Some(record))
        } else {
            Ok(None)
        }
    }

    /// Whether the store has readable bytes for this hash.
    pub async fn contains(&self, hash: &ContentHash) -> Result<bool, StorageError> {
        match self.path_for(hash).await {
            Ok(_) => Ok(true),
            Err(StorageError::ArtifactNotFound { .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Re-hash the stored file and compare it with `hash`.
    pub async fn verify(&self, hash: &ContentHash) -> Result<bool, StorageError> {
        let path = match self.path_for(hash).await {
            Ok(path) => path,
            Err(StorageError::ArtifactNotFound { .. }) => return Ok(false),
            Err(error) => return Err(error),
        };
        let expected = hash.clone();
        tokio::task::spawn_blocking(move || verify_file(&path, &expected))
            .await
            .map_err(|error| StorageError::Utils(UtilsError::Join(error.to_string())))?
            .map_err(StorageError::from)
    }

    /// Size of the stored file.
    pub async fn size(&self, hash: &ContentHash) -> Result<u64, StorageError> {
        let path = self.path_for(hash).await?;
        match tokio::fs::metadata(&path).await {
            Ok(metadata) => Ok(metadata.len()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Err(StorageError::ArtifactNotFound {
                    hash: hash.to_string(),
                })
            }
            Err(error) => Err(StorageError::io(path, error)),
        }
    }

    /// Absolute path of a stored object.
    pub async fn path_for(&self, hash: &ContentHash) -> Result<PathBuf, StorageError> {
        if let Some(record) = self
            .database
            .artifacts()
            .get_by_hash(hash.algorithm.as_str(), &hash.hex)
            .await?
            && let Ok(path) = self.resolve_record(&record)
            && path.is_file()
        {
            return Ok(path);
        }

        let config = self.config();
        for root in config.ordered_roots(StorageCategory::Objects) {
            let path = object_path(&root.path, hash)?;
            if path.is_file() {
                return Ok(path);
            }
        }
        Err(StorageError::ArtifactNotFound {
            hash: hash.to_string(),
        })
    }

    /// Open a stored object for reading.
    pub async fn open_reader(&self, hash: &ContentHash) -> Result<tokio::fs::File, StorageError> {
        let path = self.path_for(hash).await?;
        tokio::fs::File::open(&path)
            .await
            .map_err(|error| StorageError::io(path, error))
    }

    /// Hard-link, reflink or copy an object into a destination.
    ///
    /// Only immutable CAS bytes can be linked; the caller never gets a writable
    /// path from this API.
    pub async fn link_into(
        &self,
        hash: &ContentHash,
        destination: impl AsRef<Path>,
        policy: LinkPolicy,
    ) -> Result<LinkMethod, StorageError> {
        let source = self.path_for(hash).await?;
        let destination = destination.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || crate::links::link_into(source, destination, policy))
            .await
            .map_err(|error| StorageError::Utils(UtilsError::Join(error.to_string())))?
    }

    /// Verify a stored object once, then place it at every destination.
    ///
    /// This is the batch form of `verify` followed by N × [`CasStore::link_into`].
    /// It costs one database lookup for the object and one blocking hop for the
    /// whole batch, instead of a lookup and a hop per file. An install that
    /// materializes thousands of small assets pays that per-file overhead far
    /// more than the hardlink itself.
    ///
    /// Returns `Ok(None)` when the store has no intact object for `hash`, so the
    /// caller can fetch the bytes. Placement stops at the first failure; files
    /// already linked stay linked, the same as a plain `link_into` loop.
    pub async fn verify_and_link_many<I, P>(
        &self,
        hash: &ContentHash,
        destinations: I,
        policy: LinkPolicy,
    ) -> Result<Option<Vec<LinkMethod>>, StorageError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let destinations: Vec<PathBuf> = destinations
            .into_iter()
            .map(|destination| destination.as_ref().to_path_buf())
            .collect();
        if destinations.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let source = match self.path_for(hash).await {
            Ok(path) => path,
            Err(StorageError::ArtifactNotFound { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let expected = hash.clone();
        tokio::task::spawn_blocking(move || {
            verify_then_link(&source, &expected, &destinations, policy)
        })
        .await
        .map_err(|error| StorageError::Utils(UtilsError::Join(error.to_string())))?
    }

    /// Place an object that [`CasStore::put_file`] or [`CasStore::put_reader`]
    /// just returned, at one or many destinations, in one blocking hop.
    ///
    /// The record already says where the bytes live, so this skips the database
    /// lookup that [`CasStore::link_into`] would repeat. The bytes were verified
    /// by the put, so they are not rehashed here.
    pub async fn link_record_many(
        &self,
        record: &ArtifactRecord,
        destinations: &[PathBuf],
        policy: LinkPolicy,
    ) -> Result<Vec<LinkMethod>, StorageError> {
        if destinations.is_empty() {
            return Ok(Vec::new());
        }
        let source = self.resolve_record(record)?;
        if !source.is_file() {
            return Err(StorageError::ArtifactNotFound {
                hash: format!("{}:{}", record.hash_algorithm, record.hash),
            });
        }
        let destinations = destinations.to_vec();
        tokio::task::spawn_blocking(move || {
            let mut methods = Vec::with_capacity(destinations.len());
            for destination in destinations {
                methods.push(crate::links::link_into(&source, destination, policy)?);
            }
            Ok(methods)
        })
        .await
        .map_err(|error| StorageError::Utils(UtilsError::Join(error.to_string())))?
    }

    async fn put_locked(
        &self,
        temp: TempStream,
        hash: &ContentHash,
        root: &StorageRoot,
    ) -> Result<ArtifactRecord, StorageError> {
        if let Some(record) = self.find_existing(hash).await? {
            return Ok(record);
        }

        let size = temp.size;
        self.check_recorded_size(hash, size).await?;
        self.ensure_root_row(root).await?;

        let relative = relative_to_slash(&object_relative_path(hash)?);
        let final_path = object_path(&root.path, hash)?;
        commit_temp(temp, &final_path).await?;

        match self.register(hash, size, root, &relative).await {
            Ok(record) => Ok(record),
            Err(error) => {
                // no artifact row means nothing references the new file; keeping
                // it would only create an orphan for the GC to find later.
                let _ = remove_file_retry(&final_path);
                Err(error)
            }
        }
    }

    async fn ensure_root_row(&self, root: &StorageRoot) -> Result<(), StorageError> {
        self.database
            .storage_roots()
            .upsert(&root.to_record(now_unix()))
            .await
            .map_err(Into::into)
    }

    async fn check_recorded_size(&self, hash: &ContentHash, size: u64) -> Result<(), StorageError> {
        if let Some(record) = self
            .database
            .artifacts()
            .get_by_hash(hash.algorithm.as_str(), &hash.hex)
            .await?
        {
            let expected = u64::try_from(record.size).unwrap_or(0);
            if expected != size {
                return Err(StorageError::SizeMismatch {
                    expected,
                    actual: size,
                });
            }
        }
        Ok(())
    }

    async fn register(
        &self,
        hash: &ContentHash,
        size: u64,
        root: &StorageRoot,
        relative: &str,
    ) -> Result<ArtifactRecord, StorageError> {
        let now = now_unix();
        let size = i64::try_from(size).map_err(|_| StorageError::Corrupt {
            path: PathBuf::from(relative),
            reason: "object size does not fit in a signed 64-bit integer".to_owned(),
        })?;
        let mut record = ArtifactRecord {
            id: Uuid::new_v4().to_string(),
            hash_algorithm: hash.algorithm.as_str().to_owned(),
            hash: hash.hex.clone(),
            size,
            storage_root_id: Some(root.id.clone()),
            storage_path: relative.to_owned(),
            verification_status: VerificationStatus::Verified,
            verified_at: Some(now),
            created_at: now,
            last_accessed_at: None,
        };
        record.id = self.database.artifacts().upsert(&record).await?;

        let verification = ArtifactVerificationRecord {
            id: Uuid::new_v4().to_string(),
            artifact_id: record.id.clone(),
            algorithm: hash.algorithm.as_str().to_owned(),
            expected_hash: hash.hex.clone(),
            actual_hash: Some(hash.hex.clone()),
            size_ok: true,
            status: VerificationStatus::Verified,
            checked_at: now,
            error: None,
        };
        if let Err(error) = self
            .database
            .artifact_verifications()
            .record(&verification)
            .await
        {
            // the object and its artifact row are already valid; losing the
            // history row should not make the caller throw the bytes away.
            tracing::warn!(artifact = %record.id, %error, "could not record artifact verification history");
        }
        Ok(record)
    }

    async fn find_existing(
        &self,
        hash: &ContentHash,
    ) -> Result<Option<ArtifactRecord>, StorageError> {
        if let Some(record) = self
            .database
            .artifacts()
            .get_by_hash(hash.algorithm.as_str(), &hash.hex)
            .await?
            && let Ok(path) = self.resolve_record(&record)
            && path.is_file()
            && self.verify_path(&path, hash).await?
        {
            let now = now_unix();
            let _ = self
                .database
                .artifacts()
                .set_verification(&record.id, VerificationStatus::Verified, now)
                .await;
            let mut record = record;
            record.verification_status = VerificationStatus::Verified;
            record.verified_at = Some(now);
            return Ok(Some(record));
        }

        let config = self.config();
        for root in config.ordered_roots(StorageCategory::Objects) {
            let path = object_path(&root.path, hash)?;
            if !path.is_file() {
                continue;
            }
            if !self.verify_path(&path, hash).await? {
                tracing::warn!(root = %root.id, hash = %hash, "ignoring a corrupt object while deduplicating");
                continue;
            }
            let relative = relative_to_slash(&object_relative_path(hash)?);
            let now = now_unix();
            let size = tokio::fs::metadata(&path)
                .await
                .map_err(|error| StorageError::io(&path, error))?
                .len();
            let record = ArtifactRecord {
                id: Uuid::new_v4().to_string(),
                hash_algorithm: hash.algorithm.as_str().to_owned(),
                hash: hash.hex.clone(),
                size: i64::try_from(size).unwrap_or(i64::MAX),
                storage_root_id: Some(root.id.clone()),
                storage_path: relative,
                verification_status: VerificationStatus::Verified,
                verified_at: Some(now),
                created_at: now,
                last_accessed_at: None,
            };
            self.ensure_root_row(root).await?;
            let stored = self.database.artifacts().upsert(&record).await?;
            return Ok(Some(ArtifactRecord {
                id: stored,
                ..record
            }));
        }
        Ok(None)
    }

    async fn verify_path(&self, path: &Path, hash: &ContentHash) -> Result<bool, StorageError> {
        let path = path.to_path_buf();
        let expected = hash.clone();
        tokio::task::spawn_blocking(move || verify_file(&path, &expected))
            .await
            .map_err(|error| StorageError::Utils(UtilsError::Join(error.to_string())))?
            .map_err(StorageError::from)
    }

    fn resolve_record(&self, record: &ArtifactRecord) -> Result<PathBuf, StorageError> {
        let Some(root_id) = &record.storage_root_id else {
            let path = PathBuf::from(&record.storage_path);
            if path.is_absolute() {
                return Ok(path);
            }
            return Err(StorageError::InvalidPath {
                path: record.storage_path.clone(),
                reason: "unrooted artifact path is not absolute".to_owned(),
            });
        };

        let config = self.config();
        let root = config
            .root_by_id(root_id)
            .ok_or_else(|| StorageError::RootNotFound {
                root: root_id.clone(),
            })?;
        launcher_utils::safe_join(&root.path, Path::new(&record.storage_path)).map_err(|error| {
            StorageError::InvalidPath {
                path: record.storage_path.clone(),
                reason: error.to_string(),
            }
        })
    }
}

/// Verify one stored object, then link it into every destination. Runs on the
/// blocking pool so the rehash and the hardlinks never touch an async worker.
fn verify_then_link(
    source: &Path,
    hash: &ContentHash,
    destinations: &[PathBuf],
    policy: LinkPolicy,
) -> Result<Option<Vec<LinkMethod>>, StorageError> {
    if !verify_file(source, hash).map_err(StorageError::from)? {
        return Ok(None);
    }
    let mut methods = Vec::with_capacity(destinations.len());
    for destination in destinations {
        methods.push(crate::links::link_into(source, destination, policy)?);
    }
    Ok(Some(methods))
}

fn ensure_algorithm(algorithm: HashAlgorithm) -> Result<(), StorageError> {
    match algorithm {
        HashAlgorithm::Sha1 | HashAlgorithm::Sha256 => Ok(()),
        other => Err(StorageError::UnsupportedHashAlgorithm {
            algorithm: other.as_str().to_owned(),
        }),
    }
}

fn ensure_object_roots(config: &StorageConfig) -> Result<(), StorageError> {
    for root in config.ordered_roots(StorageCategory::Objects) {
        std::fs::create_dir_all(&root.path).map_err(|error| StorageError::io(&root.path, error))?;
    }
    Ok(())
}

fn hash_key(hash: &ContentHash) -> String {
    format!("{}:{}", hash.algorithm, hash.hex)
}

fn relative_to_slash(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<String>>()
        .join("/")
}

async fn acquire_file_lock(
    root: &StorageRoot,
    hash: &ContentHash,
) -> Result<FileLock, StorageError> {
    let path = root
        .path
        .join(".locks")
        .join("cas")
        .join(format!("{}-{}.lock", hash.algorithm, hash.hex));
    FileLock::acquire_exclusive_async(&path)
        .await
        .map_err(StorageError::from)
}

enum Hasher {
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
}

impl Hasher {
    fn new(algorithm: HashAlgorithm) -> Result<Self, StorageError> {
        match algorithm {
            HashAlgorithm::Sha1 => Ok(Self::Sha1(<sha1::Sha1 as sha1::Digest>::new())),
            HashAlgorithm::Sha256 => Ok(Self::Sha256(<sha2::Sha256 as sha2::Digest>::new())),
            other => Err(StorageError::UnsupportedHashAlgorithm {
                algorithm: other.as_str().to_owned(),
            }),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha1(hasher) => sha1::Digest::update(hasher, bytes),
            Self::Sha256(hasher) => sha2::Digest::update(hasher, bytes),
        }
    }

    fn finish(self) -> String {
        match self {
            Self::Sha1(hasher) => hex::encode(sha1::Digest::finalize(hasher)),
            Self::Sha256(hasher) => hex::encode(sha2::Digest::finalize(hasher)),
        }
    }
}

struct TempStream {
    path: PathBuf,
    hash: ContentHash,
    size: u64,
    guard: TempGuard,
}

impl TempStream {
    fn disarm(mut self) -> PathBuf {
        self.guard.disarm();
        self.path
    }
}

struct TempGuard {
    path: Option<PathBuf>,
}

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn stream_to_temp<R>(
    root: &Path,
    algorithm: HashAlgorithm,
    mut reader: R,
) -> Result<TempStream, StorageError>
where
    R: AsyncRead + Unpin + Send,
{
    let temp_dir = root.join(".tmp");
    std::fs::create_dir_all(&temp_dir).map_err(|error| StorageError::io(&temp_dir, error))?;
    let path = temp_dir.join(unique_temp_name("cas"));
    let guard = TempGuard::new(path.clone());

    let mut file = tokio::fs::File::create(&path)
        .await
        .map_err(|error| StorageError::io(&path, error))?;
    let mut hasher = Hasher::new(algorithm)?;
    let mut size = 0u64;
    let mut buffer = vec![0u8; 64 * 1024];

    loop {
        let read = reader
            .read(&mut buffer)
            .await
            .map_err(|error| StorageError::io("<input stream>", error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read])
            .await
            .map_err(|error| StorageError::io(&path, error))?;
        size = size.saturating_add(read as u64);
    }

    file.flush()
        .await
        .map_err(|error| StorageError::io(&path, error))?;
    file.sync_all()
        .await
        .map_err(|error| StorageError::io(&path, error))?;
    drop(file);

    let hash =
        ContentHash::new(algorithm, hasher.finish()).map_err(|error| StorageError::Corrupt {
            path: path.clone(),
            reason: format!("computed digest failed validation: {error}"),
        })?;
    Ok(TempStream {
        path,
        hash,
        size,
        guard,
    })
}

async fn commit_temp(temp: TempStream, final_path: &Path) -> Result<(), StorageError> {
    let temp_path = temp.disarm();
    if let Some(parent) = final_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| StorageError::io(parent, error))?;
    }

    if let Err(error) = tokio::fs::rename(&temp_path, final_path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(StorageError::io(final_path, error));
    }
    if let Err(error) = sync_parent(final_path) {
        // the rename landed but the directory entry is not durable; drop the
        // file rather than leaving an unregistered object behind.
        let _ = remove_file_retry(final_path);
        return Err(StorageError::from(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: &[u8] = b"the quick brown fox";

    fn sha256(bytes: &[u8]) -> ContentHash {
        let digest = <sha2::Sha256 as sha2::Digest>::digest(bytes);
        ContentHash::new(HashAlgorithm::Sha256, hex::encode(digest)).expect("hash")
    }

    fn sha1(bytes: &[u8]) -> ContentHash {
        let digest = <sha1::Sha1 as sha1::Digest>::digest(bytes);
        ContentHash::new(HashAlgorithm::Sha1, hex::encode(digest)).expect("hash")
    }

    fn object_config(dir: &Path) -> StorageConfig {
        let root = StorageRoot::new(
            "objects",
            "Objects",
            dir.join("objects"),
            StorageCategory::Objects,
            0,
        )
        .expect("root");
        StorageConfig::new(vec![root]).expect("config")
    }

    async fn store(dir: &Path) -> CasStore {
        CasStore::new(object_config(dir), Database::open_in_memory().expect("db")).expect("cas")
    }

    fn count_files(root: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir(root) else {
            return 0;
        };
        let mut total = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                total += count_files(&path);
            } else if path.is_file() {
                total += 1;
            }
        }
        total
    }

    #[tokio::test]
    async fn put_get_verify_and_size_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = store(dir.path()).await;
        let hash = sha256(DATA);

        let record = cas.put_reader(Some(&hash), DATA).await.expect("put");
        assert_eq!(record.hash, hash.hex);
        assert_eq!(record.size, DATA.len() as i64);
        assert_eq!(record.verification_status, VerificationStatus::Verified);

        let fetched = cas.get(&hash).await.expect("get").expect("record");
        assert_eq!(fetched.id, record.id);
        assert!(cas.contains(&hash).await.expect("contains"));
        assert!(cas.verify(&hash).await.expect("verify"));
        assert_eq!(cas.size(&hash).await.expect("size"), DATA.len() as u64);

        let mut reader = cas.open_reader(&hash).await.expect("open");
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.expect("read");
        assert_eq!(bytes, DATA);
    }

    #[tokio::test]
    async fn hash_mismatch_leaves_no_object_or_temp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = store(dir.path()).await;
        let expected = sha256(b"different bytes");

        let error = cas
            .put_reader(Some(&expected), DATA)
            .await
            .expect_err("mismatch");
        assert!(matches!(error, StorageError::HashMismatch { .. }));

        let shard = dir
            .path()
            .join("objects")
            .join("sha256")
            .join(&expected.hex[..2]);
        assert!(!shard.join(&expected.hex[2..]).exists());
        assert_eq!(count_files(&dir.path().join("objects").join(".tmp")), 0);
    }

    #[tokio::test]
    async fn concurrent_puts_collapse_to_one_object() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = Arc::new(store(dir.path()).await);
        let hash = sha256(DATA);

        let first = {
            let cas = Arc::clone(&cas);
            let hash = hash.clone();
            tokio::spawn(async move { cas.put_reader(Some(&hash), DATA).await })
        };
        let second = {
            let cas = Arc::clone(&cas);
            let hash = hash.clone();
            tokio::spawn(async move { cas.put_reader(Some(&hash), DATA).await })
        };

        let first = first.await.expect("join").expect("put");
        let second = second.await.expect("join").expect("put");
        assert_eq!(first.id, second.id);
        assert_eq!(cas.database().artifacts().count().await.expect("count"), 1);
        assert_eq!(count_files(&dir.path().join("objects").join("sha256")), 1);
    }

    #[tokio::test]
    async fn same_bytes_dedupe_across_roots_and_write_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = StorageRoot::new(
            "first",
            "First",
            dir.path().join("objects-a"),
            StorageCategory::Objects,
            0,
        )
        .expect("root");
        let second = StorageRoot::new(
            "second",
            "Second",
            dir.path().join("objects-b"),
            StorageCategory::Objects,
            1,
        )
        .expect("root");
        let config = StorageConfig::new(vec![first, second]).expect("config");
        let cas = CasStore::new(config, Database::open_in_memory().expect("db")).expect("cas");
        let hash = sha256(DATA);

        let relative = object_relative_path(&hash).expect("relative");
        let existing = dir.path().join("objects-b").join(&relative);
        std::fs::create_dir_all(existing.parent().expect("parent")).expect("mkdir");
        std::fs::write(&existing, DATA).expect("write existing");

        let record = cas.put_reader(Some(&hash), DATA).await.expect("put");
        assert_eq!(record.storage_root_id.as_deref(), Some("second"));
        assert!(!dir.path().join("objects-a").join(&relative).exists());
        assert_eq!(cas.path_for(&hash).await.expect("path"), existing);
    }

    #[tokio::test]
    async fn same_hash_twice_is_one_artifact_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = store(dir.path()).await;
        let hash = sha256(DATA);

        let first = cas.put_reader(Some(&hash), DATA).await.expect("put");
        let second = cas.put_reader(Some(&hash), DATA).await.expect("put");
        assert_eq!(first.id, second.id);
    }

    #[tokio::test]
    async fn legacy_sha1_objects_live_under_sha1() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = store(dir.path()).await;
        let hash = sha1(DATA);

        let record = cas.put_reader(Some(&hash), DATA).await.expect("put");
        assert_eq!(record.hash_algorithm, "sha1");
        let path = cas.path_for(&hash).await.expect("path");
        assert!(path.starts_with(dir.path().join("objects").join("sha1")));
        assert!(cas.verify(&hash).await.expect("verify"));
    }

    #[tokio::test]
    async fn unsupported_algorithms_are_rejected_before_reading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = store(dir.path()).await;
        let hash = ContentHash::new(
            HashAlgorithm::Sha512,
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
             2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
        )
        .expect("hash");

        let error = cas
            .put_reader(Some(&hash), DATA)
            .await
            .expect_err("unsupported");
        assert!(matches!(
            error,
            StorageError::UnsupportedHashAlgorithm { .. }
        ));
    }

    #[tokio::test]
    async fn path_and_verification_survive_a_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_root = dir.path().join("data");
        let config = object_config(&data_root);
        let db_path = dir.path().join("launcher.db");
        let hash = sha256(DATA);

        {
            let cas =
                CasStore::new(config.clone(), Database::open(&db_path).expect("db")).expect("cas");
            cas.put_reader(Some(&hash), DATA).await.expect("put");
        }

        let cas = CasStore::new(config, Database::open(&db_path).expect("db")).expect("cas");
        let record = cas.get(&hash).await.expect("get").expect("record");
        assert_eq!(record.size, DATA.len() as i64);
        assert!(cas.verify(&hash).await.expect("verify"));
    }

    #[tokio::test]
    async fn put_file_streams_an_existing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = store(dir.path()).await;
        let source = dir.path().join("source.bin");
        std::fs::write(&source, DATA).expect("write");
        let hash = sha256(DATA);

        let record = cas.put_file(&source, Some(&hash)).await.expect("put file");
        assert_eq!(record.size, DATA.len() as i64);
        let mut reader = cas.open_reader(&hash).await.expect("open");
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.expect("read");
        assert_eq!(bytes, DATA);
    }

    #[tokio::test]
    async fn missing_objects_are_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = store(dir.path()).await;
        let hash = sha256(DATA);

        assert!(!cas.contains(&hash).await.expect("contains"));
        assert!(matches!(
            cas.path_for(&hash).await.expect_err("missing"),
            StorageError::ArtifactNotFound { .. }
        ));
        assert!(cas.get(&hash).await.expect("get").is_none());
    }

    #[tokio::test]
    async fn verify_and_link_many_places_one_object_at_every_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = store(dir.path()).await;
        let hash = sha256(DATA);
        cas.put_reader(Some(&hash), DATA).await.expect("put");

        let first = dir.path().join("materialized/a.bin");
        let second = dir.path().join("materialized/nested/b.bin");
        let methods = cas
            .verify_and_link_many(
                &hash,
                [first.as_path(), second.as_path()],
                LinkPolicy::HardLink,
            )
            .await
            .expect("batch")
            .expect("object is present");
        assert_eq!(methods, vec![LinkMethod::HardLink; 2]);
        assert_eq!(std::fs::read(&first).expect("read first"), DATA);
        assert_eq!(std::fs::read(&second).expect("read second"), DATA);
    }

    #[tokio::test]
    async fn verify_and_link_many_reports_a_missing_or_corrupt_object() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = store(dir.path()).await;
        let hash = sha256(DATA);
        let destination = dir.path().join("materialized.bin");

        let missing = cas
            .verify_and_link_many(&hash, [destination.as_path()], LinkPolicy::Auto)
            .await
            .expect("batch");
        assert!(missing.is_none());
        assert!(!destination.exists());

        cas.put_reader(Some(&hash), DATA).await.expect("put");
        let stored = cas.path_for(&hash).await.expect("path");
        std::fs::write(&stored, b"corrupted bytes!!").expect("corrupt object");
        let corrupt = cas
            .verify_and_link_many(&hash, [destination.as_path()], LinkPolicy::Auto)
            .await
            .expect("batch");
        assert!(corrupt.is_none());
        assert!(!destination.exists());
    }

    #[tokio::test]
    async fn link_record_many_uses_the_record_without_a_lookup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = store(dir.path()).await;
        let hash = sha256(DATA);
        let record = cas.put_reader(Some(&hash), DATA).await.expect("put");

        let first = dir.path().join("placed/a.bin");
        let second = dir.path().join("placed/b.bin");
        let methods = cas
            .link_record_many(
                &record,
                &[first.clone(), second.clone()],
                LinkPolicy::HardLink,
            )
            .await
            .expect("place");
        assert_eq!(methods, vec![LinkMethod::HardLink; 2]);
        assert_eq!(std::fs::read(&first).expect("read first"), DATA);
        assert_eq!(std::fs::read(&second).expect("read second"), DATA);

        // a record whose bytes vanished is a typed not-found, not a silent copy
        let stored = cas.path_for(&hash).await.expect("path");
        std::fs::remove_file(stored).expect("remove object");
        let error = cas
            .link_record_many(&record, &[first], LinkPolicy::HardLink)
            .await
            .expect_err("missing bytes");
        assert!(matches!(error, StorageError::ArtifactNotFound { .. }));
    }
}
