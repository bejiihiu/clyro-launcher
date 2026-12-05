//! Path safety: join untrusted relative paths onto a trusted root.
//!
//! This is the gate every archive, manifest, lockfile and pack import goes
//! through. It has two layers on purpose:
//!
//! 1. A lexical gate that never touches disk. It splits on BOTH separators
//!    (a Unix build must still reject `..\\..\\x` from a zip written on
//!    Windows), rejects absolute/rooted/prefix forms, `..`, ADS colons, NUL,
//!    control characters, Windows-reserved characters and device names, and
//!    names with trailing dots or spaces.
//! 2. A canonicalization layer for anything that will touch disk, which
//!    resolves symlinks/junctions/short names through the OS and re-checks
//!    containment. It works for paths that do not exist yet by resolving the
//!    deepest existing ancestor.
//!
//! Layer 1 alone is not enough (symlinks), layer 2 alone is not enough (it
//! needs the target to make sense and does not reject ADS/device names), so
//! both are used, each for what it is good at.

use std::path::{Path, PathBuf};

use crate::error::{PathError, Result, UtilsError};

/// Longest component we accept, in bytes.
///
/// Windows counts UTF-16 units and most filesystems cap a component at 255;
/// bytes are a conservative stand-in for both.
pub const MAX_COMPONENT_BYTES: usize = 255;

/// Device names Windows reserves in every directory.
const RESERVED_NAMES: &[&str] = &[
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{00B9}",
    "COM\u{00B2}",
    "COM\u{00B3}",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{00B9}",
    "LPT\u{00B2}",
    "LPT\u{00B3}",
    // console pseudo-devices and the legacy clock device; Windows opens these
    // as devices instead of creating files with that name
    "CONIN$",
    "CONOUT$",
    "CLOCK$",
];

fn path_error(path: &Path, reason: PathError) -> UtilsError {
    UtilsError::path(path.display(), reason)
}

/// Validate and split a relative path into normalized components.
///
/// `.` components are dropped, everything else must be a plain file name.
/// The returned components never contain separators, `..`, prefixes or
/// characters that Windows would reinterpret.
pub fn normalize_relative(relative: &Path) -> Result<Vec<String>> {
    let text = relative
        .to_str()
        .ok_or_else(|| path_error(relative, PathError::NonUnicode))?;

    if text.is_empty() {
        return Err(path_error(relative, PathError::EmptyComponent));
    }

    // a leading separator is rooted on every platform, and catches UNC paths
    if text.starts_with('/') || text.starts_with('\\') {
        return Err(path_error(relative, PathError::Absolute));
    }
    // catches `C:\...` on Windows; the colon check below catches `C:relative`
    if relative.is_absolute() {
        return Err(path_error(relative, PathError::Absolute));
    }

    let mut components = Vec::new();
    for component in text.split(['/', '\\']) {
        if component.is_empty() {
            return Err(path_error(relative, PathError::EmptyComponent));
        }
        if component == "." {
            continue;
        }
        if component == ".." {
            return Err(path_error(relative, PathError::ParentTraversal));
        }
        validate_component(relative, component)?;
        components.push(component.to_owned());
    }

    if components.is_empty() {
        return Err(path_error(relative, PathError::EmptyComponent));
    }
    Ok(components)
}

/// Check one path component against the Windows/Unix naming rules.
fn validate_component(path: &Path, component: &str) -> Result<()> {
    if component.len() > MAX_COMPONENT_BYTES {
        return Err(path_error(path, PathError::ComponentTooLong));
    }

    for character in component.chars() {
        match character {
            '\0' => return Err(path_error(path, PathError::NulByte)),
            '<' | '>' | '"' | '|' | '?' | '*' => {
                return Err(path_error(path, PathError::InvalidCharacter(character)));
            }
            ':' => return Err(path_error(path, PathError::AlternateDataStream)),
            _ if character.is_control() => {
                return Err(path_error(path, PathError::ControlCharacter));
            }
            // bidi overrides can make `gpj.exe` render as `jpg.png`
            '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => {
                return Err(path_error(path, PathError::InvalidCharacter(character)));
            }
            _ => {}
        }
    }

    if component.ends_with('.') || component.ends_with(' ') {
        return Err(path_error(path, PathError::TrailingDotOrSpace));
    }

    // `NUL.txt` is still the NUL device; only the part before the first dot counts
    let stem = component.split('.').next().unwrap_or(component);
    let upper = stem.to_ascii_uppercase();
    if RESERVED_NAMES.contains(&upper.as_str()) {
        return Err(path_error(path, PathError::ReservedName(stem.to_owned())));
    }

    Ok(())
}

/// Validate a relative path without joining it to anything.
pub fn validate_relative_path(relative: &Path) -> Result<()> {
    normalize_relative(relative).map(|_| ())
}

/// Join `relative` onto `root`, rejecting anything that could escape.
///
/// This is purely lexical: no filesystem access and no existence requirement,
/// so it is safe to call before the target exists. Use
/// [`canonicalize_within`] when you are about to actually write.
pub fn safe_join(root: impl AsRef<Path>, relative: impl AsRef<Path>) -> Result<PathBuf> {
    let root = root.as_ref();
    let relative = relative.as_ref();
    let components = normalize_relative(relative)?;

    let mut joined = root.to_path_buf();
    for component in &components {
        joined.push(component);
    }

    if !joined.starts_with(root) {
        return Err(path_error(relative, PathError::EscapesRoot));
    }
    Ok(joined)
}

/// Lexical containment check. Both paths should already be normalized.
pub fn is_within(root: impl AsRef<Path>, candidate: impl AsRef<Path>) -> bool {
    candidate.as_ref().starts_with(root.as_ref())
}

/// Canonicalize `path` (which may not exist yet) and require it to stay under
/// the canonical form of `root`.
///
/// Use this immediately before creating files/directories or handing a path to
/// an external process. It resolves symlinks/junctions/8.3 aliases by asking
/// the OS, including for the non-existent tail, via `soft_canonicalize`.
pub fn canonicalize_within(root: impl AsRef<Path>, path: impl AsRef<Path>) -> Result<PathBuf> {
    let root = root.as_ref();
    let path = path.as_ref();

    let canonical_root =
        soft_canonicalize::soft_canonicalize(root).map_err(|e| UtilsError::io(root, e))?;

    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        safe_join(&canonical_root, path)?
    };

    let canonical_candidate = soft_canonicalize::soft_canonicalize(&candidate)
        .map_err(|e| UtilsError::io(&candidate, e))?;

    if !canonical_candidate.starts_with(&canonical_root) {
        return Err(path_error(path, PathError::EscapesRoot));
    }

    // re-run the lexical rules on the part below the root, so absolute inputs
    // cannot smuggle an ADS/device/reserved component past the first layer
    if let Ok(relative) = canonical_candidate.strip_prefix(&canonical_root)
        && !relative.as_os_str().is_empty()
    {
        validate_relative_path(relative)?;
    }

    Ok(canonical_candidate)
}

/// Case-folded key used to detect collisions between Windows and Linux.
///
/// Windows compares names case-insensitively and mostly uses invariant
/// uppercase; lowercase is a close, deterministic approximation that is good
/// enough for spotting `Mods/A.jar` vs `mods/a.jar` in the same archive.
pub fn case_fold_key(relative: impl AsRef<Path>) -> Result<String> {
    let components = normalize_relative(relative.as_ref())?;
    Ok(components
        .iter()
        .map(|component| component.to_lowercase())
        .collect::<Vec<_>>()
        .join("/"))
}

/// Turn arbitrary user text into a single portable file name.
///
/// Uses `sanitize-filename` (the maintained Rust port of the Node package) in
/// always-Windows mode, so the result is safe to sync to any host. Empty results
/// and the special `.`/`..` names collapse to `_`.
pub fn sanitize_file_name(name: &str) -> String {
    let options = sanitize_filename::Options {
        windows: true,
        truncate: true,
        replacement: "_",
    };
    let mut sanitized = sanitize_filename::sanitize_with_options(name, options);
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        sanitized = "_".to_owned();
    }
    sanitized
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepts(value: &str) -> bool {
        let path = Path::new(value);
        match normalize_relative(path) {
            Ok(_) => {
                // if it validates, joining must also work and stay under root
                let root = Path::new("/srv/instances/one");
                let joined = safe_join(root, path).unwrap();
                assert!(joined.starts_with(root));
                true
            }
            Err(_) => false,
        }
    }

    #[test]
    fn accepts_plain_relative_paths_with_both_separators() {
        for value in [
            "mods/foo.jar",
            "mods\\foo.jar",
            "a/b/c.txt",
            "./a/b",
            "a/./b",
            "a.b.c",
            ".hidden",
            "file with spaces.txt",
            "com1x.jar",
            "conifer/x",
            "mods/\u{043C}\u{043E}\u{0434}.jar",
            "assets/\u{65E5}\u{672C}\u{8A9E}/\u{30C6}\u{30AF}\u{30B9}\u{30C1}\u{30E3}.png",
            "emoji/\u{1F3AE}.txt",
            "config/\u{00E9}t\u{00E9}.json",
        ] {
            assert!(accepts(value), "expected `{value}` to be accepted");
        }
    }

    #[test]
    fn normalization_drops_cur_dir_and_keeps_order() {
        assert_eq!(
            normalize_relative(Path::new("./mods/./a.jar")).unwrap(),
            vec!["mods", "a.jar"]
        );
    }

    #[test]
    fn rejects_hostile_paths() {
        for value in [
            "",
            ".",
            "/etc/passwd",
            "\\windows\\system32",
            "\\\\server\\share\\x",
            "//server/share/x",
            "C:\\Windows\\System32",
            "c:/windows",
            "C:temp",
            "..",
            "..\\..\\x",
            "a/../../b",
            "a//b",
            "a/",
            "/a",
            "file.txt:secret",
            "a/\u{0}b",
            "a/b\u{7f}",
            "a/\u{202E}exe.txt",
            "CON",
            "con",
            "NUL",
            "NUL.txt",
            "COM1",
            "com9.log",
            "LPT1.tar.gz",
            "COM\u{00B9}",
            "CONIN$",
            "conout$.txt",
            "CLOCK$.log",
            "foo.",
            "foo ",
            "a/b./c",
            "a/b /c",
            "...",
        ] {
            assert!(!accepts(value), "expected `{value}` to be rejected");
        }
    }

    #[test]
    fn rejects_too_long_components() {
        let long = "a".repeat(MAX_COMPONENT_BYTES + 1);
        assert!(!accepts(&long));
        let at_limit = "a".repeat(MAX_COMPONENT_BYTES);
        assert!(accepts(&at_limit));
    }

    #[test]
    fn safe_join_builds_under_root() {
        let root = Path::new("/srv/data");
        assert_eq!(
            safe_join(root, "mods/a.jar").unwrap(),
            PathBuf::from("/srv/data/mods/a.jar")
        );
        assert!(safe_join(root, "../escape").is_err());
    }

    #[test]
    fn case_fold_detects_windows_collisions() {
        assert_eq!(
            case_fold_key("Mods/A.jar").unwrap(),
            case_fold_key("mods/a.jar").unwrap()
        );
        assert_ne!(
            case_fold_key("mods/a.jar").unwrap(),
            case_fold_key("mods/b.jar").unwrap()
        );
    }

    #[test]
    fn canonicalize_accepts_missing_leaf_inside_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let result = canonicalize_within(&root, "mods/not-created-yet.jar").unwrap();
        assert!(result.starts_with(soft_canonicalize::soft_canonicalize(&root).unwrap()));
    }

    #[test]
    fn canonicalize_rejects_outside_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = dir.path().join("outside");

        assert!(canonicalize_within(&root, &outside).is_err());
        assert!(canonicalize_within(&root, "../../outside").is_err());
    }

    #[test]
    fn canonicalize_rejects_ads_in_absolute_input() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let sneaky = root.join("file.txt:secret");
        assert!(canonicalize_within(&root, &sneaky).is_err());
    }

    #[test]
    fn canonicalize_rejects_symlink_escape_when_supported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let link = root.join("link");
        if create_dir_symlink(&outside, &link).is_err() {
            // Windows without developer mode: skip rather than fail the suite
            return;
        }

        let result = canonicalize_within(&root, "link/evil.jar");
        assert!(result.is_err(), "symlink escape slipped through");
    }

    #[cfg(unix)]
    fn create_dir_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn create_dir_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_dir(target, link)
    }

    #[cfg(not(any(unix, windows)))]
    fn create_dir_symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "directory symlinks are not supported on this platform",
        ))
    }

    #[test]
    fn sanitize_file_name_is_portable() {
        assert_eq!(sanitize_file_name("a/b\\c:d*e?.jar"), "a_b_c_d_e_.jar");
        assert!(!sanitize_file_name("CON").is_empty());
        assert_ne!(sanitize_file_name("CON"), "CON");
        assert_eq!(sanitize_file_name(""), "_");
        assert!(!sanitize_file_name("...").is_empty());
    }
}
