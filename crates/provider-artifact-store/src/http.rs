//! HTTP base-URL joining and bearer-token handling.
//!
//! `Url::join` is not used here: it normalizes `..` and lets a key change the
//! host in surprising ways. Instead the key is validated once and each segment
//! is pushed onto the base path, which percent-encodes it and cannot touch the
//! query or fragment.

use url::Url;

use crate::error::ArtifactStoreError;
use crate::object::validate_object_key;

/// Appends an already-validated object key to an HTTP base URL.
pub(crate) fn join_object_url(
    store: &str,
    base: &Url,
    object: &str,
) -> Result<Url, ArtifactStoreError> {
    validate_object_key(object)?;

    let mut url = base.clone();
    {
        let mut segments =
            url.path_segments_mut()
                .map_err(|_| ArtifactStoreError::InvalidConfig {
                    detail: format!("store `{store}`: baseUrl cannot be a base URL"),
                })?;
        segments.pop_if_empty();
        for segment in object.split('/') {
            segments.push(segment);
        }
    }
    Ok(url)
}

/// Builds a single-line `Authorization` value from a stored bearer token.
pub(crate) fn bearer_header(store: &str, token: &str) -> Result<String, ArtifactStoreError> {
    if token.is_empty() {
        return Err(ArtifactStoreError::Credential {
            store: store.to_owned(),
            reason: "bearer token is empty".to_owned(),
        });
    }
    if token
        .chars()
        .any(|ch| ch == '\r' || ch == '\n' || ch.is_control())
    {
        return Err(ArtifactStoreError::Credential {
            store: store.to_owned(),
            reason: "bearer token is not a single header line".to_owned(),
        });
    }
    Ok(format!("Bearer {token}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(value: &str) -> Url {
        Url::parse(value).expect("test URL")
    }

    #[test]
    fn joins_with_or_without_a_trailing_slash() {
        for raw in [
            "https://cdn.example.com/base",
            "https://cdn.example.com/base/",
            "https://cdn.example.com",
        ] {
            let url = join_object_url("cdn", &base(raw), "packs/a.jar").expect("join");
            assert_eq!(
                url.as_str(),
                if raw.ends_with("/base") || raw.ends_with("/base/") {
                    "https://cdn.example.com/base/packs/a.jar"
                } else {
                    "https://cdn.example.com/packs/a.jar"
                },
                "{raw}"
            );
        }
    }

    #[test]
    fn percent_encodes_segments_without_touching_the_query() {
        let url = join_object_url(
            "cdn",
            &base("https://cdn.example.com/base/"),
            "packs/a b.jar",
        )
        .expect("join");
        assert_eq!(url.as_str(), "https://cdn.example.com/base/packs/a%20b.jar");
        assert!(url.query().is_none());
    }

    #[test]
    fn rejects_traversal_and_query_injection() {
        for object in ["../secret", "packs/../../secret", "a?token=1", "a#frag"] {
            assert!(
                join_object_url("cdn", &base("https://cdn.example.com/base/"), object).is_err(),
                "{object}"
            );
        }
    }

    #[test]
    fn bearer_must_be_a_single_line() {
        assert_eq!(bearer_header("cdn", "abc").expect("header"), "Bearer abc");
        assert!(bearer_header("cdn", "a\r\nX: y").is_err());
        assert!(bearer_header("cdn", "").is_err());
    }
}
