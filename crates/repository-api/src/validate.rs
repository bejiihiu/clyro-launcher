//! Validation gates shared by every provider.
//!
//! These run before a request is built, so a hostile or simply broken value
//! never reaches a host API or a URL. They are intentionally stricter than the
//! Git object model in a few places (no backslash, no `.git` suffix on a repo
//! name) because the values also end up in filesystem paths and UI labels.

use std::path::{Component, Path};

use crate::error::{RepositoryError, RepositoryResult};

/// Maximum bytes in a repository-relative path.
pub const MAX_PATH_BYTES: usize = 1024;

/// Maximum bytes in one path component.
pub const MAX_COMPONENT_BYTES: usize = 255;

/// Validates an account, organisation or GitLab group path.
///
/// `/` separates subgroups, so `group/subgroup` is fine.
pub fn validate_owner(owner: &str) -> RepositoryResult<()> {
    if owner.is_empty() || owner.len() > 255 {
        return Err(invalid("a repository owner must be 1..=255 characters"));
    }
    if owner.starts_with('/') || owner.ends_with('/') || owner.contains("//") {
        return Err(invalid(
            "a repository owner must not have an empty path segment",
        ));
    }
    for segment in owner.split('/') {
        if segment == "." || segment == ".." {
            return Err(invalid("a repository owner must not contain `.` or `..`"));
        }
        if segment.len() > 100 {
            return Err(invalid("a repository owner segment is too long"));
        }
        if segment.starts_with('-') {
            return Err(invalid(
                "a repository owner segment must not start with `-`",
            ));
        }
        let valid = segment.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        });
        if !valid {
            return Err(invalid("a repository owner has a forbidden character"));
        }
    }
    Ok(())
}

/// Validates a repository name, without a `.git` suffix.
pub fn validate_repository_name(name: &str) -> RepositoryResult<()> {
    if name.is_empty() || name.len() > 100 {
        return Err(invalid("a repository name must be 1..=100 characters"));
    }
    if name == "." || name == ".." {
        return Err(invalid("a repository name must not be `.` or `..`"));
    }
    if name.starts_with('-') {
        return Err(invalid("a repository name must not start with `-`"));
    }
    if name.starts_with('.') {
        return Err(invalid("a repository name must not start with `.`"));
    }
    if name.to_ascii_lowercase().ends_with(".git") {
        return Err(invalid(
            "a repository name must not include the `.git` suffix",
        ));
    }
    let valid = name
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.'));
    if valid {
        Ok(())
    } else {
        Err(invalid("a repository name has a forbidden character"))
    }
}

/// Validates a repository-relative file path.
///
/// Paths are always `/` separated, never absolute, never contain `.` or `..`
/// segments, never contain a `.git` component (any case) and never contain
/// Windows-hostile characters. The same rule applies when reading and when
/// writing, so a publish cannot create a path that a later read refuses, and no
/// write can land inside git internals.
pub fn validate_repository_path(path: &str) -> RepositoryResult<()> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return Err(invalid("a repository path must be 1..=1024 bytes"));
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(invalid("a repository path must be relative"));
    }
    if path.contains('\\') {
        return Err(invalid("a repository path must use `/` separators"));
    }
    for segment in path.split('/') {
        if segment.is_empty() {
            return Err(invalid("a repository path must not have an empty segment"));
        }
        if segment == "." || segment == ".." {
            return Err(invalid("a repository path must not contain `.` or `..`"));
        }
        if segment.eq_ignore_ascii_case(".git") {
            return Err(invalid(
                "a repository path must not contain a `.git` component",
            ));
        }
        if segment.len() > MAX_COMPONENT_BYTES {
            return Err(invalid("a repository path segment is too long"));
        }
        if segment.chars().any(char::is_control) {
            return Err(invalid(
                "a repository path must not contain control characters",
            ));
        }
        if segment.contains(['<', '>', '"', '|', '?', '*', ':']) {
            return Err(invalid(
                "a repository path has a character a filesystem would reject",
            ));
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(invalid(
                "a repository path segment must not end with a dot or space",
            ));
        }
    }
    Ok(())
}

/// Turns a filesystem-style relative path into the canonical repository form.
///
/// `Path` accepts both `/` and `\` separators on Windows, but a repository path
/// is always `/` separated. Every component must be a normal name: an absolute
/// path, a drive prefix, a UNC prefix, `.` or `..` is refused before the value
/// can reach a host API.
pub fn repository_path_from_path(path: &Path) -> RepositoryResult<String> {
    if path.as_os_str().is_empty() {
        return Err(invalid("a deletion path must not be empty"));
    }
    let mut segments = Vec::new();
    for component in path.components() {
        let Component::Normal(segment) = component else {
            return Err(invalid(
                "a deletion path must be relative and must not contain `.` or `..`",
            ));
        };
        let segment = segment
            .to_str()
            .ok_or_else(|| invalid("a deletion path must be valid UTF-8"))?;
        segments.push(segment);
    }
    if segments.is_empty() {
        return Err(invalid("a deletion path must not be empty"));
    }
    let joined = segments.join("/");
    validate_repository_path(&joined)?;
    Ok(joined)
}

/// Validates a path used in an explicit delete action.
///
/// The pack manifest and lock are never deletable: a publish may remove managed
/// content, not the documents that make the repository a pack. Git internals are
/// already refused by the shared path gate (which no longer accepts any `.git`
/// component), so a deletion cannot touch them either.
pub fn validate_deletion_path(path: &Path) -> RepositoryResult<String> {
    let normalized = repository_path_from_path(path)?;
    let lowered = normalized.to_ascii_lowercase();
    if matches!(lowered.as_str(), "pack.toml" | "pack.lock.json") {
        return Err(invalid(
            "a publish must not delete the pack manifest or lock",
        ));
    }
    Ok(normalized)
}

/// Validates a branch name.
pub fn validate_branch_name(name: &str) -> RepositoryResult<()> {
    validate_ref_name(name, "branch")
}

/// Validates a tag name.
pub fn validate_tag_name(name: &str) -> RepositoryResult<()> {
    validate_ref_name(name, "tag")
}

fn validate_ref_name(name: &str, kind: &'static str) -> RepositoryResult<()> {
    if name.is_empty() || name.len() > 255 {
        return Err(invalid(format!("a {kind} name must be 1..=255 characters")));
    }
    if name == "@" || name == "." || name == ".." {
        return Err(invalid(format!("`{name}` is not a valid {kind} name")));
    }
    if name.starts_with('/') || name.ends_with('/') || name.contains("//") {
        return Err(invalid(format!(
            "a {kind} name must not have an empty path segment"
        )));
    }
    if name.starts_with('-') || name.starts_with('.') {
        return Err(invalid(format!(
            "a {kind} name must not start with `-` or `.`"
        )));
    }
    if name.ends_with('.') || name.ends_with(".lock") {
        return Err(invalid(format!(
            "a {kind} name must not end with `.` or `.lock`"
        )));
    }
    if name.contains("..") || name.contains("@{") {
        return Err(invalid(format!(
            "a {kind} name must not contain `..` or `@{{`"
        )));
    }
    if name.contains(['~', '^', ':', '?', '*', '[', '\\']) {
        return Err(invalid(format!(
            "a {kind} name has a character git forbids"
        )));
    }
    for segment in name.split('/') {
        if segment.starts_with('.') {
            return Err(invalid(format!(
                "a {kind} name segment must not start with `.`"
            )));
        }
    }
    if name.chars().any(char::is_control) || name.contains(' ') {
        return Err(invalid(format!(
            "a {kind} name must not contain control characters or spaces"
        )));
    }
    Ok(())
}

fn invalid(detail: impl Into<String>) -> RepositoryError {
    RepositoryError::Validation {
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_accept_users_and_subgroups() {
        validate_owner("bejiihiu").expect("user");
        validate_owner("group/subgroup").expect("subgroup");
        validate_owner("my-org_1.name").expect("mixed");
        assert!(validate_owner("").is_err());
        assert!(validate_owner("group//sub").is_err());
        assert!(validate_owner("../etc").is_err());
        assert!(validate_owner("group name").is_err());
        assert!(validate_owner("-leading").is_err());
    }

    #[test]
    fn names_reject_git_suffix_and_traversal() {
        validate_repository_name("clyro-pack").expect("valid");
        assert!(validate_repository_name(".hidden").is_err());
        assert!(validate_repository_name("pack.git").is_err());
        assert!(validate_repository_name("..").is_err());
        assert!(validate_repository_name("a/b").is_err());
    }

    #[test]
    fn paths_are_strictly_relative_and_slash_separated() {
        validate_repository_path("pack.toml").expect("root file");
        validate_repository_path("overrides/config/mod.toml").expect("nested");
        assert!(validate_repository_path("../escape").is_err());
        assert!(validate_repository_path("/absolute").is_err());
        assert!(validate_repository_path("a//b").is_err());
        assert!(validate_repository_path("a\\b").is_err());
        assert!(validate_repository_path("a/./b").is_err());
        assert!(validate_repository_path("a/b ").is_err());
        assert!(validate_repository_path("a/NUL\0").is_err());
        assert!(validate_repository_path("a/b:c").is_err());
    }

    #[test]
    fn paths_reject_git_components_in_any_case() {
        for hostile in [
            ".git",
            ".git/config",
            "sub/.git/x",
            "sub/.GIT/config",
            ".Git/HEAD",
            "overrides/.git/hooks/pre-commit",
        ] {
            assert!(
                validate_repository_path(hostile).is_err(),
                "`{hostile}` must be rejected"
            );
        }

        // Names that merely look git-ish are ordinary pack content.
        for allowed in [
            ".gitignore",
            ".github/workflows/ci.yml",
            ".clyro/channels.json",
            "a.git/settings.json",
            "mods/git.jar",
            "docs/.gitattributes",
        ] {
            validate_repository_path(allowed).expect("normal name");
        }
    }

    #[test]
    fn deletion_paths_are_normalized_and_protected() {
        assert_eq!(
            repository_path_from_path(Path::new("releases/1.0.0.json")).expect("valid"),
            "releases/1.0.0.json"
        );
        assert!(
            repository_path_from_path(Path::new("../escape"))
                .expect_err("traversal")
                .to_string()
                .contains("relative")
        );
        assert!(repository_path_from_path(Path::new("/absolute")).is_err());
        assert!(repository_path_from_path(Path::new("")).is_err());
        for protected in [
            "pack.toml",
            "PACK.LOCK.JSON",
            ".git/config",
            "sub/.GIT/config",
        ] {
            assert!(
                validate_deletion_path(Path::new(protected)).is_err(),
                "`{protected}` must not be deletable"
            );
        }
        validate_deletion_path(Path::new("overrides/common/a.toml")).expect("managed path");
    }

    #[test]
    fn refs_follow_the_git_rules_we_need() {
        validate_branch_name("main").expect("main");
        validate_branch_name("feature/pack-export").expect("nested");
        validate_tag_name("v1.2.0").expect("tag");
        validate_tag_name("v1.2.0-beta.1").expect("prerelease tag");
        for bad in [
            "", "../main", "main..x", "-oops", ".hidden", "a b", "a:b", "a?b", "a[b", "a\\b",
            "main/", "a//b", "@", "x.lock", "x@{y",
        ] {
            assert!(
                validate_branch_name(bad).is_err(),
                "`{bad}` should be rejected"
            );
        }
    }
}
