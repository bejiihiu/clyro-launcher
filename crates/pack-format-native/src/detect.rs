//! Structural detection for the native format.
//!
//! Native is exactly two root files: `pack.toml` and `pack.lock.json`. Seeing one
//! of them is not enough (Packwiz also uses a `pack.toml`), and a copy under a
//! subdirectory is not the same thing at all. The probe therefore checks the root
//! of the container and parses both documents, recording every observation.

use std::fs::{self, File};
use std::io::{Cursor, Read, Seek};
use std::path::Path;

use pack_core::io as pack_io;
use pack_format_api::{DetectionEvidence, DetectionResult, FormatError, FormatKind, ImportInput};
use pack_security::{ArchiveLimits, ArchiveReport, SecurityError, inspect_path, inspect_reader};
use zip::ZipArchive;

use crate::{LOCK_FILE, MANIFEST_FILE, MAX_DOCUMENT_BYTES};

pub(crate) fn detect_blocking(input: &ImportInput) -> Result<DetectionResult, FormatError> {
    let limits = input.effective_limits();
    if let Some(bytes) = &input.bytes {
        return detect_bytes(bytes, &limits, input.hint);
    }

    let metadata = fs::symlink_metadata(&input.path).map_err(|source| FormatError::Io {
        path: input.path.clone(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Ok(DetectionResult::unknown(vec![DetectionEvidence::neutral(
            "input.symlink",
            format!("{} is a symbolic link", input.path.display()),
        )]));
    }
    if metadata.is_dir() {
        detect_directory(&input.path, input.hint)
    } else if metadata.is_file() {
        detect_archive_file(&input.path, &limits, input.hint)
    } else {
        Err(FormatError::InvalidInput {
            detail: format!(
                "{} is neither a directory nor a regular file",
                input.path.display()
            ),
        })
    }
}

fn detect_directory(root: &Path, hint: Option<FormatKind>) -> Result<DetectionResult, FormatError> {
    let mut evidence = Vec::new();
    let manifest = read_root_document(root, MANIFEST_FILE, &mut evidence)?;
    let lock = read_root_document(root, LOCK_FILE, &mut evidence)?;
    Ok(classify(manifest, lock, evidence, hint))
}

fn read_root_document(
    root: &Path,
    name: &str,
    evidence: &mut Vec<DetectionEvidence>,
) -> Result<Option<String>, FormatError> {
    let path = root.join(name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            evidence.push(DetectionEvidence::neutral(
                "marker.missing",
                format!("{name} is not at the pack root"),
            ));
            return Ok(None);
        }
        Err(source) => {
            return Err(FormatError::Io {
                path: path.clone(),
                source,
            });
        }
    };

    if metadata.file_type().is_symlink() {
        evidence.push(DetectionEvidence::neutral(
            "marker.symlink",
            format!("{name} is a symbolic link"),
        ));
        return Ok(None);
    }
    if !metadata.is_file() {
        evidence.push(DetectionEvidence::neutral(
            "marker.not_file",
            format!("{name} is not a regular file"),
        ));
        return Ok(None);
    }

    evidence.push(DetectionEvidence::new(
        "marker.present",
        format!("{name} is at the pack root"),
        35,
    ));

    if metadata.len() > MAX_DOCUMENT_BYTES {
        evidence.push(DetectionEvidence::neutral(
            "marker.too_large",
            format!("{name} is larger than {MAX_DOCUMENT_BYTES} bytes"),
        ));
        return Ok(None);
    }

    match fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(error) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.unreadable",
                format!("{name} could not be read as UTF-8 text: {error}"),
            ));
            Ok(None)
        }
    }
}

fn detect_archive_file(
    path: &Path,
    limits: &ArchiveLimits,
    hint: Option<FormatKind>,
) -> Result<DetectionResult, FormatError> {
    let report = match inspect_path(path, limits) {
        Ok(report) => report,
        Err(SecurityError::Zip { .. }) => {
            return Ok(DetectionResult::unknown(vec![DetectionEvidence::neutral(
                "archive.not_zip",
                format!("{} is not a readable ZIP archive", path.display()),
            )]));
        }
        Err(error) => return Err(error.into()),
    };

    let file = File::open(path).map_err(|source| FormatError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let archive = ZipArchive::new(file).map_err(|error| FormatError::Archive {
        detail: format!("could not reopen {}: {error}", path.display()),
    })?;
    inspect_zip(archive, &report, hint)
}

fn detect_bytes(
    bytes: &[u8],
    limits: &ArchiveLimits,
    hint: Option<FormatKind>,
) -> Result<DetectionResult, FormatError> {
    let report = match inspect_reader(Cursor::new(bytes), limits) {
        Ok(report) => report,
        Err(SecurityError::Zip { .. }) => {
            return Ok(DetectionResult::unknown(vec![DetectionEvidence::neutral(
                "archive.not_zip",
                "input bytes are not a readable ZIP archive",
            )]));
        }
        Err(error) => return Err(error.into()),
    };

    let archive = ZipArchive::new(Cursor::new(bytes)).map_err(|error| FormatError::Archive {
        detail: format!("could not reopen input bytes: {error}"),
    })?;
    inspect_zip(archive, &report, hint)
}

fn inspect_zip<R: Read + Seek>(
    mut archive: ZipArchive<R>,
    report: &ArchiveReport,
    hint: Option<FormatKind>,
) -> Result<DetectionResult, FormatError> {
    let mut evidence = Vec::new();

    let manifest_at_root = has_root_entry(report, MANIFEST_FILE);
    let lock_at_root = has_root_entry(report, LOCK_FILE);

    for name in [MANIFEST_FILE, LOCK_FILE] {
        if has_root_entry(report, name) {
            evidence.push(DetectionEvidence::new(
                "marker.present",
                format!("{name} is at the archive root"),
                35,
            ));
        } else {
            evidence.push(DetectionEvidence::neutral(
                "marker.missing",
                format!("{name} is not at the archive root"),
            ));
        }
    }

    let nested: Vec<&str> = report
        .entries
        .iter()
        .filter(|entry| {
            entry.name != MANIFEST_FILE
                && entry.name != LOCK_FILE
                && (entry.name.ends_with("/pack.toml") || entry.name.ends_with("/pack.lock.json"))
        })
        .map(|entry| entry.name.as_str())
        .collect();
    for name in nested {
        evidence.push(DetectionEvidence::neutral(
            "marker.nested",
            format!("`{name}` is not at the archive root and is ignored"),
        ));
    }

    let manifest = if manifest_at_root {
        read_zip_document(&mut archive, report, MANIFEST_FILE, &mut evidence)
    } else {
        None
    };
    let lock = if lock_at_root {
        read_zip_document(&mut archive, report, LOCK_FILE, &mut evidence)
    } else {
        None
    };

    Ok(classify(manifest, lock, evidence, hint))
}

fn has_root_entry(report: &ArchiveReport, name: &str) -> bool {
    report
        .entries
        .iter()
        .any(|entry| entry.name == name && !entry.is_dir && !entry.symlink && !entry.encrypted)
}

fn read_zip_document<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    report: &ArchiveReport,
    name: &str,
    evidence: &mut Vec<DetectionEvidence>,
) -> Option<String> {
    let declared = report.entries.iter().find(|entry| entry.name == name)?.size;
    if declared > MAX_DOCUMENT_BYTES {
        evidence.push(DetectionEvidence::neutral(
            "marker.too_large",
            format!("{name} declares {declared} bytes, over the {MAX_DOCUMENT_BYTES} cap"),
        ));
        return None;
    }

    let entry = match archive.by_name(name) {
        Ok(entry) => entry,
        Err(error) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.unreadable",
                format!("{name} could not be opened: {error}"),
            ));
            return None;
        }
    };
    let mut buffer = Vec::new();
    if let Err(error) = entry.take(MAX_DOCUMENT_BYTES + 1).read_to_end(&mut buffer) {
        evidence.push(DetectionEvidence::neutral(
            "marker.unreadable",
            format!("{name} could not be read: {error}"),
        ));
        return None;
    }
    if buffer.len() as u64 > MAX_DOCUMENT_BYTES {
        evidence.push(DetectionEvidence::neutral(
            "marker.too_large",
            format!("{name} produced more than {MAX_DOCUMENT_BYTES} bytes"),
        ));
        return None;
    }

    match String::from_utf8(buffer) {
        Ok(text) => Some(text),
        Err(_) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.unreadable",
                format!("{name} is not valid UTF-8"),
            ));
            None
        }
    }
}

fn classify(
    manifest: Option<String>,
    lock: Option<String>,
    mut evidence: Vec<DetectionEvidence>,
    hint: Option<FormatKind>,
) -> DetectionResult {
    if let Some(hint) = hint {
        evidence.push(DetectionEvidence::neutral(
            "hint.provided",
            format!("caller expected {hint}; structural markers decide"),
        ));
        if hint != FormatKind::Native {
            evidence.push(DetectionEvidence::neutral(
                "hint.mismatch",
                format!("{hint} hint does not match native markers"),
            ));
        }
    }

    let manifest_present = manifest.is_some();
    let lock_present = lock.is_some();

    if let Some(text) = manifest {
        match pack_io::parse_manifest(&text) {
            Ok(_) => evidence.push(DetectionEvidence::new(
                "manifest.parses",
                format!("{MANIFEST_FILE} parsed as a pack manifest"),
                15,
            )),
            Err(error) => evidence.push(DetectionEvidence::neutral(
                "manifest.invalid",
                format!("{MANIFEST_FILE} did not parse: {error}"),
            )),
        }
    }
    if let Some(text) = lock {
        match pack_io::parse_lock(&text) {
            Ok(_) => evidence.push(DetectionEvidence::new(
                "lock.parses",
                format!("{LOCK_FILE} parsed as a pack lock"),
                15,
            )),
            Err(error) => evidence.push(DetectionEvidence::neutral(
                "lock.invalid",
                format!("{LOCK_FILE} did not parse: {error}"),
            )),
        }
    }

    if manifest_present && lock_present {
        DetectionResult::scored(FormatKind::Native, evidence)
    } else {
        DetectionResult::unknown(evidence)
    }
}
