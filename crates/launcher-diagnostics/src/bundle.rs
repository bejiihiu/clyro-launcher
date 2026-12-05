//! Support-bundle export: a bounded, redacted, deterministic ZIP for bug reports.
//!
//! The bundle contains system information, launcher/storage/database versions, a
//! redacted config snapshot, the tail of the launcher log, recent crash reports and
//! integrity reports. A manifest lists every entry with its SHA-256 and size so a
//! support engineer can prove nothing was edited after export.
//!
//! # Determinism
//!
//! Same inputs and the same `created_at` produce the same bytes: entries are sorted,
//! ZIP timestamps are fixed to 1980-01-01, compression level is fixed and the system
//! snapshot is taken from the same machine. Do not include the current time or the
//! host name.
//!
//! # Bounds
//!
//! [`BundleLimits`] caps total entry bytes, one entry, entry count, log lines and
//! crash reports. Required entries that cannot fit are a typed error; optional log
//! and crash content is truncated with a marker and the report says so.

use std::collections::BTreeMap;
use std::io::{BufRead, Cursor, Read, Write};
use std::path::{Path, PathBuf};

use launcher_cache::CacheSnapshot;
use launcher_storage::IntegrityReport;
use launcher_utils::{case_fold_key, sanitize_file_name};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::error::DiagnosticsError;
use crate::redact::{DATA_LABEL, Redactor};

/// Schema version written into `manifest.json`.
pub const BUNDLE_FORMAT_VERSION: u32 = 1;

const MANIFEST_NAME: &str = "manifest.json";
const SYSTEM_NAME: &str = "system.json";
const VERSIONS_NAME: &str = "versions.json";
const CONFIG_NAME: &str = "config.json";
const CACHE_NAME: &str = "cache.json";
const LOG_NAME: &str = "logs/launcher.log";
const TRUNCATED_MARKER: &str = "[truncated by diagnostic bundle limits]\n";

/// Hard bounds for one bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleLimits {
    /// Total uncompressed bytes across all entries.
    pub max_total_bytes: u64,
    /// Maximum uncompressed bytes for one entry.
    pub max_entry_bytes: u64,
    /// Maximum number of entries, including the manifest.
    pub max_entries: usize,
    /// Maximum log lines kept.
    pub max_log_lines: usize,
    /// Maximum bytes kept from one log line.
    pub max_log_line_bytes: usize,
    /// Maximum crash reports kept.
    pub max_crash_reports: usize,
}

impl Default for BundleLimits {
    fn default() -> Self {
        Self {
            max_total_bytes: 8 * 1024 * 1024,
            max_entry_bytes: 2 * 1024 * 1024,
            max_entries: 64,
            max_log_lines: 2_000,
            max_log_line_bytes: 8 * 1024,
            max_crash_reports: 10,
        }
    }
}

/// Everything one export needs.
#[derive(Debug, Clone)]
pub struct BundleRequest {
    /// Launcher data root (used for the default log and crash directories).
    pub data_root: PathBuf,
    /// Output ZIP path.
    pub destination: PathBuf,
    /// Launcher version reported by the app crate.
    pub launcher_version: String,
    /// Report timestamp in Unix seconds. Supplied so tests are deterministic.
    pub created_at: i64,
    /// Configuration snapshot; redacted before it is written.
    pub config: Value,
    /// Log files to read; defaults to `<data root>/logs/*.log`.
    pub log_files: Vec<PathBuf>,
    /// Crash report directory; defaults to `<data root>/logs/crash-reports`.
    pub crash_directory: Option<PathBuf>,
    /// Integrity reports to embed.
    pub integrity_reports: Vec<IntegrityReport>,
    /// Database schema version, when the caller has a database open.
    pub db_schema_version: Option<i64>,
    /// Storage schema version (`launcher_storage::CURRENT_SCHEMA_VERSION`).
    pub storage_schema_version: u32,
    /// Bounds.
    pub limits: BundleLimits,
    /// Redactor. Built with the data root and home directory when absent.
    pub redactor: Option<Redactor>,
    /// Optional cache statistics written to `cache.json`.
    pub cache_snapshot: Option<CacheSnapshot>,
}

impl BundleRequest {
    /// Request for a data root and destination with the default log locations.
    pub fn new(
        data_root: impl Into<PathBuf>,
        destination: impl Into<PathBuf>,
        launcher_version: impl Into<String>,
    ) -> Self {
        Self {
            data_root: data_root.into(),
            destination: destination.into(),
            launcher_version: launcher_version.into(),
            created_at: launcher_utils::now_unix(),
            config: Value::Object(Default::default()),
            log_files: Vec::new(),
            crash_directory: None,
            integrity_reports: Vec::new(),
            db_schema_version: None,
            storage_schema_version: launcher_storage::CURRENT_SCHEMA_VERSION,
            limits: BundleLimits::default(),
            redactor: None,
            cache_snapshot: None,
        }
    }

    /// Add a point-in-time cache snapshot as `cache.json`.
    #[must_use]
    pub fn with_cache_snapshot(mut self, snapshot: CacheSnapshot) -> Self {
        self.cache_snapshot = Some(snapshot);
        self
    }

    /// Attach a redacted configuration snapshot.
    #[must_use]
    pub fn with_config(mut self, config: Value) -> Self {
        self.config = config;
        self
    }

    /// Use an explicit log file list.
    #[must_use]
    pub fn with_log_files(mut self, files: Vec<PathBuf>) -> Self {
        self.log_files = files;
        self
    }

    /// Use an explicit crash directory.
    #[must_use]
    pub fn with_crash_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.crash_directory = Some(directory.into());
        self
    }

    /// Embed one more integrity report.
    #[must_use]
    pub fn with_integrity_report(mut self, report: IntegrityReport) -> Self {
        self.integrity_reports.push(report);
        self
    }

    /// Record the database schema version.
    #[must_use]
    pub const fn with_db_schema(mut self, version: i64) -> Self {
        self.db_schema_version = Some(version);
        self
    }

    /// Override the bounds.
    #[must_use]
    pub const fn with_limits(mut self, limits: BundleLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Override the redactor.
    #[must_use]
    pub fn with_redactor(mut self, redactor: Redactor) -> Self {
        self.redactor = Some(redactor);
        self
    }

    /// Pin the report timestamp (tests, reproducible support captures).
    #[must_use]
    pub const fn with_created_at(mut self, created_at: i64) -> Self {
        self.created_at = created_at;
        self
    }
}

/// One file in the archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleEntry {
    /// Archive path.
    pub name: String,
    /// Uncompressed size.
    pub size: u64,
    /// Lowercase SHA-256 of the entry bytes.
    pub sha256: String,
}

/// The `manifest.json` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleManifest {
    /// Bundle schema version.
    pub format_version: u32,
    /// Report time in Unix seconds.
    pub created_at: i64,
    /// Launcher version.
    pub launcher_version: String,
    /// Every non-manifest entry, sorted by name.
    pub entries: Vec<BundleEntry>,
}

/// Result of a successful export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleReport {
    /// Output path.
    pub path: PathBuf,
    /// ZIP size on disk.
    pub bytes: u64,
    /// Manifest entries.
    pub entries: Vec<BundleEntry>,
    /// True when log or crash content was cut to fit the limits.
    pub truncated: bool,
}

/// Export a support bundle.
pub async fn export(request: BundleRequest) -> Result<BundleReport, DiagnosticsError> {
    tokio::task::spawn_blocking(move || build(request))
        .await
        .map_err(|error| DiagnosticsError::invalid("bundle task", error.to_string()))?
}

/// Build the bundle on the current thread. Prefer [`export`] from async code.
pub fn build(request: BundleRequest) -> Result<BundleReport, DiagnosticsError> {
    let redactor = match request.redactor.clone() {
        Some(redactor) => redactor,
        None => Redactor::new()?
            .with_private_path(&request.data_root, DATA_LABEL)
            .with_home(),
    };
    let mut entries = Entries::new(&request);
    entries.add_required(SYSTEM_NAME, system_info(&redactor))?;
    entries.add_required(VERSIONS_NAME, versions_info(&request))?;
    entries.add_required(CONFIG_NAME, config_snapshot(&request, &redactor))?;
    let mut truncated = false;
    if let Some(snapshot) = &request.cache_snapshot {
        entries.add_optional(CACHE_NAME, cache_info(snapshot), &mut truncated);
    }

    for (index, report) in request.integrity_reports.iter().enumerate() {
        let name = format!(
            "integrity/{index:02}-{}.json",
            sanitize_file_name(report.instance.as_str())
        );
        entries.add_required(&name, integrity_snapshot(report, &redactor))?;
    }

    let log_files = resolved_log_files(&request);
    let log_bytes = read_log_tail(&log_files, &request.limits, &redactor, &mut truncated);
    if !log_bytes.is_empty() {
        entries.add_optional(LOG_NAME, log_bytes, &mut truncated);
    }

    let crash_dir = request
        .crash_directory
        .clone()
        .unwrap_or_else(|| request.data_root.join("logs").join("crash-reports"));
    for (name, bytes) in recent_crashes(&crash_dir, &request.limits, &redactor, &mut truncated) {
        entries.add_optional(&name, bytes, &mut truncated);
    }

    let manifest = BundleManifest {
        format_version: BUNDLE_FORMAT_VERSION,
        created_at: request.created_at,
        launcher_version: request.launcher_version.clone(),
        entries: entries.manifest_entries(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    if manifest_bytes.len() as u64 > request.limits.max_entry_bytes {
        return Err(DiagnosticsError::LimitExceeded {
            what: "bundle manifest",
            limit: format!("{} bytes", request.limits.max_entry_bytes),
        });
    }
    entries.add_required(MANIFEST_NAME, manifest_bytes)?;

    let zip = write_zip(entries.files)?;
    if let Some(parent) = request.destination.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| DiagnosticsError::io(parent, error))?;
    }
    launcher_utils::atomic_write(&request.destination, &zip)?;

    Ok(BundleReport {
        path: request.destination,
        bytes: zip.len() as u64,
        entries: manifest.entries,
        truncated,
    })
}

struct Entries<'a> {
    request: &'a BundleRequest,
    files: Vec<(String, Vec<u8>)>,
    total: u64,
}

impl<'a> Entries<'a> {
    fn new(request: &'a BundleRequest) -> Self {
        Self {
            request,
            files: Vec::new(),
            total: 0,
        }
    }

    fn add_required(&mut self, name: &str, bytes: Vec<u8>) -> Result<(), DiagnosticsError> {
        self.insert(name, bytes, false)
    }

    fn add_optional(&mut self, name: &str, bytes: Vec<u8>, truncated: &mut bool) {
        if self.insert(name, bytes, true).is_err() {
            *truncated = true;
        }
    }

    fn insert(
        &mut self,
        name: &str,
        bytes: Vec<u8>,
        optional: bool,
    ) -> Result<(), DiagnosticsError> {
        let size = bytes.len() as u64;
        if size > self.request.limits.max_entry_bytes {
            return Err(DiagnosticsError::LimitExceeded {
                what: "bundle entry",
                limit: format!("{} bytes", self.request.limits.max_entry_bytes),
            });
        }
        if self.total.saturating_add(size) > self.request.limits.max_total_bytes {
            return Err(DiagnosticsError::LimitExceeded {
                what: "bundle",
                limit: format!("{} bytes", self.request.limits.max_total_bytes),
            });
        }
        if self.files.len() + 1 > self.request.limits.max_entries {
            return Err(DiagnosticsError::LimitExceeded {
                what: "bundle entry count",
                limit: format!("{} entries", self.request.limits.max_entries),
            });
        }
        if optional && self.files.iter().any(|(existing, _)| existing == name) {
            return Err(DiagnosticsError::invalid(
                "bundle entry",
                "duplicate archive path",
            ));
        }
        self.total = self.total.saturating_add(size);
        self.files.push((name.to_owned(), bytes));
        Ok(())
    }

    fn manifest_entries(&self) -> Vec<BundleEntry> {
        let mut entries: Vec<_> = self
            .files
            .iter()
            .map(|(name, bytes)| BundleEntry {
                name: name.clone(),
                size: bytes.len() as u64,
                sha256: sha256_hex(bytes),
            })
            .collect();
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        entries
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SystemInfo {
    os: Option<String>,
    os_version: Option<String>,
    kernel_version: Option<String>,
    arch: String,
    cpu_brand: Option<String>,
    cpu_cores: usize,
    total_memory_bytes: u64,
    total_memory_human: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct VersionInfo {
    launcher: String,
    database_schema: Option<i64>,
    storage_schema: u32,
    bundle_format: u32,
}

fn system_info(redactor: &Redactor) -> Vec<u8> {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    system.refresh_cpu_all();
    let cpu_brand = system.cpus().first().map(|cpu| cpu.brand().to_owned());
    let info = SystemInfo {
        os: sysinfo::System::name(),
        os_version: sysinfo::System::os_version(),
        kernel_version: sysinfo::System::kernel_version(),
        arch: sysinfo::System::cpu_arch(),
        cpu_brand,
        cpu_cores: system.cpus().len(),
        total_memory_bytes: system.total_memory(),
        total_memory_human: humansize::format_size(system.total_memory(), humansize::BINARY),
    };
    let text = serde_json::to_string_pretty(&info).unwrap_or_else(|_| "{}".to_owned());
    redactor.redact(&text).into_bytes()
}

fn versions_info(request: &BundleRequest) -> Vec<u8> {
    let info = VersionInfo {
        launcher: request.launcher_version.clone(),
        database_schema: request.db_schema_version,
        storage_schema: request.storage_schema_version,
        bundle_format: BUNDLE_FORMAT_VERSION,
    };
    serde_json::to_vec_pretty(&info).unwrap_or_else(|_| b"{}".to_vec())
}

fn config_snapshot(request: &BundleRequest, redactor: &Redactor) -> Vec<u8> {
    let clean = redactor.redacted_json(&request.config);
    serde_json::to_vec_pretty(&clean).unwrap_or_else(|_| b"{}".to_vec())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CacheNamespaceInfo {
    bytes: u64,
    resources: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CacheInfo {
    instance_id: String,
    captured_at: Option<u64>,
    namespaces: u64,
    resources: u64,
    bytes_tracked: u64,
    expired: u64,
    pending_cleanup: u64,
    gc_runs: u64,
    resources_released: u64,
    bytes_freed: u64,
    active_leases: u64,
    per_namespace: BTreeMap<String, CacheNamespaceInfo>,
}

fn cache_info(snapshot: &CacheSnapshot) -> Vec<u8> {
    let captured_at = snapshot.captured_at.and_then(|time| {
        time.duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|age| age.as_secs())
    });
    let per_namespace = snapshot
        .per_namespace
        .iter()
        .map(|(name, usage)| {
            (
                name.clone(),
                CacheNamespaceInfo {
                    bytes: usage.bytes,
                    resources: usage.resources,
                },
            )
        })
        .collect();
    let info = CacheInfo {
        instance_id: snapshot.instance_id.clone(),
        captured_at,
        namespaces: snapshot.namespaces,
        resources: snapshot.resources,
        bytes_tracked: snapshot.bytes_tracked,
        expired: snapshot.expired,
        pending_cleanup: snapshot.pending_cleanup,
        gc_runs: snapshot.gc_runs,
        resources_released: snapshot.resources_released,
        bytes_freed: snapshot.bytes_freed,
        active_leases: snapshot.active_leases,
        per_namespace,
    };
    serde_json::to_vec_pretty(&info).unwrap_or_else(|_| b"{}".to_vec())
}

fn integrity_snapshot(report: &IntegrityReport, redactor: &Redactor) -> Vec<u8> {
    let mut value = serde_json::to_value(report).unwrap_or(Value::Null);
    redactor.redact_json(&mut value);
    serde_json::to_vec_pretty(&value).unwrap_or_else(|_| b"{}".to_vec())
}

fn resolved_log_files(request: &BundleRequest) -> Vec<PathBuf> {
    if !request.log_files.is_empty() {
        let mut files = request.log_files.clone();
        files.sort();
        return files;
    }
    let directory = request.data_root.join("logs");
    let Ok(read_dir) = std::fs::read_dir(&directory) else {
        return Vec::new();
    };
    let mut files: Vec<_> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| is_regular_file(path))
        .filter(|path| {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            name.ends_with(".log") || name.starts_with("launcher")
        })
        .collect();
    files.sort();
    files
}

fn read_log_tail(
    files: &[PathBuf],
    limits: &BundleLimits,
    redactor: &Redactor,
    truncated: &mut bool,
) -> Vec<u8> {
    if files.is_empty() || limits.max_log_lines == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    for path in files {
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        let reader = std::io::BufReader::new(file);
        for line in reader.lines() {
            let Ok(line) = line else {
                continue;
            };
            let line = truncate_line(&line, limits.max_log_line_bytes, redactor);
            lines.push(line);
            if lines.len() > limits.max_log_lines * 4 {
                lines.drain(..lines.len() - limits.max_log_lines);
            }
        }
    }
    if lines.len() > limits.max_log_lines {
        lines.drain(..lines.len() - limits.max_log_lines);
        *truncated = true;
    }
    let mut output = String::new();
    for line in lines {
        output.push_str(&line);
        output.push('\n');
    }
    let mut bytes = output.into_bytes();
    if bytes.len() as u64 > limits.max_entry_bytes {
        bytes.truncate(limits.max_entry_bytes as usize);
        *truncated = true;
    }
    bytes
}

fn truncate_line(line: &str, max_bytes: usize, redactor: &Redactor) -> String {
    let clean = redactor.redact(line);
    if clean.len() <= max_bytes {
        return clean;
    }
    let mut end = max_bytes;
    while end > 0 && !clean.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} {TRUNCATED_MARKER}", &clean[..end]).replace('\n', " ")
}

fn recent_crashes(
    directory: &Path,
    limits: &BundleLimits,
    redactor: &Redactor,
    truncated: &mut bool,
) -> Vec<(String, Vec<u8>)> {
    if limits.max_crash_reports == 0 {
        return Vec::new();
    }
    let Ok(read_dir) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| is_regular_file(path))
        .filter_map(|path| {
            let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    candidates.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.file_name().cmp(&right.1.file_name()))
    });
    candidates.truncate(limits.max_crash_reports);

    let mut output = Vec::new();
    for (index, (_, path)) in candidates.into_iter().enumerate() {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "crash.txt".to_owned());
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut buffer = Vec::new();
        if file
            .take(limits.max_entry_bytes)
            .read_to_end(&mut buffer)
            .is_err()
        {
            continue;
        }
        if buffer.len() as u64 >= limits.max_entry_bytes {
            *truncated = true;
            buffer.extend_from_slice(TRUNCATED_MARKER.as_bytes());
        }
        let text = String::from_utf8_lossy(&buffer);
        let clean = redactor.redact(&text);
        output.push((
            format!("crashes/{index:02}-{}", sanitize_file_name(&name)),
            clean.into_bytes(),
        ));
    }
    output
}

fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn write_zip(files: Vec<(String, Vec<u8>)>) -> Result<Vec<u8>, DiagnosticsError> {
    let mut files = files;
    // duplicate archive paths are a bug, not something a zip can represent safely
    let mut seen: BTreeMap<String, ()> = BTreeMap::new();
    for (name, _) in &files {
        let key = case_fold_key(name).unwrap_or_else(|_| name.to_lowercase());
        if seen.insert(key, ()).is_some() {
            return Err(DiagnosticsError::invalid(
                "bundle entry",
                format!("duplicate archive path `{name}`"),
            ));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));

    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(6))
        .unix_permissions(0o644)
        .last_modified_time(DateTime::default());
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in files {
        writer.start_file(name, options)?;
        writer
            .write_all(&bytes)
            .map_err(|error| DiagnosticsError::io("bundle zip", error))?;
    }
    let cursor = writer.finish()?;
    Ok(cursor.into_inner())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

/// Read one entry from a bundle. Exposed for tests and support tooling.
pub fn read_bundle_entry(zip: &Path, name: &str) -> Result<Vec<u8>, DiagnosticsError> {
    let file = std::fs::File::open(zip).map_err(|error| DiagnosticsError::io(zip, error))?;
    let mut archive = ZipArchive::new(file)?;
    let mut entry = archive.by_name(name)?;
    let mut bytes = Vec::new();
    entry
        .read_to_end(&mut bytes)
        .map_err(|error| DiagnosticsError::io(zip, error))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_core::InstanceId;
    use launcher_storage::{
        IntegrityCode, IntegrityCounts, IntegrityFinding, RepairAction, Severity,
    };

    fn data_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("logs").join("crash-reports")).expect("logs");
        dir
    }

    fn sample_request(root: &Path, output: &Path) -> BundleRequest {
        BundleRequest::new(root, output, "1.2.3")
            .with_created_at(1_700_000_000)
            .with_db_schema(7)
            .with_config(serde_json::json!({
                "server": {"host": "mc.example.com", "port": 25565},
                "auth": {"access_token": "super-secret-token"},
                "paths": {"data": root.to_string_lossy()}
            }))
    }

    fn sample_integrity(root: &Path) -> IntegrityReport {
        IntegrityReport {
            instance: InstanceId::parse("survival").expect("instance"),
            findings: vec![IntegrityFinding {
                code: IntegrityCode::MissingLibrary,
                severity: Severity::Error,
                action: RepairAction::RedownloadObject,
                path: Some(root.join("storage/libraries/a/b.jar")),
                detail: "file is missing".to_owned(),
            }],
            counts: IntegrityCounts::default(),
        }
    }

    fn read_all(zip: &Path) -> BTreeMap<String, String> {
        let file = std::fs::File::open(zip).expect("zip");
        let mut archive = ZipArchive::new(file).expect("archive");
        let mut out = BTreeMap::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).expect("entry");
            let name = entry.name().expect("entry name").into_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).expect("read");
            out.insert(name, String::from_utf8_lossy(&bytes).into_owned());
        }
        out
    }

    #[test]
    fn bundle_contains_manifest_versions_and_is_redacted() {
        let dir = data_root();
        std::fs::write(
            dir.path().join("logs").join("launcher.log"),
            "started\nAuthorization: Bearer abc.def.ghi\n",
        )
        .expect("log");
        std::fs::write(
            dir.path()
                .join("logs")
                .join("crash-reports")
                .join("crash-1.txt"),
            format!(
                "panic at {}\\secret\\launcher.exe token=raw",
                dir.path().display()
            ),
        )
        .expect("crash");
        let output = dir.path().join("bundle.zip");
        let request =
            sample_request(dir.path(), &output).with_integrity_report(sample_integrity(dir.path()));

        let report = build(request).expect("bundle");
        assert!(report.bytes > 0);
        assert!(report.entries.iter().any(|entry| entry.name == SYSTEM_NAME));
        assert!(
            report
                .entries
                .iter()
                .any(|entry| entry.name == VERSIONS_NAME)
        );
        assert!(report.entries.iter().any(|entry| entry.name == CONFIG_NAME));
        assert!(
            report
                .entries
                .iter()
                .any(|entry| entry.name.starts_with("integrity/"))
        );

        let entries = read_all(&output);
        let manifest: BundleManifest =
            serde_json::from_str(entries.get(MANIFEST_NAME).expect("manifest")).expect("json");
        assert_eq!(manifest.format_version, BUNDLE_FORMAT_VERSION);
        assert_eq!(manifest.created_at, 1_700_000_000);
        for entry in &manifest.entries {
            let bytes = entries.get(&entry.name).expect("entry listed in manifest");
            assert_eq!(entry.size, bytes.len() as u64);
            assert_eq!(entry.sha256, sha256_hex(bytes.as_bytes()));
        }

        let all: String = entries.values().cloned().collect();
        assert!(!all.contains("super-secret-token"));
        assert!(!all.contains("abc.def.ghi"));
        assert!(!all.contains("raw"));
        assert!(all.contains("<data>"));
        assert!(entries[VERSIONS_NAME].contains("\"databaseSchema\": 7"));
    }

    #[test]
    fn export_is_deterministic_and_bounded() {
        let dir = data_root();
        let mut log = String::new();
        for index in 0..500 {
            log.push_str(&format!("line {index} without secrets\n"));
        }
        std::fs::write(dir.path().join("logs").join("launcher.log"), log).expect("log");

        let first = dir.path().join("first.zip");
        let second = dir.path().join("second.zip");
        let limits = BundleLimits {
            max_log_lines: 20,
            max_total_bytes: 64 * 1024,
            max_entry_bytes: 32 * 1024,
            ..BundleLimits::default()
        };
        let first_report =
            build(sample_request(dir.path(), &first).with_limits(limits)).expect("first");
        let second_report =
            build(sample_request(dir.path(), &second).with_limits(limits)).expect("second");
        assert_eq!(first_report.entries, second_report.entries);
        assert!(first_report.truncated);
        assert_eq!(
            std::fs::read(&first).expect("first bytes"),
            std::fs::read(&second).expect("second bytes"),
            "same inputs must produce identical zip bytes"
        );

        let entries = read_all(&first);
        assert!(entries.contains_key(LOG_NAME));
        let lines = entries[LOG_NAME].lines().count();
        assert!(lines <= 20, "kept {lines} log lines");
    }

    #[test]
    fn required_entries_over_the_limit_are_an_error() {
        let dir = data_root();
        let output = dir.path().join("small.zip");
        let request = sample_request(dir.path(), &output).with_limits(BundleLimits {
            max_total_bytes: 32,
            ..BundleLimits::default()
        });
        let error = build(request).expect_err("must not fit");
        assert!(matches!(error, DiagnosticsError::LimitExceeded { .. }));
    }

    #[test]
    fn cache_snapshot_is_written_when_supplied() {
        let dir = data_root();
        let output = dir.path().join("cache.zip");
        let cache = launcher_cache::LauncherCache::open(
            launcher_cache::CacheConfig::for_data_root(dir.path()),
        )
        .expect("cache");
        let snapshot = cache.statistics().expect("snapshot");
        let report = build(sample_request(dir.path(), &output).with_cache_snapshot(snapshot))
            .expect("bundle");
        assert!(report.entries.iter().any(|entry| entry.name == CACHE_NAME));
        let entries = read_all(&output);
        let info: Value = serde_json::from_str(entries.get(CACHE_NAME).expect("cache entry"))
            .expect("cache json");
        assert!(info.get("instanceId").is_some());
        assert!(info.get("perNamespace").is_some());
    }

    #[test]
    fn manifest_hashes_match_entries() {
        let dir = data_root();
        let output = dir.path().join("hashes.zip");
        let report = build(sample_request(dir.path(), &output)).expect("bundle");
        let entries = read_all(&output);
        for entry in &report.entries {
            let bytes = entries.get(&entry.name).expect("entry");
            assert_eq!(entry.sha256, sha256_hex(bytes.as_bytes()));
        }
    }
}
