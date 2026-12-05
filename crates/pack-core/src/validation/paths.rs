//! Path and URL guards for everything that ends up on disk.
//!
//! Pack documents are external input. A `target` of `../../startup.bat` or
//! `C:\Windows\System32\x.jar` must never reach a join with the instance root, and
//! a path that works on Windows but not on Linux (or the other way around) is just
//! as broken.
//!
//! The lexical component rules live in `launcher-utils`, the single gate every
//! crate uses before joining anything onto a storage root. This module adds the
//! pack-format rules on top: `/` only (a document has to look the same on every
//! host), a total length limit, a depth limit, and canonical components only. URL
//! and git-reference checks stay here because they are about pack metadata.

use std::path::Path;

use launcher_utils::{PathError, UtilsError};

use crate::error::{PackError, PathViolation};

/// Longest relative path accepted, in bytes.
pub const MAX_RELATIVE_PATH_LEN: usize = 512;
/// Deepest nesting accepted.
pub const MAX_PATH_DEPTH: usize = 32;

fn reject(path: &str, reason: PathViolation) -> PackError {
    PackError::UnsafeArchivePath {
        path: path.to_owned(),
        reason,
    }
}

fn map_reason(reason: &PathError) -> PathViolation {
    match reason {
        PathError::EmptyComponent => PathViolation::CurlyComponent,
        PathError::Absolute | PathError::Prefix | PathError::EscapesRoot => PathViolation::Absolute,
        PathError::ParentTraversal => PathViolation::ParentTraversal,
        PathError::AlternateDataStream | PathError::InvalidCharacter(_) | PathError::NonUnicode => {
            PathViolation::InvalidCharacter
        }
        PathError::NulByte | PathError::ControlCharacter => PathViolation::ControlCharacter,
        PathError::ReservedName(_) => PathViolation::ReservedName,
        PathError::TrailingDotOrSpace => PathViolation::TrailingDotOrSpace,
        PathError::ComponentTooLong => PathViolation::TooLong,
    }
}

/// Validates an instance-relative path.
pub fn validate_relative_path(path: &str) -> Result<(), PackError> {
    if path.is_empty() {
        return Err(reject(path, PathViolation::Empty));
    }
    if path.len() > MAX_RELATIVE_PATH_LEN {
        return Err(reject(path, PathViolation::TooLong));
    }
    if path.contains('\\') {
        return Err(reject(path, PathViolation::Backslash));
    }
    if path.starts_with('/') {
        return Err(reject(path, PathViolation::Absolute));
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(reject(path, PathViolation::Absolute));
    }

    let components: Vec<&str> = path.split('/').collect();
    if components
        .iter()
        .any(|component| component.is_empty() || *component == ".")
    {
        return Err(reject(path, PathViolation::CurlyComponent));
    }
    if components.len() > MAX_PATH_DEPTH {
        return Err(reject(path, PathViolation::TooDeep));
    }

    match launcher_utils::paths::validate_relative_path(Path::new(path)) {
        Ok(()) => Ok(()),
        Err(UtilsError::Path { reason, .. }) => Err(reject(path, map_reason(&reason))),
        Err(_) => Err(reject(path, PathViolation::InvalidCharacter)),
    }
}

/// Validates an `http`/`https` URL.
///
/// Embedded credentials are refused: a pack document is published with its lock,
/// so a URL must never carry a user name or password.
pub fn validate_url(field: &'static str, value: &str) -> Result<(), PackError> {
    parse_http_url(field, value).map(|_| ())
}

/// Validates a URL that will be fetched as artifact bytes.
///
/// A lock is published with the pack, so a query string or fragment is refused
/// even though it parses: that is where signed, expiring credentials live, and a
/// published lock would both leak them and stop resolving after they expire.
/// Project/links metadata keeps [`validate_url`] because those are not fetched.
pub fn validate_direct_url(field: &'static str, value: &str) -> Result<(), PackError> {
    let parsed = parse_http_url(field, value)?;
    let invalid = |detail: &str| PackError::InvalidUrl {
        field,
        detail: detail.to_owned(),
    };
    if parsed.query().is_some() {
        return Err(invalid(
            "artifact URLs must not carry a query string (signed URLs do not belong in a lock)",
        ));
    }
    if parsed.fragment().is_some() {
        return Err(invalid("artifact URLs must not carry a fragment"));
    }
    Ok(())
}

fn parse_http_url(field: &'static str, value: &str) -> Result<url::Url, PackError> {
    let invalid = |detail: &str| PackError::InvalidUrl {
        field,
        detail: detail.to_owned(),
    };
    let parsed = url::Url::parse(value).map_err(|_| invalid("not a valid URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(invalid("only http and https URLs are allowed"));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(invalid("URL has no host"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        // credentials in a pack document would be published with the lock
        return Err(invalid("URL must not embed credentials"));
    }
    Ok(parsed)
}

/// Validates a git repository reference: an http(s)/ssh/git URL, an scp-like
/// `user@host:path` string, or a local path.
pub fn validate_git_repository(value: &str) -> Result<(), PackError> {
    if value.is_empty() || value.len() > 2048 {
        return Err(PackError::InvalidUrl {
            field: "dependency.repository",
            detail: "empty or too long".to_owned(),
        });
    }
    if value
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return Err(PackError::InvalidUrl {
            field: "dependency.repository",
            detail: "contains whitespace or control characters".to_owned(),
        });
    }
    // `C:/repos/pack` parses as a URL with a one-letter scheme; it is a local path
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Ok(());
    }
    if let Ok(parsed) = url::Url::parse(value) {
        let scheme = parsed.scheme();
        if !matches!(scheme, "http" | "https" | "ssh" | "git" | "file") {
            return Err(PackError::InvalidUrl {
                field: "dependency.repository",
                detail: format!("unsupported scheme `{scheme}`"),
            });
        }
        // a password in a published lock is a secret; a bare user name is only a
        // credential for http(s), where providers accept a token in the user slot
        // (ssh URLs conventionally carry `git@` and must stay valid)
        if parsed.password().is_some()
            || (matches!(scheme, "http" | "https") && !parsed.username().is_empty())
        {
            return Err(PackError::InvalidUrl {
                field: "dependency.repository",
                detail: "URL must not embed credentials".to_owned(),
            });
        }
        return Ok(());
    }
    // scp-like syntax or a local path; both are plain non-empty text
    Ok(())
}

/// Validates an immutable git commit: a full 40 or 64 character lowercase hex id.
pub fn validate_commit(value: &str) -> Result<(), PackError> {
    if (value.len() == 40 || value.len() == 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(())
    } else {
        Err(PackError::InvalidId {
            field: "commit",
            value: value.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_instance_paths() {
        for path in [
            "mods/sodium.jar",
            "config/example.json",
            "saves/World One/level.dat",
            "resourcepacks/x.zip",
            "a/b/c/d/e/f/g.txt",
            "mods/\u{043C}\u{043E}\u{0434}.jar",
        ] {
            validate_relative_path(path).unwrap_or_else(|error| panic!("{path}: {error}"));
        }
    }

    #[test]
    fn rejects_escapes_and_platform_traps() {
        let cases = [
            ("", PathViolation::Empty),
            ("/etc/passwd", PathViolation::Absolute),
            ("C:/Windows/x.jar", PathViolation::Absolute),
            ("//server/share/x", PathViolation::Absolute),
            ("../x.jar", PathViolation::ParentTraversal),
            ("mods/../../x.jar", PathViolation::ParentTraversal),
            ("mods//x.jar", PathViolation::CurlyComponent),
            ("mods/./x.jar", PathViolation::CurlyComponent),
            ("mods\\x.jar", PathViolation::Backslash),
            ("mods/con.jar", PathViolation::ReservedName),
            ("mods/LPT1.txt", PathViolation::ReservedName),
            ("mods/x. ", PathViolation::TrailingDotOrSpace),
            ("mods/x?.jar", PathViolation::InvalidCharacter),
            ("mods/x:stream", PathViolation::InvalidCharacter),
            ("mods/\0x.jar", PathViolation::ControlCharacter),
        ];
        for (path, reason) in cases {
            let error = validate_relative_path(path).expect_err(path);
            assert!(
                matches!(&error, PackError::UnsafeArchivePath { reason: found, .. } if *found == reason),
                "{path}: {error}"
            );
        }
    }

    #[test]
    fn rejects_too_long_and_too_deep() {
        let long = "a".repeat(MAX_RELATIVE_PATH_LEN + 1);
        assert!(validate_relative_path(&long).is_err());
        let deep = std::iter::repeat_n("a", MAX_PATH_DEPTH + 1)
            .collect::<Vec<_>>()
            .join("/");
        assert!(matches!(
            validate_relative_path(&deep),
            Err(PackError::UnsafeArchivePath {
                reason: PathViolation::TooDeep,
                ..
            })
        ));
    }

    #[test]
    fn urls_must_be_http_or_https() {
        assert!(validate_url("links.homepage", "https://example.org").is_ok());
        for value in [
            "ftp://example.org",
            "file:///etc/passwd",
            "not a url",
            "https://",
        ] {
            assert!(validate_url("links.homepage", value).is_err(), "{value}");
        }
    }

    #[test]
    fn urls_must_not_embed_credentials() {
        for value in [
            "https://user:pass@example.org/a.jar",
            "https://token@example.org/a.jar",
        ] {
            assert!(
                validate_url("artifact.source.url", value).is_err(),
                "{value}"
            );
        }
        // a query is legitimate for a normal link; only credentials are refused
        assert!(validate_url("links.homepage", "https://example.org/?tab=readme").is_ok());
    }

    #[test]
    fn direct_artifact_urls_must_be_clean() {
        assert!(validate_direct_url("artifact.source.url", "https://example.org/a.jar").is_ok());
        for value in [
            "https://example.org/a.jar?token=secret",
            "https://example.org/a.jar?sig=a&expires=1",
            "https://example.org/a.jar#fragment",
        ] {
            assert!(
                validate_direct_url("artifact.source.url", value).is_err(),
                "{value}"
            );
        }
        // metadata links still keep their query string
        assert!(validate_url("links.homepage", "https://example.org/?tab=readme").is_ok());
    }

    #[test]
    fn commits_must_be_full_hex() {
        assert!(validate_commit(&"a".repeat(40)).is_ok());
        assert!(validate_commit(&"a".repeat(64)).is_ok());
        let uppercase = "A".repeat(40);
        let non_hex = "g".repeat(40);
        for value in ["abc", uppercase.as_str(), non_hex.as_str()] {
            assert!(validate_commit(value).is_err(), "{value}");
        }
    }

    #[test]
    fn git_repositories_accept_the_usual_forms() {
        for value in [
            "https://github.com/org/repo.git",
            "ssh://git@example.org/repo.git",
            "git@github.com:org/repo.git",
            "C:/repos/pack",
            "repos/pack",
        ] {
            validate_git_repository(value).unwrap_or_else(|error| panic!("{value}: {error}"));
        }
        assert!(validate_git_repository("").is_err());
        assert!(validate_git_repository("bad repo").is_err());
        assert!(validate_git_repository("smb://host/share").is_err());
    }

    #[test]
    fn git_repositories_refuse_credentials_but_keep_the_ssh_user() {
        for value in [
            "https://user:pass@example.org/repo.git",
            "https://token@example.org/repo.git",
            "ssh://git:secret@example.org/repo.git",
        ] {
            assert!(validate_git_repository(value).is_err(), "{value}");
        }
        // `git@` is the conventional SSH account, not a secret
        validate_git_repository("ssh://git@example.org/repo.git").expect("ssh user");
        validate_git_repository("git@github.com:org/repo.git").expect("scp-like");
    }
}
