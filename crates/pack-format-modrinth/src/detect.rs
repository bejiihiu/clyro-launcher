//! Structural detection for `.mrpack`.
//!
//! The format is a ZIP with `modrinth.index.json` at the root. A nested index is
//! not the same thing, and an index that does not parse, targets another game or
//! uses an unknown format version must not be reported as confident. The probe
//! records every observation so the caller can explain the classification.

use std::fs::{self, File};
use std::io::{Cursor, Read, Seek};
use std::path::Path;

use pack_format_api::{DetectionEvidence, DetectionResult, FormatError, FormatKind, ImportInput};
use pack_security::{ArchiveLimits, ArchiveReport, SecurityError, inspect_path, inspect_reader};
use zip::ZipArchive;

use crate::index::{GAME_MINECRAFT, INDEX_FILE, SUPPORTED_FORMAT_VERSION};

/// Largest index accepted. Real indexes are kilobytes; the cap stops a hostile
/// archive from making the reader allocate gigabytes.
pub(crate) const MAX_DOCUMENT_BYTES: u64 = 8 * 1024 * 1024;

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
    let index = read_root_document(root, &mut evidence)?;
    Ok(classify(index, evidence, hint))
}

fn read_root_document(
    root: &Path,
    evidence: &mut Vec<DetectionEvidence>,
) -> Result<Option<String>, FormatError> {
    let path = root.join(INDEX_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            evidence.push(DetectionEvidence::neutral(
                "marker.missing",
                format!("{INDEX_FILE} is not at the pack root"),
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
            format!("{INDEX_FILE} is a symbolic link"),
        ));
        return Ok(None);
    }
    if !metadata.is_file() {
        evidence.push(DetectionEvidence::neutral(
            "marker.not_file",
            format!("{INDEX_FILE} is not a regular file"),
        ));
        return Ok(None);
    }

    evidence.push(DetectionEvidence::new(
        "marker.present",
        format!("{INDEX_FILE} is at the pack root"),
        50,
    ));
    if metadata.len() > MAX_DOCUMENT_BYTES {
        evidence.push(DetectionEvidence::neutral(
            "marker.too_large",
            format!("{INDEX_FILE} is larger than {MAX_DOCUMENT_BYTES} bytes"),
        ));
        return Ok(None);
    }
    match fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(error) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.unreadable",
                format!("{INDEX_FILE} could not be read as UTF-8: {error}"),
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
    let at_root = has_root_entry(report, INDEX_FILE);

    if at_root {
        evidence.push(DetectionEvidence::new(
            "marker.present",
            format!("{INDEX_FILE} is at the archive root"),
            50,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "marker.missing",
            format!("{INDEX_FILE} is not at the archive root"),
        ));
    }

    for entry in &report.entries {
        if entry.name != INDEX_FILE && entry.name.ends_with(&format!("/{INDEX_FILE}")) {
            evidence.push(DetectionEvidence::neutral(
                "marker.nested",
                format!("`{}` is not at the archive root and is ignored", entry.name),
            ));
        }
    }

    let index = if at_root {
        read_zip_document(&mut archive, report, &mut evidence)
    } else {
        None
    };
    Ok(classify(index, evidence, hint))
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
    evidence: &mut Vec<DetectionEvidence>,
) -> Option<String> {
    let declared = report
        .entries
        .iter()
        .find(|entry| entry.name == INDEX_FILE)?
        .size;
    if declared > MAX_DOCUMENT_BYTES {
        evidence.push(DetectionEvidence::neutral(
            "marker.too_large",
            format!("{INDEX_FILE} declares {declared} bytes, over the {MAX_DOCUMENT_BYTES} cap"),
        ));
        return None;
    }

    let entry = match archive.by_name(INDEX_FILE) {
        Ok(entry) => entry,
        Err(error) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.unreadable",
                format!("{INDEX_FILE} could not be opened: {error}"),
            ));
            return None;
        }
    };
    let mut buffer = Vec::new();
    if let Err(error) = entry.take(MAX_DOCUMENT_BYTES + 1).read_to_end(&mut buffer) {
        evidence.push(DetectionEvidence::neutral(
            "marker.unreadable",
            format!("{INDEX_FILE} could not be read: {error}"),
        ));
        return None;
    }
    if buffer.len() as u64 > MAX_DOCUMENT_BYTES {
        evidence.push(DetectionEvidence::neutral(
            "marker.too_large",
            format!("{INDEX_FILE} produced more than {MAX_DOCUMENT_BYTES} bytes"),
        ));
        return None;
    }
    match String::from_utf8(buffer) {
        Ok(text) => Some(text),
        Err(_) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.unreadable",
                format!("{INDEX_FILE} is not valid UTF-8"),
            ));
            None
        }
    }
}

fn classify(
    index: Option<String>,
    mut evidence: Vec<DetectionEvidence>,
    hint: Option<FormatKind>,
) -> DetectionResult {
    if let Some(hint) = hint {
        evidence.push(DetectionEvidence::neutral(
            "hint.provided",
            format!("caller expected {hint}; structural markers decide"),
        ));
        if hint != FormatKind::Modrinth {
            evidence.push(DetectionEvidence::neutral(
                "hint.mismatch",
                format!("{hint} hint does not match mrpack markers"),
            ));
        }
    }

    let Some(text) = index else {
        return DetectionResult::unknown(evidence);
    };
    let Ok(parsed) = serde_json::from_str::<crate::index::MrpackIndex>(&text) else {
        evidence.push(DetectionEvidence::neutral(
            "index.invalid",
            format!("{INDEX_FILE} did not parse as JSON"),
        ));
        return DetectionResult::unknown(evidence);
    };

    let version_ok = parsed.format_version == SUPPORTED_FORMAT_VERSION;
    let game_ok = parsed.game == GAME_MINECRAFT;
    evidence.push(DetectionEvidence::new(
        "index.parses",
        format!("{INDEX_FILE} parsed"),
        15,
    ));
    if version_ok {
        evidence.push(DetectionEvidence::new(
            "index.format_version",
            format!("formatVersion {SUPPORTED_FORMAT_VERSION}"),
            15,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "index.format_version.unsupported",
            format!("formatVersion {} is not supported", parsed.format_version),
        ));
    }
    if game_ok {
        evidence.push(DetectionEvidence::new(
            "index.game",
            "game is minecraft",
            10,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "index.game.unsupported",
            format!("game `{}` is not minecraft", parsed.game),
        ));
    }
    if !parsed.files.is_empty() {
        evidence.push(DetectionEvidence::new(
            "index.files",
            format!("{} file entries", parsed.files.len()),
            5,
        ));
    }
    if !parsed.dependencies.is_empty() {
        evidence.push(DetectionEvidence::new(
            "index.dependencies",
            format!("{} dependency entries", parsed.dependencies.len()),
            5,
        ));
    }

    if version_ok && game_ok {
        DetectionResult::scored(FormatKind::Modrinth, evidence)
    } else {
        DetectionResult::unknown(evidence)
    }
}
