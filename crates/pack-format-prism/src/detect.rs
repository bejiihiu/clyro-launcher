//! Structural detection for Prism / MultiMC instance archives.
//!
//! The markers are `mmc-pack.json`, `instance.cfg` and a game directory. A nested
//! copy of the markers is a decoy, not the instance root: Prism's own export never
//! wraps the instance in another folder, and treating `<sub>/instance.cfg` as the
//! pack would import the wrong tree. Every observation is recorded.

use std::fs::{self, File};
use std::io::{Cursor, Read, Seek};
use std::path::Path;

use pack_format_api::{DetectionEvidence, DetectionResult, FormatError, FormatKind, ImportInput};
use pack_security::{ArchiveLimits, ArchiveReport, SecurityError, inspect_path, inspect_reader};
use zip::ZipArchive;

use crate::mapping::{GAME_DIR_MULTIMC, GAME_DIR_PRISM, INSTANCE_CFG_FILE, MMC_PACK_FILE};
use crate::wire::{InstanceConfig, MmcPack};

/// Largest document accepted. Real files are kilobytes; the cap stops a hostile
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
    let pack_text = probe_root_file(root, MMC_PACK_FILE, 30, &mut evidence);
    let cfg_text = probe_root_file(root, INSTANCE_CFG_FILE, 25, &mut evidence);
    let game_dir = probe_game_directory(root, &mut evidence);
    if pack_text.is_none() || cfg_text.is_none() || !game_dir {
        note_nested_directory(root, &mut evidence);
    }
    Ok(classify(pack_text, cfg_text, game_dir, evidence, hint))
}

/// Reads one root document and records whether it is usable.
fn probe_root_file(
    root: &Path,
    name: &str,
    weight: u8,
    evidence: &mut Vec<DetectionEvidence>,
) -> Option<String> {
    let path = root.join(name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            evidence.push(DetectionEvidence::neutral(
                "marker.missing",
                format!("{name} is not at the instance root"),
            ));
            return None;
        }
        Err(source) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.unreadable",
                format!("{name} could not be inspected: {source}"),
            ));
            return None;
        }
    };
    if metadata.file_type().is_symlink() {
        evidence.push(DetectionEvidence::neutral(
            "marker.symlink",
            format!("{name} is a symbolic link"),
        ));
        return None;
    }
    if !metadata.is_file() {
        evidence.push(DetectionEvidence::neutral(
            "marker.not_file",
            format!("{name} is not a regular file"),
        ));
        return None;
    }
    if metadata.len() > MAX_DOCUMENT_BYTES {
        evidence.push(DetectionEvidence::neutral(
            "marker.too_large",
            format!("{name} is larger than {MAX_DOCUMENT_BYTES} bytes"),
        ));
        return None;
    }
    match fs::read_to_string(&path) {
        Ok(text) => {
            evidence.push(DetectionEvidence::new(
                "marker.present",
                format!("{name} is at the instance root"),
                weight,
            ));
            Some(match text.strip_prefix('\u{feff}') {
                Some(stripped) => stripped.to_owned(),
                None => text,
            })
        }
        Err(error) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.unreadable",
                format!("{name} could not be read as UTF-8: {error}"),
            ));
            None
        }
    }
}

fn probe_game_directory(root: &Path, evidence: &mut Vec<DetectionEvidence>) -> bool {
    let prism = is_directory(&root.join(GAME_DIR_PRISM));
    let multimc = is_directory(&root.join(GAME_DIR_MULTIMC));
    match (prism, multimc) {
        (true, false) => {
            evidence.push(DetectionEvidence::new(
                "marker.game_dir",
                format!("{GAME_DIR_PRISM}/ is present"),
                20,
            ));
            true
        }
        (false, true) => {
            evidence.push(DetectionEvidence::new(
                "marker.game_dir",
                format!("{GAME_DIR_MULTIMC}/ is present"),
                20,
            ));
            true
        }
        (true, true) => {
            evidence.push(DetectionEvidence::new(
                "marker.game_dir",
                format!("both {GAME_DIR_PRISM}/ and {GAME_DIR_MULTIMC}/ are present"),
                20,
            ));
            true
        }
        (false, false) => {
            evidence.push(DetectionEvidence::neutral(
                "marker.game_dir.missing",
                format!("neither {GAME_DIR_PRISM}/ nor {GAME_DIR_MULTIMC}/ is present"),
            ));
            false
        }
    }
}

fn is_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// Records markers that only exist under a child directory, which is a decoy.
fn note_nested_directory(root: &Path, evidence: &mut Vec<DetectionEvidence>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten().take(64) {
        let path = entry.path();
        if !is_directory(&path) {
            continue;
        }
        if path.join(MMC_PACK_FILE).is_file() || path.join(INSTANCE_CFG_FILE).is_file() {
            evidence.push(DetectionEvidence::neutral(
                "marker.nested",
                format!(
                    "`{}` contains instance markers but is not the archive root",
                    entry.file_name().to_string_lossy()
                ),
            ));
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
    let pack_at_root = has_root_entry(report, MMC_PACK_FILE);
    let cfg_at_root = has_root_entry(report, INSTANCE_CFG_FILE);
    let game_dir = has_game_directory(report);

    record_root_entry(report, MMC_PACK_FILE, pack_at_root, 30, &mut evidence);
    record_root_entry(report, INSTANCE_CFG_FILE, cfg_at_root, 25, &mut evidence);
    if game_dir {
        evidence.push(DetectionEvidence::new(
            "marker.game_dir",
            format!("{GAME_DIR_PRISM}/ or {GAME_DIR_MULTIMC}/ is present"),
            20,
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "marker.game_dir.missing",
            format!("neither {GAME_DIR_PRISM}/ nor {GAME_DIR_MULTIMC}/ is present"),
        ));
    }

    for entry in &report.entries {
        if entry.name != MMC_PACK_FILE && entry.name.ends_with(&format!("/{MMC_PACK_FILE}")) {
            evidence.push(DetectionEvidence::neutral(
                "marker.nested",
                format!("`{}` is not at the archive root and is ignored", entry.name),
            ));
        }
    }

    let pack_text = if pack_at_root {
        read_zip_document(&mut archive, report, MMC_PACK_FILE, &mut evidence)
    } else {
        None
    };
    let cfg_text = if cfg_at_root {
        read_zip_document(&mut archive, report, INSTANCE_CFG_FILE, &mut evidence)
    } else {
        None
    };
    Ok(classify(pack_text, cfg_text, game_dir, evidence, hint))
}

fn record_root_entry(
    report: &ArchiveReport,
    name: &str,
    present: bool,
    weight: u8,
    evidence: &mut Vec<DetectionEvidence>,
) {
    if present {
        evidence.push(DetectionEvidence::new(
            "marker.present",
            format!("{name} is at the archive root"),
            weight,
        ));
    } else if report
        .entries
        .iter()
        .any(|entry| entry.name == name && !entry.is_dir)
    {
        evidence.push(DetectionEvidence::neutral(
            "marker.unreadable",
            format!("{name} is a symlink or encrypted entry"),
        ));
    } else {
        evidence.push(DetectionEvidence::neutral(
            "marker.missing",
            format!("{name} is not at the archive root"),
        ));
    }
}

fn has_root_entry(report: &ArchiveReport, name: &str) -> bool {
    report
        .entries
        .iter()
        .any(|entry| entry.name == name && !entry.is_dir && !entry.symlink && !entry.encrypted)
}

fn has_game_directory(report: &ArchiveReport) -> bool {
    report.entries.iter().any(|entry| {
        !entry.symlink
            && [GAME_DIR_PRISM, GAME_DIR_MULTIMC]
                .iter()
                .any(|dir| entry.name == *dir || entry.name.starts_with(&format!("{dir}/")))
    })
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
        Ok(text) => Some(match text.strip_prefix('\u{feff}') {
            Some(stripped) => stripped.to_owned(),
            None => text,
        }),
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
    pack_text: Option<String>,
    cfg_text: Option<String>,
    game_dir: bool,
    mut evidence: Vec<DetectionEvidence>,
    hint: Option<FormatKind>,
) -> DetectionResult {
    if let Some(hint) = hint {
        evidence.push(DetectionEvidence::neutral(
            "hint.provided",
            format!("caller expected {hint}; structural markers decide"),
        ));
        if hint != FormatKind::Prism {
            evidence.push(DetectionEvidence::neutral(
                "hint.mismatch",
                format!("{hint} hint does not match Prism markers"),
            ));
        }
    }

    let (Some(pack_text), Some(cfg_text)) = (pack_text, cfg_text) else {
        return DetectionResult::unknown(evidence);
    };

    let Ok(pack) = serde_json::from_str::<MmcPack>(&pack_text) else {
        evidence.push(DetectionEvidence::neutral(
            "mmc_pack.invalid",
            format!("{MMC_PACK_FILE} did not parse as a component file"),
        ));
        return DetectionResult::unknown(evidence);
    };
    if pack.format_version != crate::PRISM_FORMAT_VERSION {
        evidence.push(DetectionEvidence::neutral(
            "mmc_pack.version.unsupported",
            format!(
                "{MMC_PACK_FILE} formatVersion {} is not supported",
                pack.format_version
            ),
        ));
        return DetectionResult::unknown(evidence);
    }
    if pack.components.is_empty() {
        evidence.push(DetectionEvidence::neutral(
            "mmc_pack.empty",
            format!("{MMC_PACK_FILE} has no components"),
        ));
        return DetectionResult::unknown(evidence);
    }
    evidence.push(DetectionEvidence::new(
        "mmc_pack.parses",
        format!(
            "{MMC_PACK_FILE} parsed with {} component(s): {}{}",
            pack.components.len(),
            component_summary(&pack),
            if pack.components.len() > 8 {
                format!(", +{} more", pack.components.len() - 8)
            } else {
                String::new()
            }
        ),
        15,
    ));

    let game_component = pack
        .components
        .iter()
        .find(|component| component.uid == crate::mapping::UID_MINECRAFT);
    match game_component {
        Some(component) if !component.version.trim().is_empty() => {
            evidence.push(DetectionEvidence::new(
                "mmc_pack.minecraft",
                format!("targets Minecraft {}", component.version.trim()),
                10,
            ));
        }
        Some(_) => {
            evidence.push(DetectionEvidence::neutral(
                "mmc_pack.minecraft.version.empty",
                format!("{MMC_PACK_FILE} has a net.minecraft component without a version"),
            ));
            return DetectionResult::unknown(evidence);
        }
        None => {
            evidence.push(DetectionEvidence::neutral(
                "mmc_pack.minecraft.missing",
                format!("{MMC_PACK_FILE} has no net.minecraft component"),
            ));
            return DetectionResult::unknown(evidence);
        }
    }

    if let Err(error) = InstanceConfig::parse(&cfg_text) {
        evidence.push(DetectionEvidence::neutral(
            "instance_cfg.invalid",
            format!("{INSTANCE_CFG_FILE} did not parse: {error}"),
        ));
        return DetectionResult::unknown(evidence);
    }

    if game_dir {
        DetectionResult::scored(FormatKind::Prism, evidence)
    } else {
        DetectionResult::unknown(evidence)
    }
}

fn component_summary(pack: &MmcPack) -> String {
    pack.components
        .iter()
        .take(8)
        .map(|component| {
            let version = component.version.trim();
            if version.is_empty() {
                component.uid.clone()
            } else {
                format!("{} {version}", component.uid)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_without_markers_is_unknown() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(temp.path().join(GAME_DIR_PRISM)).expect("game dir");
        let result = detect_directory(temp.path(), None).expect("detect");
        assert_eq!(result.format, FormatKind::Unknown);
        assert_eq!(result.confidence, 0.0);
    }

    #[test]
    fn nested_markers_are_reported_as_a_decoy() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nested = temp.path().join("wrapped");
        fs::create_dir_all(nested.join(GAME_DIR_PRISM)).expect("nested game dir");
        fs::write(nested.join(MMC_PACK_FILE), "{}").expect("pack");
        fs::write(nested.join(INSTANCE_CFG_FILE), "name=x\n").expect("cfg");
        let result = detect_directory(temp.path(), None).expect("detect");
        assert_eq!(result.format, FormatKind::Unknown);
        assert!(result.evidence("marker.nested").is_some());
    }
}
