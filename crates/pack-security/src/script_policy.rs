//! Script detection and consent gating.
//!
//! A pack may legitimately ship `install.sh` or a Windows helper. It may also
//! ship one that deletes the user's home directory. The launcher's answer is
//! the same either way: never execute it, say exactly which file it is, show a
//! bounded preview with credential-looking lines redacted, and require an
//! explicit choice from the user.
//!
//! Nothing in this crate can spawn a process; this module only classifies and
//! previews. Scripts are found by extension, by well-known installer file
//! names, or by a `#!` line for extensionless files.

use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::Path;

use walkdir::WalkDir;

use crate::SecurityError;
use crate::archive::{ArchiveLimits, PackArchive, ZipPackArchive};

/// Default preview budget in bytes.
pub const DEFAULT_PREVIEW_BYTES: usize = 4096;
/// Default preview budget in lines.
pub const DEFAULT_PREVIEW_LINES: usize = 60;
/// Default cap on scripts returned from one scan.
pub const DEFAULT_MAX_FILES: usize = 64;

const SHELL_EXTENSIONS: &[&str] = &[
    "sh", "bash", "zsh", "ksh", "fish", "csh", "tcsh", "command", "run",
];
const BATCH_EXTENSIONS: &[&str] = &["bat", "cmd"];
const POWERSHELL_EXTENSIONS: &[&str] = &["ps1", "psm1", "psd1"];
const INSTALLER_EXTENSIONS: &[&str] = &[
    "nsi", "nsh", "iss", "inf", "reg", "vbs", "vbe", "wsf", "wsh",
];
const INSTALLER_NAMES: &[&str] = &["install", "setup", "uninstall", "preinstall", "postinstall"];

const SECRET_MARKERS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "api-key",
    "apikey",
    "authorization",
    "bearer ",
    "-----begin",
];

/// What kind of script a file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ScriptKind {
    /// POSIX shell (`.sh`, `.bash`, ...) or a `#!` line with no better match.
    Shell,
    /// Windows batch (`.bat`, `.cmd`).
    Batch,
    /// PowerShell (`.ps1`, `.psm1`, `.psd1`, `pwsh` shebang).
    PowerShell,
    /// Installer definition or Windows host script (NSIS, Inno, VBS, ...).
    Installer,
}

impl ScriptKind {
    /// Short lowercase name for logs and UI.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::Batch => "batch",
            Self::PowerShell => "powershell",
            Self::Installer => "installer",
        }
    }
}

/// How much permission a script needs. There is deliberately only one value:
/// pack scripts are never implicitly runnable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConsentRequirement {
    /// The user must explicitly approve this script before anything acts on it.
    RequiresExplicitConsent,
}

/// A bounded, redacted look at a script's contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptPreview {
    /// Sanitized text, at most the configured byte and line budget.
    pub text: String,
    /// Content was cut at the byte or line budget.
    pub truncated: bool,
    /// At least one credential-looking line was replaced.
    pub redacted: bool,
    /// Bytes actually read from the source before previewing.
    pub bytes_read: usize,
}

/// One script found in a pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptFile {
    /// Path inside the pack, `/` separated.
    pub name: String,
    /// Detected family.
    pub kind: ScriptKind,
    /// Always [`ConsentRequirement::RequiresExplicitConsent`].
    pub consent: ConsentRequirement,
    /// Redacted preview.
    pub preview: ScriptPreview,
}

impl ScriptFile {
    /// Convenience for the UI: this file can never be auto-run.
    pub fn requires_consent(&self) -> bool {
        self.consent == ConsentRequirement::RequiresExplicitConsent
    }
}

/// Result of scanning an archive or directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptScan {
    /// Scripts found, in archive/directory order.
    pub files: Vec<ScriptFile>,
    /// The scan stopped at the file cap and may have missed more.
    pub truncated: bool,
}

impl ScriptScan {
    /// `true` when the pack ships no scripts at all.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Budgets for detection and previewing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptPolicy {
    /// Maximum bytes read per script for the preview.
    pub max_preview_bytes: usize,
    /// Maximum lines kept in the preview.
    pub max_preview_lines: usize,
    /// Maximum scripts returned from one scan.
    pub max_files: usize,
}

impl Default for ScriptPolicy {
    fn default() -> Self {
        Self {
            max_preview_bytes: DEFAULT_PREVIEW_BYTES,
            max_preview_lines: DEFAULT_PREVIEW_LINES,
            max_files: DEFAULT_MAX_FILES,
        }
    }
}

impl ScriptPolicy {
    /// Detect scripts inside a pack archive.
    ///
    /// Runs the full archive gate first: a hostile archive is rejected instead
    /// of being partially read.
    pub fn scan_archive<R: Read + Seek>(
        &self,
        reader: R,
        limits: &ArchiveLimits,
    ) -> Result<ScriptScan, SecurityError> {
        let mut pack = ZipPackArchive::new(reader)?;
        let report = pack.inspect(limits)?;
        if !report.is_safe() {
            return Err(SecurityError::ArchiveRejected {
                violations: report.violations,
            });
        }

        let archive = pack.archive_mut();
        let cap = self.max_preview_bytes.saturating_add(1) as u64;
        let mut scan = ScriptScan::default();

        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|source| SecurityError::Zip { source })?;
            if entry.is_dir() {
                continue;
            }
            let name = entry
                .name()
                .map_err(|source| SecurityError::Zip { source })?
                .into_owned();

            let by_name = classify_name(&name);
            let extensionless = Path::new(&name).extension().is_none();
            if by_name.is_none() && !extensionless {
                continue;
            }

            let mut data = Vec::new();
            (&mut entry)
                .take(cap)
                .read_to_end(&mut data)
                .map_err(|source| SecurityError::EntryRead {
                    entry: name.clone(),
                    source,
                })?;
            let Some(kind) = by_name.or_else(|| sniff_shebang(&data)) else {
                continue;
            };
            if scan.files.len() >= self.max_files {
                scan.truncated = true;
                break;
            }
            scan.files.push(ScriptFile {
                name,
                kind,
                consent: ConsentRequirement::RequiresExplicitConsent,
                preview: self.preview(&data),
            });
        }

        Ok(scan)
    }

    /// Detect scripts in an already extracted tree.
    ///
    /// Symlinks are skipped rather than followed, so this cannot wander outside
    /// `root`.
    pub fn scan_dir(&self, root: impl AsRef<Path>) -> Result<ScriptScan, SecurityError> {
        let root = root.as_ref();
        let cap = self.max_preview_bytes.saturating_add(1) as u64;
        let mut scan = ScriptScan::default();

        for entry in WalkDir::new(root).follow_links(false) {
            let entry = entry.map_err(walk_error)?;
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let name = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");

            let by_name = classify_name(&name);
            let extensionless = path.extension().is_none();
            if by_name.is_none() && !extensionless {
                continue;
            }

            let data = read_head(path, cap)?;
            let Some(kind) = by_name.or_else(|| sniff_shebang(&data)) else {
                continue;
            };
            if scan.files.len() >= self.max_files {
                scan.truncated = true;
                break;
            }
            scan.files.push(ScriptFile {
                name,
                kind,
                consent: ConsentRequirement::RequiresExplicitConsent,
                preview: self.preview(&data),
            });
        }

        Ok(scan)
    }

    /// Build a bounded, sanitized preview from bytes read off a script.
    pub fn preview(&self, data: &[u8]) -> ScriptPreview {
        let bytes_read = data.len();
        let mut truncated = bytes_read > self.max_preview_bytes;
        let kept = &data[..bytes_read.min(self.max_preview_bytes)];
        let lossy = String::from_utf8_lossy(kept);

        let mut redacted = false;
        let mut lines = Vec::new();
        for line in sanitize_text(&lossy).lines() {
            if lines.len() >= self.max_preview_lines {
                truncated = true;
                break;
            }
            if looks_like_secret(line) {
                redacted = true;
                lines.push("[redacted: credential-like line]".to_owned());
                continue;
            }
            lines.push(line.to_owned());
        }

        ScriptPreview {
            text: lines.join("\n"),
            truncated,
            redacted,
            bytes_read,
        }
    }
}

/// Detect a script family from its file name alone.
pub fn classify_name(name: &str) -> Option<ScriptKind> {
    let file_name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let path = Path::new(file_name);

    if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
        let extension = extension.to_ascii_lowercase();
        let extension = extension.as_str();
        if SHELL_EXTENSIONS.contains(&extension) {
            return Some(ScriptKind::Shell);
        }
        if BATCH_EXTENSIONS.contains(&extension) {
            return Some(ScriptKind::Batch);
        }
        if POWERSHELL_EXTENSIONS.contains(&extension) {
            return Some(ScriptKind::PowerShell);
        }
        if INSTALLER_EXTENSIONS.contains(&extension) {
            return Some(ScriptKind::Installer);
        }
        return None;
    }

    let lower = file_name.to_ascii_lowercase();
    if INSTALLER_NAMES.contains(&lower.as_str()) {
        return Some(ScriptKind::Installer);
    }
    None
}

/// Detect a script family from a `#!` line.
pub fn sniff_shebang(head: &[u8]) -> Option<ScriptKind> {
    let head = head.get(..head.len().min(256))?;
    let text = std::str::from_utf8(head).ok()?;
    let first = text.lines().next()?.trim_end();
    let interpreter = first.strip_prefix("#!")?.to_ascii_lowercase();

    if interpreter.contains("powershell") || interpreter.contains("pwsh") {
        return Some(ScriptKind::PowerShell);
    }
    if interpreter.contains("cmd") || interpreter.contains("command.com") {
        return Some(ScriptKind::Batch);
    }
    Some(ScriptKind::Shell)
}

fn sanitize_text(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.chars()
        .filter_map(|character| match character {
            '\r' => None,
            '\n' | '\t' => Some(character),
            _ if character.is_control() => Some(' '),
            _ => Some(character),
        })
        .collect()
}

fn looks_like_secret(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    SECRET_MARKERS.iter().any(|marker| lower.contains(marker))
}

fn read_head(path: &Path, cap: u64) -> Result<Vec<u8>, SecurityError> {
    let file = File::open(path).map_err(|source| SecurityError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut data = Vec::new();
    file.take(cap)
        .read_to_end(&mut data)
        .map_err(|source| SecurityError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(data)
}

fn walk_error(error: walkdir::Error) -> SecurityError {
    let path = error.path().map(Path::to_path_buf).unwrap_or_default();
    let source = error
        .into_io_error()
        .unwrap_or_else(|| io::Error::other("directory walk failed"));
    SecurityError::Io { path, source }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use super::*;

    fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            for (name, data) in entries {
                writer
                    .start_file(*name, zip::write::SimpleFileOptions::default())
                    .expect("test entry starts");
                writer.write_all(data).expect("test entry writes");
            }
            writer.finish().expect("test zip finishes");
        }
        cursor.into_inner()
    }

    #[test]
    fn classifies_by_extension() {
        assert_eq!(classify_name("install.sh"), Some(ScriptKind::Shell));
        assert_eq!(classify_name("mods/deploy.BAT"), Some(ScriptKind::Batch));
        assert_eq!(
            classify_name("tools/setup.ps1"),
            Some(ScriptKind::PowerShell)
        );
        assert_eq!(classify_name("pack/setup.iss"), Some(ScriptKind::Installer));
        assert_eq!(classify_name("mods/example.jar"), None);
        assert_eq!(classify_name("config/pack.json"), None);
    }

    #[test]
    fn classifies_installer_names_without_extension() {
        assert_eq!(
            classify_name("scripts/install"),
            Some(ScriptKind::Installer)
        );
        assert_eq!(classify_name("POSTINSTALL"), Some(ScriptKind::Installer));
        assert_eq!(classify_name("readme"), None);
    }

    #[test]
    fn sniffing_finds_shebangs() {
        assert_eq!(
            sniff_shebang(b"#!/bin/sh\necho hi\n"),
            Some(ScriptKind::Shell)
        );
        assert_eq!(
            sniff_shebang(b"#!/usr/bin/env pwsh\nWrite-Host hi\n"),
            Some(ScriptKind::PowerShell)
        );
        assert_eq!(sniff_shebang(b"plain text"), None);
    }

    #[test]
    fn preview_is_bounded() {
        let policy = ScriptPolicy {
            max_preview_bytes: 8,
            max_preview_lines: 10,
            max_files: 4,
        };
        let preview = policy.preview(b"echo hello world");
        assert!(preview.truncated);
        assert_eq!(preview.text, "echo hel");
        assert_eq!(preview.bytes_read, 16);
    }

    #[test]
    fn preview_redacts_credential_lines() {
        let policy = ScriptPolicy::default();
        let preview = policy.preview(b"PASSWORD=hunter2\necho hello\n");
        assert!(preview.redacted);
        assert!(!preview.text.contains("hunter2"));
        assert!(preview.text.contains("[redacted: credential-like line]"));
        assert!(preview.text.contains("echo hello"));
    }

    #[test]
    fn preview_strips_control_characters() {
        let policy = ScriptPolicy::default();
        let preview = policy.preview(b"echo\x07 hi\r\nnext");
        assert_eq!(preview.text, "echo  hi\nnext");
    }

    #[test]
    fn archive_scan_returns_scripts_with_consent() {
        let bytes = zip_bytes(&[
            ("install.sh", b"#!/bin/sh\necho hi\n"),
            ("mods/example.jar", b"not a script"),
            ("tools/run.ps1", b"Write-Host hi\n"),
        ]);
        let scan = ScriptPolicy::default()
            .scan_archive(Cursor::new(bytes), &ArchiveLimits::default())
            .unwrap();

        assert_eq!(scan.files.len(), 2);
        assert!(scan.files.iter().all(ScriptFile::requires_consent));
        assert_eq!(scan.files[0].kind, ScriptKind::Shell);
        assert_eq!(scan.files[1].kind, ScriptKind::PowerShell);
    }

    #[test]
    fn archive_scan_rejects_hostile_archives() {
        let bytes = zip_bytes(&[("../install.sh", b"#!/bin/sh\nrm -rf /\n")]);
        let error = ScriptPolicy::default()
            .scan_archive(Cursor::new(bytes), &ArchiveLimits::default())
            .unwrap_err();
        assert!(matches!(error, SecurityError::ArchiveRejected { .. }));
    }

    #[test]
    fn directory_scan_finds_scripts_and_skips_binaries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("mods")).unwrap();
        std::fs::write(dir.path().join("install.sh"), "#!/bin/sh\necho hi\n").unwrap();
        std::fs::write(dir.path().join("mods/example.jar"), "binary").unwrap();
        std::fs::write(dir.path().join("tool"), "#!/usr/bin/env bash\nls\n").unwrap();

        let scan = ScriptPolicy::default().scan_dir(dir.path()).unwrap();
        let names: Vec<&str> = scan.files.iter().map(|file| file.name.as_str()).collect();
        assert!(names.contains(&"install.sh"));
        assert!(names.contains(&"tool"));
        assert!(!names.contains(&"mods/example.jar"));
    }

    #[test]
    fn scan_respects_the_file_cap() {
        let policy = ScriptPolicy {
            max_files: 1,
            ..ScriptPolicy::default()
        };
        let bytes = zip_bytes(&[("a.sh", b"#!/bin/sh\n"), ("b.sh", b"#!/bin/sh\n")]);
        let scan = policy
            .scan_archive(Cursor::new(bytes), &ArchiveLimits::default())
            .unwrap();
        assert_eq!(scan.files.len(), 1);
        assert!(scan.truncated);
    }
}
