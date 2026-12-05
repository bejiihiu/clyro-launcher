//! The backup archive format: a deterministic ZIP with `backup.json` in it.
//!
//! Members keep their instance-relative paths, so extracting a `Full` backup is
//! just extracting into a fresh instance directory. `backup.json` is written
//! last, after every payload hash is known, and it is never extracted as a
//! payload file.
//!
//! Writes stream through a temp file in the destination directory. A crash
//! leaves only the temp name, never a half-written archive under the real name.
//! Reads validate every member before using it: path traversal, absolute paths,
//! duplicate or case-colliding names, symlinks, encryption and special file
//! modes are all rejected.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use launcher_core::{GameChannel, InstanceManifest, LoaderId, RuntimeStrategy};
use launcher_utils::archive::{ArchiveGuard, ArchiveLimits};
use launcher_utils::paths::{normalize_relative, safe_join, validate_relative_path};
use launcher_utils::{ContentHash, HashAlgorithm, parse_timestamp};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tracing::debug;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::error::{BackupError, Result};
use crate::scope::{BackupScope, ScopeSelection, SelectedFile};

/// Member holding the archive manifest.
pub const BACKUP_MANIFEST_FILE: &str = "backup.json";

/// Schema version this build writes.
pub const BACKUP_SCHEMA_VERSION: u32 = 1;

/// Largest accepted `backup.json`, in bytes.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;

const COPY_BUFFER: usize = 64 * 1024;

/// Progress phases reported to a [`BackupObserver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupPhase {
    /// Walking the instance and applying the scope.
    Collecting,
    /// Writing archive members.
    Writing,
    /// Reading and hashing archive members.
    Verifying,
    /// Writing extracted members into a staging directory.
    Extracting,
    /// Importing a game directory or archive.
    Importing,
}

/// A progress snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupProgress {
    /// Current phase.
    pub phase: BackupPhase,
    /// Bytes completed in this phase.
    pub done: u64,
    /// Total bytes expected in this phase, or zero when unknown.
    pub total: u64,
    /// Member currently being processed.
    pub current: String,
}

/// Receives progress and cancellation requests.
///
/// Implementations must be cheap; they are called between copy chunks.
pub trait BackupObserver: Send + Sync {
    /// Called as bytes move.
    fn on_progress(&self, _progress: &BackupProgress) {}

    /// Return `true` to abort at the next safe point.
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Observer that does nothing.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopObserver;

impl BackupObserver for NoopObserver {}

/// How the backup captured the instance runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRuntime {
    /// Managed, system or custom selection.
    pub strategy: RuntimeStrategy,
    /// Java major version.
    pub java_major: u16,
}

/// One payload member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveFile {
    /// Instance-relative path with `/` separators.
    pub path: String,
    /// Uncompressed size.
    pub size: u64,
    /// Lowercase SHA-256.
    pub sha256: String,
}

impl ArchiveFile {
    /// Validate the path and digest.
    pub fn validate(&self) -> Result<()> {
        validate_relative_path(Path::new(&self.path)).map_err(|error| {
            BackupError::UnsafeEntry {
                entry: self.path.clone(),
                reason: error.to_string(),
            }
        })?;
        if self.path.eq_ignore_ascii_case(BACKUP_MANIFEST_FILE) {
            return Err(BackupError::ReservedEntry {
                path: self.path.clone(),
            });
        }
        ContentHash::new(HashAlgorithm::Sha256, &self.sha256).map_err(|error| {
            BackupError::invalid_archive(format!(
                "entry `{}` has an invalid sha256: {error}",
                self.path
            ))
        })?;
        Ok(())
    }
}

/// The document stored as `backup.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupManifest {
    /// Schema version, always [`BACKUP_SCHEMA_VERSION`] for new archives.
    pub schema_version: u32,
    /// Opaque archive id (also the file name stem).
    pub archive_id: String,
    /// Source instance id.
    pub instance_id: String,
    /// Source instance display name.
    pub instance_name: String,
    /// RFC 3339 creation time.
    pub created_at: String,
    /// Version of the launcher that wrote the archive.
    pub launcher_version: String,
    /// Minecraft version.
    pub game_version: String,
    /// Minecraft release channel.
    pub game_channel: GameChannel,
    /// Loader id (`vanilla`, `fabric`, ...).
    pub loader_id: String,
    /// Loader version, when the loader has one.
    pub loader_version: Option<String>,
    /// Capture scope.
    pub scope: BackupScope,
    /// Runtime information (no absolute Java path; that is host-local).
    pub runtime: BackupRuntime,
    /// Payload members, sorted by path.
    pub files: Vec<ArchiveFile>,
    /// Sum of `files[].size`.
    pub total_bytes: u64,
}

impl BackupManifest {
    /// Build the manifest for a write.
    pub fn new(
        archive_id: String,
        instance: &InstanceManifest,
        scope: BackupScope,
        created_at: String,
        launcher_version: String,
        files: Vec<ArchiveFile>,
    ) -> Self {
        let total_bytes = files.iter().map(|file| file.size).sum();
        Self {
            schema_version: BACKUP_SCHEMA_VERSION,
            archive_id,
            instance_id: instance.id.as_str().to_owned(),
            instance_name: instance.name.clone(),
            created_at,
            launcher_version,
            game_version: instance.game.version.clone(),
            game_channel: instance.game.channel,
            loader_id: instance.loader.id.as_str().to_owned(),
            loader_version: instance.loader.version.clone(),
            scope,
            runtime: BackupRuntime {
                strategy: instance.runtime.strategy,
                java_major: instance.runtime.java_major,
            },
            files,
            total_bytes,
        }
    }

    /// Serialize to pretty JSON with a trailing newline.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    /// Validate every invariant a reader relies on.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != BACKUP_SCHEMA_VERSION {
            return Err(BackupError::UnsupportedSchema {
                found: self.schema_version,
                supported: BACKUP_SCHEMA_VERSION,
            });
        }
        if self.archive_id.trim().is_empty() {
            return Err(BackupError::invalid_archive("archive id is empty"));
        }
        if self.instance_id.trim().is_empty() {
            return Err(BackupError::invalid_archive("instance id is empty"));
        }
        if self.instance_name.trim().is_empty() {
            return Err(BackupError::invalid_archive("instance name is empty"));
        }
        if self.launcher_version.trim().is_empty() {
            return Err(BackupError::invalid_archive("launcher version is empty"));
        }
        parse_timestamp(&self.created_at).map_err(|error| {
            BackupError::invalid_archive(format!("createdAt is not RFC 3339: {error}"))
        })?;
        if self.game_version.trim().is_empty() {
            return Err(BackupError::invalid_archive("game version is empty"));
        }
        LoaderId::parse(&self.loader_id).map_err(|error| {
            BackupError::invalid_archive(format!("loader id `{}`: {error}", self.loader_id))
        })?;
        if self.runtime.java_major == 0 || self.runtime.java_major > 255 {
            return Err(BackupError::invalid_archive("java major is out of range"));
        }

        let mut tracker = launcher_utils::archive::PathTracker::new();
        let mut total = 0u64;
        let mut previous: Option<&str> = None;
        for file in &self.files {
            file.validate()?;
            if let Some(previous) = previous
                && previous > file.path.as_str()
            {
                return Err(BackupError::invalid_archive(
                    "manifest files are not sorted by path",
                ));
            }
            previous = Some(&file.path);
            tracker.insert(Path::new(&file.path)).map_err(|error| {
                BackupError::invalid_archive(format!(
                    "manifest path `{}` is not unique: {error}",
                    file.path
                ))
            })?;
            total = total.saturating_add(file.size);
        }
        if total != self.total_bytes {
            return Err(BackupError::invalid_archive(format!(
                "totalBytes is {total}, the file list sums to {}",
                self.total_bytes
            )));
        }
        Ok(())
    }
}

/// Everything needed to write one backup archive.
pub struct ArchiveCreateRequest<'a> {
    /// Final archive path.
    pub destination: &'a Path,
    /// Instance root the selection came from.
    pub instance_root: &'a Path,
    /// Instance manifest.
    pub instance: &'a InstanceManifest,
    /// Archive id, used in the manifest and the file name by the manager.
    pub archive_id: String,
    /// RFC 3339 creation time.
    pub created_at: String,
    /// Launcher version string.
    pub launcher_version: String,
    /// Capture scope.
    pub scope: BackupScope,
    /// Files selected by [`crate::scope::select_files`].
    pub selection: &'a ScopeSelection,
    /// Replace an existing destination instead of refusing.
    pub overwrite: bool,
}

/// Write a backup archive atomically and return its validated manifest.
pub fn create_archive(
    request: ArchiveCreateRequest<'_>,
    observer: &dyn BackupObserver,
) -> Result<BackupManifest> {
    request.instance.validate()?;
    if !request.instance_root.is_dir() {
        return Err(BackupError::invalid_archive(format!(
            "instance root {} is not a directory",
            request.instance_root.display()
        )));
    }

    let mut builder = ZipBuilder::new(
        request.destination,
        request.overwrite,
        request.selection.total_bytes,
    )?;
    let mut files = Vec::with_capacity(request.selection.files.len());
    for file in &request.selection.files {
        if file.relative.eq_ignore_ascii_case(BACKUP_MANIFEST_FILE) {
            return Err(BackupError::ReservedEntry {
                path: file.relative.clone(),
            });
        }
        check_cancel(observer)?;
        files.push(builder.add_file(file, observer, BackupPhase::Writing)?);
    }

    let manifest = BackupManifest::new(
        request.archive_id,
        request.instance,
        request.scope,
        request.created_at,
        request.launcher_version,
        files,
    );
    manifest.validate()?;
    builder.add_bytes(BACKUP_MANIFEST_FILE, &manifest.to_bytes()?)?;
    builder.finish()?;

    debug!(
        archive = %request.destination.display(),
        files = manifest.files.len(),
        bytes = manifest.total_bytes,
        "wrote backup archive"
    );
    Ok(manifest)
}

/// Atomic ZIP member writer used by backups and instance exports.
pub(crate) struct ZipBuilder {
    writer: Option<ZipWriter<NamedTempFile>>,
    destination: PathBuf,
    overwrite: bool,
    written: Vec<ArchiveFile>,
    done: u64,
    total: u64,
}

impl ZipBuilder {
    pub(crate) fn new(destination: &Path, overwrite: bool, total: u64) -> Result<Self> {
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|error| BackupError::io(parent, error))?;
        if !overwrite && destination.exists() {
            return Err(BackupError::TargetExists {
                path: destination.to_path_buf(),
            });
        }
        let temp = tempfile::Builder::new()
            .prefix(".clyro-backup-")
            .tempfile_in(parent)
            .map_err(|error| BackupError::io(parent, error))?;
        Ok(Self {
            writer: Some(ZipWriter::new(temp)),
            destination: destination.to_path_buf(),
            overwrite,
            written: Vec::new(),
            done: 0,
            total,
        })
    }

    pub(crate) fn add_file(
        &mut self,
        file: &SelectedFile,
        observer: &dyn BackupObserver,
        phase: BackupPhase,
    ) -> Result<ArchiveFile> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| BackupError::invalid_archive("zip writer is already finished"))?;
        writer
            .start_file(file.relative.as_str(), file_options())
            .map_err(BackupError::Zip)?;
        let mut source =
            File::open(&file.absolute).map_err(|error| BackupError::io(&file.absolute, error))?;
        let (bytes, sha256) = copy_hashing(
            &mut source,
            writer,
            observer,
            phase,
            self.done,
            self.total,
            &file.relative,
        )?;
        if bytes != file.size {
            return Err(BackupError::SourceChanged {
                path: file.relative.clone(),
            });
        }
        self.done = self.done.saturating_add(bytes);
        let record = ArchiveFile {
            path: file.relative.clone(),
            size: bytes,
            sha256,
        };
        self.written.push(record.clone());
        Ok(record)
    }

    pub(crate) fn add_bytes(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| BackupError::invalid_archive("zip writer is already finished"))?;
        writer
            .start_file(name, file_options())
            .map_err(BackupError::Zip)?;
        writer
            .write_all(bytes)
            .map_err(|error| BackupError::io(PathBuf::from(name), error))?;
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<Vec<ArchiveFile>> {
        let writer = self
            .writer
            .take()
            .ok_or_else(|| BackupError::invalid_archive("zip writer is already finished"))?;
        let temp = writer.finish().map_err(BackupError::Zip)?;
        temp.as_file()
            .sync_all()
            .map_err(|error| BackupError::io(&self.destination, error))?;

        let persisted = if self.overwrite {
            temp.persist(&self.destination)
        } else {
            temp.persist_noclobber(&self.destination)
        };
        persisted.map_err(|error| BackupError::Io {
            path: self.destination.clone(),
            source: error.error,
        })?;
        launcher_utils::sync_parent(&self.destination)?;
        Ok(self.written)
    }
}

fn file_options() -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(6))
        .unix_permissions(0o644)
        .last_modified_time(DateTime::default())
}

fn check_cancel(observer: &dyn BackupObserver) -> Result<()> {
    if observer.is_cancelled() {
        Err(BackupError::Cancelled)
    } else {
        Ok(())
    }
}

fn progress(
    observer: &dyn BackupObserver,
    phase: BackupPhase,
    done: u64,
    total: u64,
    current: &str,
) {
    observer.on_progress(&BackupProgress {
        phase,
        done,
        total,
        current: current.to_owned(),
    });
}

/// Stream a reader into a writer while hashing it.
pub(crate) fn copy_hashing(
    reader: &mut impl Read,
    writer: &mut impl Write,
    observer: &dyn BackupObserver,
    phase: BackupPhase,
    done_base: u64,
    total: u64,
    label: &str,
) -> Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; COPY_BUFFER];
    let mut bytes = 0u64;
    loop {
        check_cancel(observer)?;
        let read = reader
            .read(&mut buffer)
            .map_err(|error| BackupError::io(PathBuf::from(label), error))?;
        if read == 0 {
            break;
        }
        writer
            .write_all(&buffer[..read])
            .map_err(|error| BackupError::io(PathBuf::from(label), error))?;
        hasher.update(&buffer[..read]);
        bytes = bytes.saturating_add(read as u64);
        progress(
            observer,
            phase,
            done_base.saturating_add(bytes),
            total,
            label,
        );
    }
    Ok((bytes, hex::encode(hasher.finalize())))
}

/// One scanned member, used by verification and extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EntryInfo {
    pub(crate) index: usize,
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) is_dir: bool,
}

/// A single verification problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyProblem {
    /// Member name.
    pub path: String,
    /// What is wrong.
    pub kind: VerifyProblemKind,
    /// Value from the manifest, when one exists.
    pub expected: Option<String>,
    /// Value read from the archive, when one exists.
    pub actual: Option<String>,
}

/// Kind of verification problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyProblemKind {
    /// The manifest lists a file the archive does not contain.
    Missing,
    /// The stored size differs.
    SizeMismatch,
    /// The stored digest differs.
    HashMismatch,
    /// The archive contains a file the manifest does not list.
    Unexpected,
}

/// Result of checking an archive's structural and hash integrity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupVerification {
    /// Parsed manifest.
    pub manifest: BackupManifest,
    /// Number of payload members hashed.
    pub files_checked: u64,
    /// Number of payload bytes read.
    pub bytes_checked: u64,
    /// Problems found; empty means the archive is valid.
    pub problems: Vec<VerifyProblem>,
}

impl BackupVerification {
    /// True when every listed member exists and matches its hash and size.
    pub fn is_valid(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Summary of an extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractReport {
    /// Files written.
    pub files: u64,
    /// Bytes written.
    pub bytes: u64,
    /// Members skipped by the caller's skip predicate.
    pub skipped: Vec<String>,
}

/// Scan every member and reject unsafe names, symlinks, encryption and special files.
pub(crate) fn scan_entries(path: &Path) -> Result<Vec<EntryInfo>> {
    let file = File::open(path).map_err(|error| BackupError::io(path, error))?;
    let archive = ZipArchive::new(BufReader::new(file)).map_err(BackupError::Zip)?;
    let limits = ArchiveLimits {
        max_entries: 2_000_000,
        max_uncompressed: 8 * 1024 * 1024 * 1024 * 1024,
        max_depth: 128,
        max_compression_ratio: 10_000.0,
        max_name_len: 4096,
    };
    let mut guard = ArchiveGuard::new(limits);
    let mut entries = Vec::with_capacity(archive.len());

    for index in 0..archive.len() {
        let entry = archive.by_index_data(index).map_err(BackupError::Zip)?;
        let raw = entry.name().map_err(BackupError::Zip)?.into_owned();
        let stripped = strip_one_separator(&raw);
        let components =
            normalize_relative(Path::new(stripped)).map_err(|error| BackupError::UnsafeEntry {
                entry: raw.clone(),
                reason: error.to_string(),
            })?;
        let name = components.join("/");
        if name.is_empty() {
            return Err(BackupError::invalid_archive("empty archive member name"));
        }
        guard
            .admit(&name, entry.compressed_size(), entry.size())
            .map_err(|error| BackupError::UnsafeEntry {
                entry: name.clone(),
                reason: error.to_string(),
            })?;

        if entry.is_symlink() {
            return Err(BackupError::Symlink { entry: name });
        }
        if entry.encrypted() {
            return Err(BackupError::Encrypted { entry: name });
        }
        let method = entry.compression();
        if !matches!(
            method,
            CompressionMethod::Stored
                | CompressionMethod::Deflated
                | CompressionMethod::Bzip2
                | CompressionMethod::Zstd
        ) {
            return Err(BackupError::UnsupportedCompression {
                entry: name,
                method: format!("{method:?}"),
            });
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170000;
            if kind != 0 && kind != 0o100000 && kind != 0o040000 {
                return Err(BackupError::UnsafeEntry {
                    entry: name,
                    reason: format!("special file mode {mode:o}"),
                });
            }
        }

        entries.push(EntryInfo {
            index,
            name,
            size: entry.size(),
            is_dir: entry.is_dir(),
        });
    }

    Ok(entries)
}

fn strip_one_separator(name: &str) -> &str {
    if name.len() > 1 {
        name.strip_suffix(['/', '\\']).unwrap_or(name)
    } else {
        name
    }
}

/// Read one small JSON member from an archive.
pub(crate) fn read_json_entry<T: DeserializeOwned>(
    path: &Path,
    member: &'static str,
    limit: u64,
) -> Result<T> {
    let entries = scan_entries(path)?;
    let entry = entries
        .iter()
        .find(|entry| entry.name == member)
        .ok_or(BackupError::MissingMember { file: member })?;
    if entry.is_dir {
        return Err(BackupError::invalid_archive(format!(
            "`{member}` is a directory"
        )));
    }
    if entry.size > limit {
        return Err(BackupError::MemberTooLarge {
            file: member,
            limit,
        });
    }

    let file = File::open(path).map_err(|error| BackupError::io(path, error))?;
    let mut archive = ZipArchive::new(BufReader::new(file)).map_err(BackupError::Zip)?;
    let mut entry = archive.by_index(entry.index).map_err(BackupError::Zip)?;
    let mut bytes = Vec::with_capacity(entry.size().min(limit) as usize);
    let copied = io::copy(&mut entry.by_ref().take(limit + 1), &mut bytes)
        .map_err(|error| BackupError::io(PathBuf::from(member), error))?;
    if copied > limit {
        return Err(BackupError::MemberTooLarge {
            file: member,
            limit,
        });
    }
    serde_json::from_slice(&bytes).map_err(BackupError::Json)
}

/// Read and validate `backup.json`.
pub fn read_backup_manifest(path: &Path) -> Result<BackupManifest> {
    let manifest: BackupManifest = read_json_entry(path, BACKUP_MANIFEST_FILE, MAX_MANIFEST_BYTES)?;
    manifest.validate()?;
    Ok(manifest)
}

/// Verify every payload member against the manifest.
///
/// Structural errors (bad names, symlinks, encryption, extra members) are hard
/// errors; hash and size mismatches are returned in [`BackupVerification::problems`].
pub fn verify_backup(path: &Path, observer: &dyn BackupObserver) -> Result<BackupVerification> {
    let manifest = read_backup_manifest(path)?;
    let entries = scan_entries(path)?;
    let mut by_name: BTreeMap<&str, &EntryInfo> = BTreeMap::new();
    for entry in &entries {
        if !entry.is_dir && entry.name != BACKUP_MANIFEST_FILE {
            by_name.insert(entry.name.as_str(), entry);
        }
    }

    let expected: BTreeMap<&str, &ArchiveFile> = manifest
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let mut problems = Vec::new();
    for path in expected.keys() {
        if !by_name.contains_key(path) {
            problems.push(VerifyProblem {
                path: (*path).to_owned(),
                kind: VerifyProblemKind::Missing,
                expected: None,
                actual: None,
            });
        }
    }
    for name in by_name.keys() {
        if !expected.contains_key(name) {
            problems.push(VerifyProblem {
                path: (*name).to_owned(),
                kind: VerifyProblemKind::Unexpected,
                expected: None,
                actual: None,
            });
        }
    }

    let file = File::open(path).map_err(|error| BackupError::io(path, error))?;
    let mut archive = ZipArchive::new(BufReader::new(file)).map_err(BackupError::Zip)?;
    let mut files_checked = 0u64;
    let mut bytes_checked = 0u64;
    for (name, expected) in &expected {
        let Some(entry) = by_name.get(name) else {
            continue;
        };
        check_cancel(observer)?;
        let mut member = archive.by_index(entry.index).map_err(BackupError::Zip)?;
        let (bytes, actual) = hash_member(
            &mut member,
            observer,
            BackupPhase::Verifying,
            bytes_checked,
            manifest.total_bytes,
            name,
        )?;
        bytes_checked = bytes_checked.saturating_add(bytes);
        files_checked += 1;
        if bytes != expected.size {
            problems.push(VerifyProblem {
                path: (*name).to_owned(),
                kind: VerifyProblemKind::SizeMismatch,
                expected: Some(expected.size.to_string()),
                actual: Some(bytes.to_string()),
            });
        }
        if actual != expected.sha256 {
            problems.push(VerifyProblem {
                path: (*name).to_owned(),
                kind: VerifyProblemKind::HashMismatch,
                expected: Some(expected.sha256.clone()),
                actual: Some(actual),
            });
        }
    }
    problems.sort_by(|left, right| left.path.cmp(&right.path));

    Ok(BackupVerification {
        manifest,
        files_checked,
        bytes_checked,
        problems,
    })
}

fn hash_member(
    member: &mut impl Read,
    observer: &dyn BackupObserver,
    phase: BackupPhase,
    done_base: u64,
    total: u64,
    label: &str,
) -> Result<(u64, String)> {
    let mut sink = HashSink;
    copy_hashing(member, &mut sink, observer, phase, done_base, total, label)
}

#[derive(Default)]
struct HashSink;

impl Write for HashSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Extract a backup archive into an empty staging directory.
pub fn extract_backup(
    path: &Path,
    destination: &Path,
    observer: &dyn BackupObserver,
) -> Result<ExtractReport> {
    let manifest = read_backup_manifest(path)?;
    extract_entries(
        path,
        destination,
        &[BACKUP_MANIFEST_FILE],
        Some(&manifest.files),
        None,
        observer,
    )
}

/// Extract selected members into a staging directory.
///
/// `expected` switches on strict mode: every archive file must be listed in the
/// manifest, every listed file must exist, and sizes and hashes are enforced.
/// `skip` drops listed members the caller does not want (used by import to drop
/// machine-local data); skipped members are reported, never silently lost.
pub(crate) fn extract_entries(
    archive_path: &Path,
    destination: &Path,
    metadata: &[&'static str],
    expected: Option<&[ArchiveFile]>,
    skip: Option<&dyn Fn(&str) -> bool>,
    observer: &dyn BackupObserver,
) -> Result<ExtractReport> {
    let entries = scan_entries(archive_path)?;
    let metadata_names: BTreeSet<&str> = metadata.iter().copied().collect();
    for name in &metadata_names {
        let found = entries
            .iter()
            .find(|entry| entry.name == *name)
            .ok_or(BackupError::MissingMember { file: name })?;
        if found.is_dir {
            return Err(BackupError::invalid_archive(format!(
                "`{name}` is a directory"
            )));
        }
    }

    let expected_map: Option<BTreeMap<&str, &ArchiveFile>> = match expected {
        Some(files) => {
            let mut map = BTreeMap::new();
            let mut seen = BTreeSet::new();
            for file in files {
                file.validate()?;
                if !seen.insert(file.path.as_str()) {
                    return Err(BackupError::invalid_archive(format!(
                        "manifest lists `{}` twice",
                        file.path
                    )));
                }
                map.insert(file.path.as_str(), file);
            }
            Some(map)
        }
        None => None,
    };

    if let Some(expected) = &expected_map {
        let present: BTreeSet<&str> = entries
            .iter()
            .filter(|entry| !entry.is_dir && !metadata_names.contains(entry.name.as_str()))
            .map(|entry| entry.name.as_str())
            .collect();
        for name in expected.keys() {
            if !present.contains(name) {
                return Err(BackupError::MissingEntry {
                    entry: (*name).to_owned(),
                });
            }
        }
        for name in &present {
            if !expected.contains_key(name) {
                return Err(BackupError::UnexpectedEntry {
                    entry: (*name).to_owned(),
                });
            }
        }
    }

    std::fs::create_dir_all(destination).map_err(|error| BackupError::io(destination, error))?;
    let total = expected
        .map(|files| files.iter().map(|file| file.size).sum())
        .unwrap_or_else(|| {
            entries
                .iter()
                .filter(|entry| !entry.is_dir && !metadata_names.contains(entry.name.as_str()))
                .map(|entry| entry.size)
                .sum()
        });

    let file = File::open(archive_path).map_err(|error| BackupError::io(archive_path, error))?;
    let mut archive = ZipArchive::new(BufReader::new(file)).map_err(BackupError::Zip)?;
    let mut report = ExtractReport {
        files: 0,
        bytes: 0,
        skipped: Vec::new(),
    };

    for entry in &entries {
        if entry.is_dir || metadata_names.contains(entry.name.as_str()) {
            continue;
        }
        if skip.is_some_and(|skip| skip(&entry.name)) {
            report.skipped.push(entry.name.clone());
            continue;
        }
        check_cancel(observer)?;

        let relative = safe_join(destination, Path::new(&entry.name)).map_err(|error| {
            BackupError::UnsafeEntry {
                entry: entry.name.clone(),
                reason: error.to_string(),
            }
        })?;
        let destination_path = launcher_utils::paths::canonicalize_within(destination, &relative)
            .map_err(|error| BackupError::UnsafeEntry {
            entry: entry.name.clone(),
            reason: error.to_string(),
        })?;
        let parent = destination_path
            .parent()
            .ok_or_else(|| BackupError::invalid_archive("entry has no parent directory"))?;
        std::fs::create_dir_all(parent).map_err(|error| BackupError::io(parent, error))?;

        let mut member = archive.by_index(entry.index).map_err(BackupError::Zip)?;
        let mut temp = tempfile::Builder::new()
            .prefix(".clyro-extract-")
            .tempfile_in(parent)
            .map_err(|error| BackupError::io(parent, error))?;
        let (bytes, sha256) = copy_hashing(
            &mut member,
            &mut temp,
            observer,
            BackupPhase::Extracting,
            report.bytes,
            total,
            &entry.name,
        )?;
        temp.as_file_mut()
            .flush()
            .map_err(|error| BackupError::io(&destination_path, error))?;
        temp.as_file()
            .sync_all()
            .map_err(|error| BackupError::io(&destination_path, error))?;

        if let Some(expected) = expected_map
            .as_ref()
            .and_then(|map| map.get(entry.name.as_str()))
        {
            if bytes != expected.size {
                return Err(BackupError::SizeMismatch {
                    entry: entry.name.clone(),
                    expected: expected.size,
                    actual: bytes,
                });
            }
            if sha256 != expected.sha256 {
                return Err(BackupError::HashMismatch {
                    entry: entry.name.clone(),
                    expected: expected.sha256.clone(),
                    actual: sha256,
                });
            }
        }

        temp.persist(&destination_path)
            .map_err(|error| BackupError::Io {
                path: destination_path,
                source: error.error,
            })?;
        report.files += 1;
        report.bytes = report.bytes.saturating_add(bytes);
    }

    debug!(
        archive = %archive_path.display(),
        files = report.files,
        bytes = report.bytes,
        skipped = report.skipped.len(),
        "extracted archive into staging"
    );
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_core::ids::InstanceId;
    use launcher_core::{GameSpec, LoaderSpec, MemorySpec, RuntimeSpec};
    use launcher_utils::Timestamp;
    use std::io::Cursor;

    fn instance() -> InstanceManifest {
        let mut manifest = InstanceManifest::new(
            InstanceId::parse("survival").expect("id"),
            "Survival".to_owned(),
            GameSpec::release("1.21.1"),
            LoaderSpec::with_version(LoaderId::Fabric, "0.16.9"),
            RuntimeSpec::managed(21),
            MemorySpec::default(),
        );
        manifest.created_at = Timestamp::from_unix(1_700_000_000);
        manifest
    }

    fn tree() -> (tempfile::TempDir, InstanceManifest) {
        let dir = tempfile::tempdir().expect("tempdir");
        let manifest = instance();
        std::fs::create_dir_all(dir.path().join("game/mods")).expect("mkdir");
        std::fs::write(dir.path().join("game/mods/a.jar"), b"jar bytes").expect("write");
        std::fs::write(dir.path().join("game/options.txt"), b"fov:0.5\n").expect("write");
        std::fs::write(
            dir.path().join("instance.json"),
            manifest.to_json_vec().expect("json"),
        )
        .expect("write");
        (dir, manifest)
    }

    fn selection(root: &Path) -> ScopeSelection {
        let rules = crate::scope::ScopeRules::new(&BackupScope::Full, "game").expect("rules");
        crate::scope::select_files(root, &rules).expect("select")
    }

    #[test]
    fn create_read_and_extract_round_trip() {
        let (dir, manifest) = tree();
        let out = dir.path().join("backup.zip");
        let selection = selection(dir.path());
        let archive = create_archive(
            ArchiveCreateRequest {
                destination: &out,
                instance_root: dir.path(),
                instance: &manifest,
                archive_id: "id-1".to_owned(),
                created_at: "2026-12-04T00:00:00Z".to_owned(),
                launcher_version: "test".to_owned(),
                scope: BackupScope::Full,
                selection: &selection,
                overwrite: false,
            },
            &NoopObserver,
        )
        .expect("create");

        assert_eq!(archive.instance_id, "survival");
        assert_eq!(archive.files.len(), 3);
        assert!(
            archive
                .files
                .iter()
                .any(|file| file.path == "game/mods/a.jar")
        );

        let read = read_backup_manifest(&out).expect("manifest");
        assert_eq!(read, archive);
        let verification = verify_backup(&out, &NoopObserver).expect("verify");
        assert!(verification.is_valid());

        let staging = tempfile::tempdir().expect("staging");
        let report = extract_backup(&out, staging.path(), &NoopObserver).expect("extract");
        assert_eq!(report.files, 3);
        assert_eq!(
            std::fs::read(staging.path().join("game/mods/a.jar")).expect("read"),
            b"jar bytes"
        );
        assert!(!staging.path().join(BACKUP_MANIFEST_FILE).exists());
    }

    #[test]
    fn deterministic_writes_produce_identical_bytes() {
        let (dir, manifest) = tree();
        let first = dir.path().join("a.zip");
        let second = dir.path().join("b.zip");
        let selection = selection(dir.path());
        for (path, id) in [(&first, "id"), (&second, "id")] {
            create_archive(
                ArchiveCreateRequest {
                    destination: path,
                    instance_root: dir.path(),
                    instance: &manifest,
                    archive_id: id.to_owned(),
                    created_at: "2026-12-04T00:00:00Z".to_owned(),
                    launcher_version: "test".to_owned(),
                    scope: BackupScope::Full,
                    selection: &selection,
                    overwrite: false,
                },
                &NoopObserver,
            )
            .expect("create");
        }
        assert_eq!(
            std::fs::read(&first).expect("first"),
            std::fs::read(&second).expect("second")
        );
    }

    #[test]
    fn hostile_paths_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("evil.zip");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file("../evil.txt", SimpleFileOptions::default())
            .expect("start");
        writer.write_all(b"x").expect("write");
        let bytes = writer.finish().expect("finish").into_inner();
        std::fs::write(&path, bytes).expect("write zip");

        let error = scan_entries(&path).expect_err("must reject");
        assert!(matches!(error, BackupError::UnsafeEntry { .. }));
    }

    #[test]
    fn duplicate_members_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("dup.zip");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for name in ["a.txt", "./a.txt"] {
            writer
                .start_file(name, SimpleFileOptions::default())
                .expect("start");
            writer.write_all(b"x").expect("write");
        }
        let bytes = writer.finish().expect("finish").into_inner();
        std::fs::write(&path, bytes).expect("write zip");
        assert!(scan_entries(&path).is_err());
    }

    #[test]
    fn symlink_members_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("link.zip");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .add_symlink("link", "../outside", SimpleFileOptions::default())
            .expect("symlink");
        let bytes = writer.finish().expect("finish").into_inner();
        std::fs::write(&path, bytes).expect("write zip");
        assert!(matches!(
            scan_entries(&path).expect_err("must reject"),
            BackupError::Symlink { .. }
        ));
    }

    #[test]
    fn hash_mismatch_is_reported_and_extraction_refuses() {
        let (dir, manifest) = tree();
        let good = dir.path().join("good.zip");
        create_archive(
            ArchiveCreateRequest {
                destination: &good,
                instance_root: dir.path(),
                instance: &manifest,
                archive_id: "id".to_owned(),
                created_at: "2026-12-04T00:00:00Z".to_owned(),
                launcher_version: "test".to_owned(),
                scope: BackupScope::Full,
                selection: &selection(dir.path()),
                overwrite: false,
            },
            &NoopObserver,
        )
        .expect("create");

        let mut manifest = read_backup_manifest(&good).expect("manifest");
        for file in &mut manifest.files {
            if file.path == "game/mods/a.jar" {
                file.sha256 = "0".repeat(64);
            }
        }
        let bad = dir.path().join("bad.zip");
        let rules = crate::scope::ScopeRules::new(&BackupScope::Full, "game").expect("rules");
        let selection = crate::scope::select_files(dir.path(), &rules).expect("select");
        // write the tampered manifest directly so the payload is still the good one
        let mut writer = ZipWriter::new(File::create(&bad).expect("create"));
        for file in &selection.files {
            writer
                .start_file(file.relative.as_str(), file_options())
                .expect("start");
            let mut source = File::open(&file.absolute).expect("open");
            std::io::copy(&mut source, &mut writer).expect("copy");
        }
        writer
            .start_file(BACKUP_MANIFEST_FILE, file_options())
            .expect("manifest");
        writer
            .write_all(&manifest.to_bytes().expect("bytes"))
            .expect("write");
        writer.finish().expect("finish");

        let verification = verify_backup(&bad, &NoopObserver).expect("verify");
        assert!(!verification.is_valid());
        assert!(
            verification
                .problems
                .iter()
                .any(|problem| problem.kind == VerifyProblemKind::HashMismatch)
        );

        let staging = tempfile::tempdir().expect("staging");
        assert!(extract_backup(&bad, staging.path(), &NoopObserver).is_err());
    }

    #[test]
    fn reserved_manifest_name_is_not_a_payload() {
        let (dir, _manifest) = tree();
        std::fs::write(dir.path().join(BACKUP_MANIFEST_FILE), b"{}").expect("write");
        let selection = selection(dir.path());
        let error = create_archive(
            ArchiveCreateRequest {
                destination: &dir.path().join("out.zip"),
                instance_root: dir.path(),
                instance: &instance(),
                archive_id: "id".to_owned(),
                created_at: "2026-12-04T00:00:00Z".to_owned(),
                launcher_version: "test".to_owned(),
                scope: BackupScope::Full,
                selection: &selection,
                overwrite: false,
            },
            &NoopObserver,
        )
        .expect_err("must reject");
        assert!(matches!(error, BackupError::ReservedEntry { .. }));
    }
}
