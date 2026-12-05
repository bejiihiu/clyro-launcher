//! Object-key validation and joining.
//!
//! The key comes from a pack document, so it is hostile until proven otherwise.
//! Rules are deliberately shared by every store kind: no absolute path, no
//! parent segment, no backslash, no query/fragment, no Windows ADS colon and no
//! control bytes. That keeps one key valid for S3, HTTP and a local directory.

use crate::error::ArtifactStoreError;

/// Longest accepted object key.
pub const MAX_OBJECT_KEY_BYTES: usize = 1024;

/// Validates one store-relative object key.
pub fn validate_object_key(object: &str) -> Result<(), ArtifactStoreError> {
    let reject = |reason: &str| ArtifactStoreError::InvalidObject {
        object: object.to_owned(),
        reason: reason.to_owned(),
    };

    if object.is_empty() {
        return Err(reject("key is empty"));
    }
    if object.len() > MAX_OBJECT_KEY_BYTES {
        return Err(reject("key is longer than 1024 bytes"));
    }
    if object.starts_with('/') {
        return Err(reject("key must be relative"));
    }
    if object.ends_with('/') {
        return Err(reject("key must name an object, not a directory"));
    }
    if object
        .chars()
        .any(|ch| ch == '\\' || ch == '?' || ch == '#' || ch == ':' || ch.is_control())
    {
        return Err(reject(
            "key contains a backslash, query, fragment, ADS colon or control byte",
        ));
    }
    for segment in object.split('/') {
        if segment.is_empty() {
            return Err(reject("key has an empty path segment"));
        }
        if segment == "." || segment == ".." {
            return Err(reject("key has a dot or parent segment"));
        }
    }
    Ok(())
}

/// Prefixes `object` with `prefix` when one is configured.
pub fn join_object_key(prefix: Option<&str>, object: &str) -> String {
    match prefix.map(|value| value.trim_matches('/')) {
        None | Some("") => object.to_owned(),
        Some(prefix) => format!("{prefix}/{object}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_keys() {
        for key in [
            "a.jar",
            "packs/1.0/a.jar",
            "packs/a b.jar",
            "packs/ünicode.jar",
        ] {
            validate_object_key(key).expect(key);
        }
    }

    #[test]
    fn rejects_traversal_and_url_injection() {
        for key in [
            "",
            "/abs/a.jar",
            "../a.jar",
            "packs/../../a.jar",
            "packs//a.jar",
            "packs/",
            "packs/./a.jar",
            "packs\\a.jar",
            "packs/a.jar?x=1",
            "packs/a.jar#frag",
            "C:/packs/a.jar",
            "packs/a:b.jar",
            "packs/\0a.jar",
        ] {
            assert!(validate_object_key(key).is_err(), "{key:?} should fail");
        }
    }

    #[test]
    fn joins_prefixes_without_double_slashes() {
        assert_eq!(join_object_key(None, "a.jar"), "a.jar");
        assert_eq!(join_object_key(Some("releases"), "a.jar"), "releases/a.jar");
        assert_eq!(
            join_object_key(Some("/releases/"), "a.jar"),
            "releases/a.jar"
        );
    }
}
