//! Hostile-archive gate and staging extraction.
//!
//! The flow is always the same: read the central directory first, decide, then
//! touch disk. [`inspect_reader`] never decompresses anything, so a bomb cannot
//! burn CPU during the decision. [`extract_reader`] runs the inspection again
//! and refuses to write a single byte unless the report is clean.
//!
//! Path safety is not reimplemented here. Every name goes through
//! `launcher_utils::archive::{check_entry_name, PathTracker}` and every write
//! goes through `launcher_utils::safe_join` / `canonicalize_within`, which are
//! the same gates the installer uses. This module adds the zip-specific pieces:
//! encryption, symlink and special-mode rejection, a per-file cap, and
//! streaming extraction with temp-file-plus-rename.
//!
//! Only ZIP is implemented. [`PackArchive`] is the seam a tar.gz (or any future
//! pack container) plugs into; callers use the free functions and never care.

use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use launcher_utils::archive::{ArchiveGuard, ArchiveLimits as SharedLimits};
use launcher_utils::{
    ArchiveError, PathError, TEMP_PREFIX, UtilsError, canonicalize_within, normalize_relative,
};
use thiserror::Error;
use tracing::{debug, warn};
use zip::CompressionMethod;
use zip::ZipArchive;

use crate::SecurityError;

/// Container format of a pack archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ArchiveFormat {
    /// A plain ZIP, which is what every current pack format ships.
    Zip,
}

impl ArchiveFormat {
    /// Short lowercase name used in logs and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Zip => "zip",
        }
    }
}

/// Ceilings applied before a pack archive is trusted.
///
/// These are stricter than the generic defaults because a modpack is a
/// collection of small files: a single 4 GiB entry or a hundred thousand
/// entries is already abnormal. Tune per call site with struct update syntax.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveLimits {
    /// Maximum number of entries (files and directories together).
    pub max_entries: usize,
    /// Maximum cumulative uncompressed size in bytes.
    pub max_uncompressed_total: u64,
    /// Maximum uncompressed size of one entry in bytes.
    pub max_file_size: u64,
    /// Maximum number of path components in one entry.
    pub max_depth: usize,
    /// Maximum expansion ratio (uncompressed / compressed) of one entry.
    pub max_compression_ratio: f64,
    /// Maximum entry name length in bytes.
    pub max_name_len: usize,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_entries: 32_768,
            max_uncompressed_total: 8 * 1024 * 1024 * 1024,
            max_file_size: 2 * 1024 * 1024 * 1024,
            max_depth: 32,
            max_compression_ratio: 200.0,
            max_name_len: 1024,
        }
    }
}

impl ArchiveLimits {
    /// Limits shaped for a small pack that only carries configs and overrides.
    pub fn small_pack() -> Self {
        Self {
            max_entries: 8_192,
            max_uncompressed_total: 512 * 1024 * 1024,
            max_file_size: 128 * 1024 * 1024,
            ..Self::default()
        }
    }

    /// Project the pack limits onto the shared guard's fields.
    fn shared(&self) -> SharedLimits {
        SharedLimits {
            max_entries: self.max_entries,
            max_uncompressed: self.max_uncompressed_total,
            max_depth: self.max_depth,
            max_compression_ratio: self.max_compression_ratio,
            max_name_len: self.max_name_len,
        }
    }
}

/// Metadata for one accepted archive entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Normalized path, always `/` separated.
    pub name: String,
    /// Declared uncompressed size.
    pub size: u64,
    /// Declared compressed size.
    pub compressed_size: u64,
    /// Directory entry.
    pub is_dir: bool,
    /// Symlink entry (rejected, but recorded for the report).
    pub symlink: bool,
    /// Entry is encrypted (rejected, but recorded for the report).
    pub encrypted: bool,
    /// Compression method as reported by the archive.
    pub compression: String,
}

/// A hard reason to refuse the whole archive.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ArchiveViolation {
    /// A limit or duplicate check from the shared archive guard failed.
    #[error("{0}")]
    Limit(#[from] ArchiveError),

    /// A guard rule rejected one specific entry. Used when the underlying
    /// reason does not already carry the entry name (ratio, total, depth, ...).
    #[error("entry `{entry}`: {reason}")]
    EntryRejected {
        /// Path as it appeared in the archive.
        entry: String,
        /// Which rule rejected it.
        #[source]
        reason: ArchiveError,
    },

    /// The entry has an unsafe path (absolute, `..`, drive/UNC, ADS, NUL, ...).
    #[error("entry `{entry}` has an unsafe path: {reason}")]
    UnsafePath {
        /// The path as it appeared in the archive, rendered lossily.
        entry: String,
        /// Which rule rejected it.
        #[source]
        reason: PathError,
    },

    /// One entry is larger than the single-file ceiling.
    #[error("entry `{entry}` is at least {size} bytes, over the {limit} byte single-file limit")]
    FileTooLarge {
        /// Entry path.
        entry: String,
        /// Size seen (declared during inspection, actual during extraction).
        size: u64,
        /// Configured ceiling.
        limit: u64,
    },

    /// Symlink entries are never materialized.
    #[error("entry `{entry}` is a symbolic link; links are not extracted")]
    Symlink {
        /// Entry path.
        entry: String,
    },

    /// Encrypted entries cannot be inspected and are not accepted.
    #[error("entry `{entry}` is encrypted; encrypted packs are not supported")]
    Encrypted {
        /// Entry path.
        entry: String,
    },

    /// A FIFO, socket, device or other non-regular unix mode.
    #[error(
        "entry `{entry}` has special unix mode 0o{mode:o}; only plain files and directories are allowed"
    )]
    SpecialFile {
        /// Entry path.
        entry: String,
        /// Raw unix mode from the external attributes.
        mode: u32,
    },

    /// The zip uses a compression method this build cannot decode.
    #[error("entry `{entry}` uses unsupported compression method {method}")]
    UnsupportedCompression {
        /// Entry path.
        entry: String,
        /// Method name as reported by the zip crate.
        method: String,
    },

    /// The name could not be decoded at all.
    #[error("entry #{index} has a name that is not valid UTF-8 or CP437")]
    NonUnicodeName {
        /// Zero-based entry index.
        index: usize,
    },
}

/// A soft signal worth showing in the install review.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ArchiveWarning {
    /// The archive declared no entries.
    #[error("archive is empty")]
    Empty,

    /// Entry count is at least 80% of the ceiling.
    #[error("archive has {entries} entries, close to the {max} limit")]
    NearEntryLimit {
        /// Accepted entry count.
        entries: usize,
        /// Configured ceiling.
        max: usize,
    },

    /// Uncompressed total is at least 80% of the ceiling.
    #[error("uncompressed total {total} is close to the {max} byte limit")]
    NearSizeLimit {
        /// Accepted uncompressed total.
        total: u64,
        /// Configured ceiling.
        max: u64,
    },

    /// One entry is legal but expands unusually far.
    #[error("entry `{entry}` expands {ratio:.1}:1 (limit {limit:.1}:1)")]
    HighCompressionRatio {
        /// Entry path.
        entry: String,
        /// Actual ratio.
        ratio: f64,
        /// Configured ceiling.
        limit: f64,
    },
}

/// Verdict from a pre-extraction inspection.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveReport {
    /// Container format.
    pub format: ArchiveFormat,
    /// Every entry that made it through name validation.
    pub entries: Vec<ArchiveEntry>,
    /// Declared uncompressed total of accepted entries.
    pub total_uncompressed: u64,
    /// Declared compressed total of accepted entries.
    pub total_compressed: u64,
    /// Non-fatal observations.
    pub warnings: Vec<ArchiveWarning>,
    /// Fatal observations. Non-empty means the archive must not be extracted.
    pub violations: Vec<ArchiveViolation>,
}

impl ArchiveReport {
    /// `true` when there is nothing to object to.
    pub fn is_safe(&self) -> bool {
        self.violations.is_empty()
    }

    /// Number of file entries (directories excluded).
    pub fn file_count(&self) -> usize {
        self.entries.iter().filter(|entry| !entry.is_dir).count()
    }

    /// Turn a non-clean report into a typed rejection, or hand the report back.
    pub fn into_safe(self) -> Result<Self, SecurityError> {
        if self.violations.is_empty() {
            Ok(self)
        } else {
            Err(SecurityError::ArchiveRejected {
                violations: self.violations,
            })
        }
    }
}

/// One progress tick during extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractProgress {
    /// Entry that was just finished, normalized.
    pub entry: String,
    /// Entries finished so far.
    pub entries_done: usize,
    /// Total entries in the archive.
    pub entries_total: usize,
    /// Bytes written so far.
    pub bytes_done: u64,
    /// Declared uncompressed total.
    pub bytes_total: u64,
}

/// Caller knobs for extraction.
///
/// The progress closure runs on the extracting thread (typically inside
/// `spawn_blocking`), so it should be cheap: push to a channel or update an
/// atomic, nothing more.
#[derive(Clone, Default)]
pub struct ExtractOptions {
    /// Set to `true` to stop at the next chunk boundary.
    pub cancel: Option<Arc<AtomicBool>>,
    /// Called after every entry.
    pub progress: Option<Arc<dyn Fn(ExtractProgress) + Send + Sync>>,
}

impl std::fmt::Debug for ExtractOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtractOptions")
            .field("cancel", &self.cancel.is_some())
            .field("progress", &self.progress.is_some())
            .finish()
    }
}

impl ExtractOptions {
    /// Options that never cancel and never report.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a cancellation flag.
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Attach a progress callback.
    pub fn with_progress(mut self, progress: Arc<dyn Fn(ExtractProgress) + Send + Sync>) -> Self {
        self.progress = Some(progress);
        self
    }
}

/// What extraction actually produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractReport {
    /// Regular files written.
    pub files_written: usize,
    /// Directories created (existing ones are not counted).
    pub directories_created: usize,
    /// Bytes written across all files.
    pub bytes_written: u64,
}

/// A format-specific archive gate.
///
/// ZIP is the only implementation today. A tar.gz reader can implement this
/// trait without changing a single caller of [`inspect_reader`] /
/// [`extract_reader`].
pub trait PackArchive {
    /// Container format handled by this implementation.
    fn format(&self) -> ArchiveFormat;

    /// Read the whole central directory and produce a verdict.
    fn inspect(&mut self, limits: &ArchiveLimits) -> Result<ArchiveReport, SecurityError>;

    /// Inspect, then stream entries into `staging_root`.
    ///
    /// Refuses to write anything when inspection finds a violation. Each file
    /// is written to a temp file in its destination directory and renamed into
    /// place, so a crash never leaves a half-written pack file. Archive
    /// permission bits are ignored: files get the platform default mode and
    /// directories are plain directories.
    fn extract(
        &mut self,
        staging_root: &Path,
        limits: &ArchiveLimits,
        options: &ExtractOptions,
    ) -> Result<ExtractReport, SecurityError>;
}

/// ZIP implementation of [`PackArchive`].
#[derive(Debug)]
pub struct ZipPackArchive<R> {
    archive: ZipArchive<R>,
}

impl<R: Read + Seek> ZipPackArchive<R> {
    /// Parse the central directory. Nothing is decompressed yet.
    pub fn new(reader: R) -> Result<Self, SecurityError> {
        let archive = ZipArchive::new(reader).map_err(|source| SecurityError::Zip { source })?;
        Ok(Self { archive })
    }

    /// Give the underlying reader back (its position is unspecified).
    pub fn into_inner(self) -> R {
        self.archive.into_inner()
    }

    /// Mutable access for sibling modules that need to stream entry data after
    /// the gate has accepted the archive.
    pub(crate) fn archive_mut(&mut self) -> &mut ZipArchive<R> {
        &mut self.archive
    }
}

impl<R: Read + Seek> PackArchive for ZipPackArchive<R> {
    fn format(&self) -> ArchiveFormat {
        ArchiveFormat::Zip
    }

    fn inspect(&mut self, limits: &ArchiveLimits) -> Result<ArchiveReport, SecurityError> {
        inspect_zip(&self.archive, limits)
    }

    fn extract(
        &mut self,
        staging_root: &Path,
        limits: &ArchiveLimits,
        options: &ExtractOptions,
    ) -> Result<ExtractReport, SecurityError> {
        let report = self.inspect(limits)?;
        if !report.violations.is_empty() {
            return Err(SecurityError::ArchiveRejected {
                violations: report.violations,
            });
        }
        extract_zip(&mut self.archive, staging_root, &report, limits, options)
    }
}

/// Inspect a ZIP from any seekable reader.
pub fn inspect_reader<R: Read + Seek>(
    reader: R,
    limits: &ArchiveLimits,
) -> Result<ArchiveReport, SecurityError> {
    let mut archive = ZipPackArchive::new(reader)?;
    archive.inspect(limits)
}

/// Inspect a ZIP on disk. Directories and missing paths are typed errors.
pub fn inspect_path(
    path: impl AsRef<Path>,
    limits: &ArchiveLimits,
) -> Result<ArchiveReport, SecurityError> {
    let path = path.as_ref();
    let file = open_archive(path)?;
    inspect_reader(file, limits)
}

/// Inspect and extract a ZIP from any seekable reader into `staging_root`.
pub fn extract_reader<R: Read + Seek>(
    reader: R,
    staging_root: &Path,
    limits: &ArchiveLimits,
    options: &ExtractOptions,
) -> Result<ExtractReport, SecurityError> {
    let mut archive = ZipPackArchive::new(reader)?;
    archive.extract(staging_root, limits, options)
}

/// Inspect and extract a ZIP on disk into `staging_root`.
pub fn extract_path(
    path: impl AsRef<Path>,
    staging_root: &Path,
    limits: &ArchiveLimits,
    options: &ExtractOptions,
) -> Result<ExtractReport, SecurityError> {
    let file = open_archive(path.as_ref())?;
    extract_reader(file, staging_root, limits, options)
}

fn open_archive(path: &Path) -> Result<File, SecurityError> {
    let metadata = fs::metadata(path).map_err(|source| SecurityError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(SecurityError::NotAFile {
            path: path.to_path_buf(),
        });
    }
    File::open(path).map_err(|source| SecurityError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Zip spells directory entries with a trailing separator; drop exactly one so
/// the path rules see the real name. Same rule as the shared guard.
fn strip_one_separator(name: &str) -> &str {
    if name.len() > 1 {
        name.strip_suffix(['/', '\\']).unwrap_or(name)
    } else {
        name
    }
}

fn compression_supported(method: CompressionMethod) -> bool {
    matches!(
        method,
        CompressionMethod::Stored
            | CompressionMethod::Deflated
            | CompressionMethod::Bzip2
            | CompressionMethod::Zstd
    )
}

fn inspect_zip<R: Read + Seek>(
    archive: &ZipArchive<R>,
    limits: &ArchiveLimits,
) -> Result<ArchiveReport, SecurityError> {
    let mut guard = ArchiveGuard::new(limits.shared());
    let mut report = ArchiveReport {
        format: ArchiveFormat::Zip,
        entries: Vec::new(),
        total_uncompressed: 0,
        total_compressed: 0,
        warnings: Vec::new(),
        violations: Vec::new(),
    };

    let declared = archive.len();
    for index in 0..declared {
        let entry = match archive.by_index_data(index) {
            Ok(entry) => entry,
            Err(source) => return Err(SecurityError::Zip { source }),
        };
        let raw_name = match entry.name() {
            Ok(name) => name.into_owned(),
            Err(_) => {
                report
                    .violations
                    .push(ArchiveViolation::NonUnicodeName { index });
                continue;
            }
        };

        // one shared decision for name rules, duplicates, depth, ratio, total
        match guard.admit(&raw_name, entry.compressed_size(), entry.size()) {
            Ok(()) => {}
            Err(UtilsError::Archive { reason }) => {
                let stop = matches!(reason, ArchiveError::TooManyEntries { .. });
                let named = !matches!(
                    reason,
                    ArchiveError::TooManyEntries { .. }
                        | ArchiveError::DuplicateEntry { .. }
                        | ArchiveError::CaseCollision { .. }
                );
                if named {
                    report.violations.push(ArchiveViolation::EntryRejected {
                        entry: raw_name.clone(),
                        reason,
                    });
                } else {
                    report.violations.push(ArchiveViolation::Limit(reason));
                }
                if stop {
                    break;
                }
                continue;
            }
            Err(UtilsError::Path { path, reason }) => {
                report.violations.push(ArchiveViolation::UnsafePath {
                    entry: path,
                    reason,
                });
                continue;
            }
            Err(other) => return Err(SecurityError::Path(other)),
        }

        let components = match normalize_relative(Path::new(strip_one_separator(&raw_name))) {
            Ok(components) => components,
            Err(error) => {
                report.violations.push(violation_from_utils(error));
                continue;
            }
        };
        let name = components.join("/");

        let is_dir = entry.is_dir();
        let symlink = entry.is_symlink();
        let encrypted = entry.encrypted();
        let compression = format!("{:?}", entry.compression());

        report.entries.push(ArchiveEntry {
            name: name.clone(),
            size: entry.size(),
            compressed_size: entry.compressed_size(),
            is_dir,
            symlink,
            encrypted,
            compression: compression.clone(),
        });
        report.total_compressed = report
            .total_compressed
            .saturating_add(entry.compressed_size());

        if !compression_supported(entry.compression()) {
            report
                .violations
                .push(ArchiveViolation::UnsupportedCompression {
                    entry: name.clone(),
                    method: compression,
                });
        }
        if encrypted {
            report.violations.push(ArchiveViolation::Encrypted {
                entry: name.clone(),
            });
        }
        if symlink {
            report.violations.push(ArchiveViolation::Symlink {
                entry: name.clone(),
            });
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170000;
            let plain = kind == 0 || kind == 0o100000 || kind == 0o040000 || kind == 0o120000;
            if !plain {
                report.violations.push(ArchiveViolation::SpecialFile {
                    entry: name.clone(),
                    mode,
                });
            }
        }
        if !is_dir && entry.size() > limits.max_file_size {
            report.violations.push(ArchiveViolation::FileTooLarge {
                entry: name.clone(),
                size: entry.size(),
                limit: limits.max_file_size,
            });
        }

        let ratio = compression_ratio(entry.compressed_size(), entry.size());
        if let Some(ratio) = ratio
            && ratio > limits.max_compression_ratio / 2.0
            && ratio > 20.0
        {
            report.warnings.push(ArchiveWarning::HighCompressionRatio {
                entry: name,
                ratio,
                limit: limits.max_compression_ratio,
            });
        }
    }

    report.total_uncompressed = guard.total_uncompressed();

    if report.entries.is_empty() && report.violations.is_empty() {
        report.warnings.push(ArchiveWarning::Empty);
    }
    let entries = guard.entries();
    if entries > 0 && entries >= limits.max_entries - limits.max_entries / 5 {
        report.warnings.push(ArchiveWarning::NearEntryLimit {
            entries,
            max: limits.max_entries,
        });
    }
    let total = report.total_uncompressed;
    if total > 0 && total >= limits.max_uncompressed_total - limits.max_uncompressed_total / 5 {
        report.warnings.push(ArchiveWarning::NearSizeLimit {
            total,
            max: limits.max_uncompressed_total,
        });
    }

    debug!(
        format = report.format.as_str(),
        entries = report.entries.len(),
        violations = report.violations.len(),
        warnings = report.warnings.len(),
        bytes = report.total_uncompressed,
        "inspected pack archive"
    );
    if !report.violations.is_empty() {
        warn!(
            violations = report.violations.len(),
            "pack archive failed the safety gate"
        );
    }

    Ok(report)
}

fn violation_from_utils(error: UtilsError) -> ArchiveViolation {
    match error {
        UtilsError::Path { path, reason } => ArchiveViolation::UnsafePath {
            entry: path,
            reason,
        },
        UtilsError::Archive { reason } => ArchiveViolation::Limit(reason),
        // normalize_relative only produces the two variants above; keep a
        // conservative fallback instead of an unreachable!().
        _ => ArchiveViolation::UnsafePath {
            entry: String::new(),
            reason: PathError::EscapesRoot,
        },
    }
}

fn compression_ratio(compressed: u64, uncompressed: u64) -> Option<f64> {
    if uncompressed == 0 {
        return None;
    }
    if compressed == 0 {
        return Some(f64::INFINITY);
    }
    Some(uncompressed as f64 / compressed as f64)
}

fn extract_zip<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    staging_root: &Path,
    report: &ArchiveReport,
    limits: &ArchiveLimits,
    options: &ExtractOptions,
) -> Result<ExtractReport, SecurityError> {
    fs::create_dir_all(staging_root).map_err(|source| SecurityError::Io {
        path: staging_root.to_path_buf(),
        source,
    })?;

    let entries_total = report.entries.len();
    let bytes_total = report.total_uncompressed;
    let mut result = ExtractReport::default();
    let mut entries_done = 0usize;

    for index in 0..archive.len() {
        check_cancel(options)?;

        let mut entry = archive
            .by_index(index)
            .map_err(|source| SecurityError::Zip { source })?;
        let raw_name = entry
            .name()
            .map_err(|source| SecurityError::Zip { source })?
            .into_owned();
        let components = normalize_relative(Path::new(strip_one_separator(&raw_name)))?;
        let name = components.join("/");
        let relative: PathBuf = components.iter().collect();

        // canonicalize_within both joins and proves containment, including
        // through any pre-existing symlink/junction in the staging tree
        let destination = canonicalize_within(staging_root, &relative)?;

        if entry.is_dir() {
            fs::create_dir_all(&destination).map_err(|source| SecurityError::Io {
                path: destination,
                source,
            })?;
            result.directories_created += 1;
            entries_done += 1;
            emit_progress(
                options,
                &name,
                entries_done,
                entries_total,
                result.bytes_written,
                bytes_total,
            );
            continue;
        }

        let parent = destination.parent().ok_or_else(|| SecurityError::Io {
            path: destination.clone(),
            source: io::Error::other("archive entry has no parent directory"),
        })?;
        fs::create_dir_all(parent).map_err(|source| SecurityError::Io {
            path: parent.to_path_buf(),
            source,
        })?;

        let declared = entry.size();
        let mut temp = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .tempfile_in(parent)
            .map_err(|source| SecurityError::Io {
                path: parent.to_path_buf(),
                source,
            })?;

        let copied = stream_entry(&mut entry, &mut temp, limits, &name, &destination, options)?;
        if copied != declared {
            return Err(SecurityError::SizeMismatch {
                entry: name,
                declared,
                actual: copied,
            });
        }

        temp.as_file_mut()
            .flush()
            .map_err(|source| SecurityError::Io {
                path: destination.clone(),
                source,
            })?;
        temp.as_file()
            .sync_all()
            .map_err(|source| SecurityError::Io {
                path: destination.clone(),
                source,
            })?;
        temp.persist(&destination)
            .map_err(|error| SecurityError::Io {
                path: destination.clone(),
                source: error.error,
            })?;

        result.files_written += 1;
        result.bytes_written = result.bytes_written.saturating_add(copied);
        entries_done += 1;
        emit_progress(
            options,
            &name,
            entries_done,
            entries_total,
            result.bytes_written,
            bytes_total,
        );
    }

    debug!(
        files = result.files_written,
        dirs = result.directories_created,
        bytes = result.bytes_written,
        "extracted pack archive into staging"
    );
    Ok(result)
}

/// Copy one entry in bounded chunks, checking cancellation between chunks.
fn stream_entry<R: Read>(
    entry: &mut R,
    destination: &mut impl Write,
    limits: &ArchiveLimits,
    name: &str,
    destination_path: &Path,
    options: &ExtractOptions,
) -> Result<u64, SecurityError> {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        check_cancel(options)?;
        let read = entry
            .read(&mut buffer)
            .map_err(|source| SecurityError::EntryRead {
                entry: name.to_owned(),
                source,
            })?;
        if read == 0 {
            return Ok(written);
        }
        written = written.saturating_add(read as u64);
        if written > limits.max_file_size {
            return Err(SecurityError::ArchiveRejected {
                violations: vec![ArchiveViolation::FileTooLarge {
                    entry: name.to_owned(),
                    size: written,
                    limit: limits.max_file_size,
                }],
            });
        }
        destination
            .write_all(&buffer[..read])
            .map_err(|source| SecurityError::Io {
                path: destination_path.to_path_buf(),
                source,
            })?;
    }
}

fn check_cancel(options: &ExtractOptions) -> Result<(), SecurityError> {
    if options
        .cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        return Err(SecurityError::Cancelled);
    }
    Ok(())
}

fn emit_progress(
    options: &ExtractOptions,
    entry: &str,
    entries_done: usize,
    entries_total: usize,
    bytes_done: u64,
    bytes_total: u64,
) {
    if let Some(progress) = &options.progress {
        progress(ExtractProgress {
            entry: entry.to_owned(),
            entries_done,
            entries_total,
            bytes_done,
            bytes_total,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::atomic::AtomicBool;

    use super::*;

    type SimpleFileOptions = zip::write::SimpleFileOptions;

    fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            for (name, data) in entries {
                writer
                    .start_file(*name, SimpleFileOptions::default())
                    .expect("test entry starts");
                writer.write_all(data).expect("test entry writes");
            }
            writer.finish().expect("test zip finishes");
        }
        cursor.into_inner()
    }

    fn zip_with_symlink(name: &str, target: &str) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            writer
                .add_symlink(name, target, SimpleFileOptions::default())
                .expect("test symlink starts");
            writer.finish().expect("test zip finishes");
        }
        cursor.into_inner()
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    /// Flip the encryption flag in both headers; the writer has no public knob
    /// for creating an encrypted entry in this configuration.
    fn mark_encrypted(mut bytes: Vec<u8>) -> Vec<u8> {
        if let Some(position) = find(&bytes, b"PK\x03\x04") {
            bytes[position + 6] |= 1;
        }
        if let Some(position) = find(&bytes, b"PK\x01\x02") {
            bytes[position + 8] |= 1;
        }
        bytes
    }

    #[test]
    fn clean_archive_is_safe() {
        let bytes = zip_bytes(&[("mods/a.jar", b"aaaa"), ("config/b.json", b"bbbb")]);
        let report = inspect_reader(Cursor::new(bytes), &ArchiveLimits::default()).unwrap();
        assert!(report.is_safe(), "{:?}", report.violations);
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.file_count(), 2);
        assert_eq!(report.total_uncompressed, 8);
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn empty_archive_is_safe_with_warning() {
        let report =
            inspect_reader(Cursor::new(zip_bytes(&[])), &ArchiveLimits::default()).unwrap();
        assert!(report.is_safe());
        assert!(report.entries.is_empty());
        assert_eq!(report.warnings, vec![ArchiveWarning::Empty]);
    }

    #[test]
    fn not_a_zip_is_a_typed_error() {
        let error = inspect_reader(
            Cursor::new(b"not a zip".to_vec()),
            &ArchiveLimits::default(),
        )
        .unwrap_err();
        assert!(matches!(error, SecurityError::Zip { .. }));
    }

    #[test]
    fn rejects_traversal_absolute_and_drive_paths() {
        for name in [
            "../escape.txt",
            "a/../../escape.txt",
            "/etc/passwd",
            "\\windows\\system32\\evil.dll",
            "\\\\server\\share\\evil",
            "C:/Windows/evil.dll",
            "C:relative.txt",
            "mods/..\\evil.jar",
        ] {
            let bytes = zip_bytes(&[(name, b"x")]);
            let report = inspect_reader(Cursor::new(bytes), &ArchiveLimits::default()).unwrap();
            assert!(!report.is_safe(), "expected `{name}` to be rejected");
            assert!(
                report
                    .violations
                    .iter()
                    .any(|violation| matches!(violation, ArchiveViolation::UnsafePath { .. })),
                "expected an unsafe-path violation for `{name}`, got {:?}",
                report.violations
            );
        }
    }

    #[test]
    fn rejects_ads_and_nul_names() {
        for name in ["mods/file.txt:secret", "mods/a\u{0}b.jar"] {
            let bytes = zip_bytes(&[(name, b"x")]);
            let report = inspect_reader(Cursor::new(bytes), &ArchiveLimits::default()).unwrap();
            assert!(!report.is_safe(), "expected `{name}` to be rejected");
        }
    }

    #[test]
    fn rejects_reserved_device_names() {
        let bytes = zip_bytes(&[("NUL.txt", b"x")]);
        let report = inspect_reader(Cursor::new(bytes), &ArchiveLimits::default()).unwrap();
        assert!(!report.is_safe());
    }

    #[test]
    fn rejects_duplicates_after_normalization() {
        let bytes = zip_bytes(&[("mods/a.jar", b"a"), ("mods/./a.jar", b"b")]);
        let report = inspect_reader(Cursor::new(bytes), &ArchiveLimits::default()).unwrap();
        assert!(!report.is_safe());
        assert!(report.violations.iter().any(|violation| matches!(
            violation,
            ArchiveViolation::Limit(ArchiveError::DuplicateEntry { .. })
        )));
    }

    #[test]
    fn rejects_case_collisions() {
        let bytes = zip_bytes(&[("Mods/A.jar", b"a"), ("mods/a.jar", b"b")]);
        let report = inspect_reader(Cursor::new(bytes), &ArchiveLimits::default()).unwrap();
        assert!(!report.is_safe());
        assert!(report.violations.iter().any(|violation| matches!(
            violation,
            ArchiveViolation::Limit(ArchiveError::CaseCollision { .. })
        )));
    }

    #[test]
    fn rejects_symlinks() {
        let report = inspect_reader(
            Cursor::new(zip_with_symlink("mods/link", "../../outside")),
            &ArchiveLimits::default(),
        )
        .unwrap();
        assert!(!report.is_safe());
        assert!(
            report
                .violations
                .iter()
                .any(|violation| matches!(violation, ArchiveViolation::Symlink { .. }))
        );
    }

    #[test]
    fn rejects_encrypted_entries() {
        let bytes = mark_encrypted(zip_bytes(&[("mods/a.jar", b"aaaa")]));
        let report = inspect_reader(Cursor::new(bytes), &ArchiveLimits::default()).unwrap();
        assert!(!report.is_safe());
        assert!(
            report
                .violations
                .iter()
                .any(|violation| matches!(violation, ArchiveViolation::Encrypted { .. }))
        );
    }

    #[test]
    fn rejects_single_file_over_the_cap() {
        let limits = ArchiveLimits {
            max_file_size: 4,
            ..ArchiveLimits::default()
        };
        let report =
            inspect_reader(Cursor::new(zip_bytes(&[("big.bin", b"12345")])), &limits).unwrap();
        assert!(!report.is_safe());
        assert!(
            report.violations.iter().any(|violation| matches!(
                violation,
                ArchiveViolation::FileTooLarge { limit: 4, .. }
            ))
        );
    }

    #[test]
    fn rejects_more_entries_than_allowed() {
        let limits = ArchiveLimits {
            max_entries: 2,
            ..ArchiveLimits::default()
        };
        let bytes = zip_bytes(&[("a", b"1"), ("b", b"2"), ("c", b"3")]);
        let report = inspect_reader(Cursor::new(bytes), &limits).unwrap();
        assert!(!report.is_safe());
        assert!(report.violations.iter().any(|violation| matches!(
            violation,
            ArchiveViolation::Limit(ArchiveError::TooManyEntries { max: 2 })
        )));
    }

    #[test]
    fn rejects_compression_bombs() {
        let limits = ArchiveLimits {
            max_compression_ratio: 50.0,
            max_uncompressed_total: 64 * 1024 * 1024,
            ..ArchiveLimits::default()
        };
        let zeros = vec![0u8; 1024 * 1024];
        let bytes = zip_bytes(&[("bomb.bin", &zeros)]);
        let report = inspect_reader(Cursor::new(bytes), &limits).unwrap();
        assert!(!report.is_safe());
        assert!(report.violations.iter().any(|violation| matches!(
            violation,
            ArchiveViolation::EntryRejected {
                reason: ArchiveError::CompressionRatioTooHigh { .. },
                ..
            }
        )));
    }

    #[test]
    fn extracts_into_staging_and_preserves_layout() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let bytes = zip_bytes(&[("mods/a.jar", b"aaaa"), ("config/b.json", b"bbbb")]);

        let report = extract_reader(
            Cursor::new(bytes),
            &staging,
            &ArchiveLimits::default(),
            &ExtractOptions::new(),
        )
        .unwrap();

        assert_eq!(report.files_written, 2);
        assert_eq!(report.bytes_written, 8);
        assert_eq!(fs::read(staging.join("mods/a.jar")).unwrap(), b"aaaa");
        assert_eq!(fs::read(staging.join("config/b.json")).unwrap(), b"bbbb");
    }

    #[test]
    fn hostile_archives_never_escape_staging() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let outside = dir.path().join("escaped.txt");

        let bytes = zip_bytes(&[
            ("../escaped.txt", b"boom"),
            ("a/../../escaped.txt", b"boom"),
            ("/abs/escaped.txt", b"boom"),
            ("C:/Windows/escaped.txt", b"boom"),
            ("mods/..\\escaped.txt", b"boom"),
            ("\\\\server\\share\\escaped.txt", b"boom"),
            ("mods/file.txt:ads", b"boom"),
        ]);

        let error = extract_reader(
            Cursor::new(bytes),
            &staging,
            &ArchiveLimits::default(),
            &ExtractOptions::new(),
        )
        .unwrap_err();

        assert!(matches!(error, SecurityError::ArchiveRejected { .. }));
        assert!(!outside.exists(), "a hostile archive escaped staging");
        assert!(!dir.path().join("abs").exists());
        assert!(!dir.path().join("Windows").exists());
        assert!(
            !staging.exists(),
            "nothing should be staged for a rejected archive"
        );
    }

    #[test]
    fn cancellation_stops_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let cancel = Arc::new(AtomicBool::new(true));
        let bytes = zip_bytes(&[("mods/a.jar", b"aaaa")]);

        let error = extract_reader(
            Cursor::new(bytes),
            &staging,
            &ArchiveLimits::default(),
            &ExtractOptions::new().with_cancel(cancel),
        )
        .unwrap_err();

        assert!(matches!(error, SecurityError::Cancelled));
        assert!(!staging.join("mods/a.jar").exists());
    }

    #[test]
    fn progress_callback_sees_every_entry() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let bytes = zip_bytes(&[("a.txt", b"aa"), ("b.txt", b"bb")]);

        let options = ExtractOptions::new().with_progress(Arc::new(move |progress| {
            sink.lock().expect("test mutex").push(progress);
        }));
        extract_reader(
            Cursor::new(bytes),
            &staging,
            &ArchiveLimits::default(),
            &options,
        )
        .unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].entries_done, 2);
        assert_eq!(seen[1].entries_total, 2);
        assert_eq!(seen[1].bytes_done, 4);
    }

    #[test]
    fn inspect_path_rejects_directories() {
        let dir = tempfile::tempdir().unwrap();
        let error = inspect_path(dir.path(), &ArchiveLimits::default()).unwrap_err();
        assert!(matches!(error, SecurityError::NotAFile { .. }));
    }
}
