//! Structural detection for a packwiz project.
//!
//! A packwiz pack is a directory or ZIP with `pack.toml` and `index.toml` at the
//! root, and `pack.toml` must look like the format: a `pack-format` string with
//! the `packwiz:` prefix, an `[index]` table and a `[versions]` table with
//! `minecraft`. That is enough to separate it from the native `pack.toml`, which
//! has `schema_version` and `[game]` instead.

use std::fs::{self, File};
use std::io::{Cursor, Read, Seek};
use std::path::Path;

use pack_format_api::{DetectionEvidence, DetectionResult, FormatError, FormatKind, ImportInput};
use pack_security::{ArchiveLimits, ArchiveReport, SecurityError, inspect_path, inspect_reader};
use zip::ZipArchive;

use crate::wire::parse_pack;
use crate::{INDEX_FILE, PACK_FILE, PACK_FORMAT_PREFIX, SUPPORTED_PACK_MAJOR};

/// Largest document accepted during detection. Real files are kilobytes.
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
    let pack = read_root_document(root, PACK_FILE, &mut evidence)?;
    let index_present = root_document_exists(root, INDEX_FILE, &mut evidence)?;
    Ok(classify(pack, index_present, evidence, hint))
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
        25,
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
                format!("{name} could not be read as UTF-8: {error}"),
            ));
            Ok(None)
        }
    }
}

fn root_document_exists(
    root: &Path,
    name: &str,
    evidence: &mut Vec<DetectionEvidence>,
) -> Result<bool, FormatError> {
    let path = root.join(name);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                evidence.push(DetectionEvidence::neutral(
                    "marker.not_file",
                    format!("{name} is not a regular file"),
                ));
                Ok(false)
            } else {
                evidence.push(DetectionEvidence::new(
                    "marker.index",
                    format!("{name} is at the pack root"),
                    20,
                ));
                Ok(true)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            evidence.push(DetectionEvidence::neutral(
                "marker.index_missing",
                format!("{name} is not at the pack root"),
            ));
            Ok(false)
        }
        Err(source) => Err(FormatError::Io { path, source }),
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
    let pack_at_root = has_root_entry(report, PACK_FILE);
    let index_at_root = has_root_entry(report, INDEX_FILE);

    if pack_at_root {
        evidence.push(DetectionEvidence::new(
            "marker.present",
            format!("{PACK_FILE} is at the archive root"),
            25,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "marker.missing",
            format!("{PACK_FILE} is not at the archive root"),
        ));
    }
    if index_at_root {
        evidence.push(DetectionEvidence::new(
            "marker.index",
            format!("{INDEX_FILE} is at the archive root"),
            20,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "marker.index_missing",
            format!("{INDEX_FILE} is not at the archive root"),
        ));
    }

    let pack = if pack_at_root {
        read_zip_document(&mut archive, report, PACK_FILE, &mut evidence)
    } else {
        None
    };
    Ok(classify(pack, index_at_root, evidence, hint))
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
    pack: Option<String>,
    index_present: bool,
    mut evidence: Vec<DetectionEvidence>,
    hint: Option<FormatKind>,
) -> DetectionResult {
    if let Some(hint) = hint {
        evidence.push(DetectionEvidence::neutral(
            "hint.provided",
            format!("caller expected {hint}; structural markers decide"),
        ));
        if hint != FormatKind::Packwiz {
            evidence.push(DetectionEvidence::neutral(
                "hint.mismatch",
                format!("{hint} hint does not match packwiz markers"),
            ));
        }
    }

    let Some(text) = pack else {
        return DetectionResult::unknown(evidence);
    };
    let Ok(parsed) = parse_pack(PACK_FILE, &text) else {
        evidence.push(DetectionEvidence::neutral(
            "pack.invalid",
            format!("{PACK_FILE} did not parse as TOML packwiz metadata"),
        ));
        return DetectionResult::unknown(evidence);
    };

    evidence.push(DetectionEvidence::new(
        "pack.parses",
        format!("{PACK_FILE} parsed"),
        10,
    ));

    let version_ok = pack_format_supported(&parsed.pack_format);
    if version_ok {
        evidence.push(DetectionEvidence::new(
            "pack.format",
            format!("pack-format `{}`", parsed.pack_format),
            15,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "pack.format.unsupported",
            format!("pack-format `{}` is not packwiz:1.x", parsed.pack_format),
        ));
    }

    let game_ok = !parsed.versions.minecraft.trim().is_empty();
    if game_ok {
        evidence.push(DetectionEvidence::new(
            "pack.versions",
            format!("minecraft {}", parsed.versions.minecraft),
            10,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "pack.versions.missing",
            "versions.minecraft is empty",
        ));
    }

    if index_present {
        evidence.push(DetectionEvidence::new(
            "index.present",
            format!("{INDEX_FILE} is present"),
            10,
        ));
    }
    let index_declared = !parsed.index.file.trim().is_empty()
        && !parsed.index.hash_format.trim().is_empty()
        && !parsed.index.hash.trim().is_empty();
    if index_declared {
        evidence.push(DetectionEvidence::new(
            "index.declared",
            format!(
                "index.file is `{}` with a {} hash",
                parsed.index.file, parsed.index.hash_format
            ),
            10,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "index.declared.missing",
            "index.file/hash-format/hash must all be present",
        ));
    }

    if version_ok && game_ok && index_present && index_declared {
        DetectionResult::scored(FormatKind::Packwiz, evidence)
    } else {
        DetectionResult::unknown(evidence)
    }
}

fn pack_format_supported(value: &str) -> bool {
    let Some(version) = value.trim().strip_prefix(PACK_FORMAT_PREFIX) else {
        return false;
    };
    semver::Version::parse(version)
        .map(|version| version.major <= SUPPORTED_PACK_MAJOR)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_format_gate_accepts_1x_and_rejects_future() {
        assert!(pack_format_supported("packwiz:1.0.0"));
        assert!(pack_format_supported("packwiz:1.1.0"));
        assert!(!pack_format_supported("packwiz:2.0.0"));
        assert!(!pack_format_supported("mrpack:1.0.0"));
        assert!(!pack_format_supported("packwiz:not-semver"));
    }
}
