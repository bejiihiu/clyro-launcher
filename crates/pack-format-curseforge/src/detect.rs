//! Structural detection for CurseForge packs.
//!
//! The format is a ZIP with `manifest.json` at the root whose `manifestType` is
//! `minecraftModpack`. A nested manifest is not the same thing, and a manifest that
//! does not parse or targets another format/version must not be reported as
//! confident. Every observation is recorded so the caller can explain the result.

use std::fs::{self, File};
use std::io::{Cursor, Read, Seek};
use std::path::Path;

use pack_format_api::{DetectionEvidence, DetectionResult, FormatError, FormatKind, ImportInput};
use pack_security::{ArchiveLimits, ArchiveReport, SecurityError, inspect_path, inspect_reader};
use zip::ZipArchive;

use crate::manifest::{
    CurseForgeManifest, MANIFEST_FILE, MANIFEST_TYPE, SUPPORTED_MANIFEST_VERSION,
};

/// Largest manifest accepted. Real manifests are kilobytes; the cap stops a
/// hostile archive from making the reader allocate gigabytes.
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
    let manifest = read_root_document(root, &mut evidence)?;
    Ok(classify(manifest, evidence, hint))
}

fn read_root_document(
    root: &Path,
    evidence: &mut Vec<DetectionEvidence>,
) -> Result<Option<String>, FormatError> {
    let path = root.join(MANIFEST_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            evidence.push(DetectionEvidence::neutral(
                "marker.missing",
                format!("{MANIFEST_FILE} is not at the pack root"),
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
            format!("{MANIFEST_FILE} is a symbolic link"),
        ));
        return Ok(None);
    }
    if !metadata.is_file() {
        evidence.push(DetectionEvidence::neutral(
            "marker.not_file",
            format!("{MANIFEST_FILE} is not a regular file"),
        ));
        return Ok(None);
    }

    evidence.push(DetectionEvidence::new(
        "marker.present",
        format!("{MANIFEST_FILE} is at the pack root"),
        50,
    ));
    if metadata.len() > MAX_DOCUMENT_BYTES {
        evidence.push(DetectionEvidence::neutral(
            "marker.too_large",
            format!("{MANIFEST_FILE} is larger than {MAX_DOCUMENT_BYTES} bytes"),
        ));
        return Ok(None);
    }
    match fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(error) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.unreadable",
                format!("{MANIFEST_FILE} could not be read as UTF-8: {error}"),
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
    let at_root = has_root_entry(report, MANIFEST_FILE);

    if at_root {
        evidence.push(DetectionEvidence::new(
            "marker.present",
            format!("{MANIFEST_FILE} is at the archive root"),
            50,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "marker.missing",
            format!("{MANIFEST_FILE} is not at the archive root"),
        ));
    }

    for entry in &report.entries {
        if entry.name != MANIFEST_FILE && entry.name.ends_with(&format!("/{MANIFEST_FILE}")) {
            evidence.push(DetectionEvidence::neutral(
                "marker.nested",
                format!("`{}` is not at the archive root and is ignored", entry.name),
            ));
        }
    }

    let manifest = if at_root {
        read_zip_document(&mut archive, report, &mut evidence)
    } else {
        None
    };
    Ok(classify(manifest, evidence, hint))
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
        .find(|entry| entry.name == MANIFEST_FILE)?
        .size;
    if declared > MAX_DOCUMENT_BYTES {
        evidence.push(DetectionEvidence::neutral(
            "marker.too_large",
            format!("{MANIFEST_FILE} declares {declared} bytes, over the {MAX_DOCUMENT_BYTES} cap"),
        ));
        return None;
    }

    let entry = match archive.by_name(MANIFEST_FILE) {
        Ok(entry) => entry,
        Err(error) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.unreadable",
                format!("{MANIFEST_FILE} could not be opened: {error}"),
            ));
            return None;
        }
    };
    let mut buffer = Vec::new();
    if let Err(error) = entry.take(MAX_DOCUMENT_BYTES + 1).read_to_end(&mut buffer) {
        evidence.push(DetectionEvidence::neutral(
            "marker.unreadable",
            format!("{MANIFEST_FILE} could not be read: {error}"),
        ));
        return None;
    }
    if buffer.len() as u64 > MAX_DOCUMENT_BYTES {
        evidence.push(DetectionEvidence::neutral(
            "marker.too_large",
            format!("{MANIFEST_FILE} produced more than {MAX_DOCUMENT_BYTES} bytes"),
        ));
        return None;
    }
    match String::from_utf8(buffer) {
        Ok(text) => Some(text),
        Err(_) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.unreadable",
                format!("{MANIFEST_FILE} is not valid UTF-8"),
            ));
            None
        }
    }
}

fn classify(
    manifest: Option<String>,
    mut evidence: Vec<DetectionEvidence>,
    hint: Option<FormatKind>,
) -> DetectionResult {
    if let Some(hint) = hint {
        evidence.push(DetectionEvidence::neutral(
            "hint.provided",
            format!("caller expected {hint}; structural markers decide"),
        ));
        if hint != FormatKind::CurseForge {
            evidence.push(DetectionEvidence::neutral(
                "hint.mismatch",
                format!("{hint} hint does not match CurseForge markers"),
            ));
        }
    }

    let Some(text) = manifest else {
        return DetectionResult::unknown(evidence);
    };
    let Ok(parsed) = serde_json::from_str::<CurseForgeManifest>(&text) else {
        evidence.push(DetectionEvidence::neutral(
            "manifest.invalid",
            format!("{MANIFEST_FILE} did not parse as a CurseForge manifest"),
        ));
        return DetectionResult::unknown(evidence);
    };

    let type_ok = parsed.manifest_type == MANIFEST_TYPE;
    let version_ok = parsed.manifest_version == SUPPORTED_MANIFEST_VERSION;
    let name_ok = !parsed.name.trim().is_empty();
    let game_ok = !parsed.minecraft.version.trim().is_empty();

    evidence.push(DetectionEvidence::new(
        "manifest.parses",
        format!("{MANIFEST_FILE} parsed"),
        15,
    ));
    if type_ok {
        evidence.push(DetectionEvidence::new(
            "manifest.type",
            format!("manifestType is {MANIFEST_TYPE}"),
            20,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "manifest.type.unsupported",
            format!(
                "manifestType `{}` is not {MANIFEST_TYPE}",
                parsed.manifest_type
            ),
        ));
    }
    if version_ok {
        evidence.push(DetectionEvidence::new(
            "manifest.version",
            format!("manifestVersion {SUPPORTED_MANIFEST_VERSION}"),
            10,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "manifest.version.unsupported",
            format!(
                "manifestVersion {} is not supported",
                parsed.manifest_version
            ),
        ));
    }
    if name_ok {
        evidence.push(DetectionEvidence::new(
            "manifest.name",
            "pack name is present",
            5,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "manifest.name.empty",
            "pack name is empty",
        ));
    }
    if game_ok {
        evidence.push(DetectionEvidence::new(
            "manifest.minecraft",
            format!("targets Minecraft {}", parsed.minecraft.version),
            5,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "manifest.minecraft.empty",
            "minecraft.version is empty",
        ));
    }
    if !parsed.files.is_empty() {
        evidence.push(DetectionEvidence::new(
            "manifest.files",
            format!("{} file entries", parsed.files.len()),
            5,
        ));
    }

    if type_ok && version_ok && name_ok && game_ok {
        DetectionResult::scored(FormatKind::CurseForge, evidence)
    } else {
        DetectionResult::unknown(evidence)
    }
}
