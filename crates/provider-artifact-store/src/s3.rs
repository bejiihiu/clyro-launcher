//! S3-compatible presigning through `object_store`.
//!
//! `object_store` owns the SigV4 canonicalisation and query encoding. We only
//! hand it a static credential from the OS store and a short lifetime, then
//! return the resulting URL. No request body is fetched here.
//!
//! # Proxy
//!
//! The configured proxy goes into the S3 builder's HTTP client
//! (`AmazonS3Builder::with_proxy_url`), so the metadata `HEAD` used to discover a
//! missing object size is proxied like every other launcher request.
//!
//! Presigning itself is a local computation: with static credentials the signer
//! only builds the authorizer and signs the already-known path URL, so there is
//! no socket to route and no hook to look for. The presigned URL is later fetched
//! by the caller's transport (the download manager), which carries the same proxy
//! through its own configuration. In other words: metadata and HEAD are proxied
//! here, the GET of the body is proxied by whoever performs it, and signing needs
//! no proxy at all.

use std::time::Duration;

use credential_store::Secret;
use object_store::ObjectStoreExt;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path as ObjectPath;
use object_store::signer::{Method, Signer};
use serde::Deserialize;
use url::Url;

use crate::error::{ArtifactStoreError, backend_message};

/// Static S3 credentials parsed from the credential store.
///
/// Values are wrapped in [`Secret`], so `Debug` stays redacted and no field can
/// accidentally be serialized into a lock or a log.
#[derive(Debug)]
pub struct S3Credentials {
    access_key_id: Secret,
    secret_access_key: Secret,
    session_token: Option<Secret>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CredentialDocument {
    #[serde(alias = "access_key_id")]
    access_key_id: String,
    #[serde(alias = "secret_access_key")]
    secret_access_key: String,
    #[serde(default, alias = "session_token")]
    session_token: Option<String>,
}

impl S3Credentials {
    /// Parses the JSON document stored under the configured credential id.
    ///
    /// Shape: `{"accessKeyId": "...", "secretAccessKey": "...",
    /// "sessionToken": "..."}`. `sessionToken` is optional.
    pub fn from_json(store: &str, document: &str) -> Result<Self, ArtifactStoreError> {
        let parsed: CredentialDocument =
            serde_json::from_str(document).map_err(|_| ArtifactStoreError::Credential {
                store: store.to_owned(),
                reason: "credential is not a valid S3 credential document".to_owned(),
            })?;

        let access_key_id = validate_part(store, "accessKeyId", parsed.access_key_id)?;
        let secret_access_key = validate_part(store, "secretAccessKey", parsed.secret_access_key)?;
        let session_token = parsed
            .session_token
            .map(|value| validate_part(store, "sessionToken", value))
            .transpose()?;

        Ok(Self {
            access_key_id: Secret::new(access_key_id),
            secret_access_key: Secret::new(secret_access_key),
            session_token: session_token.map(Secret::new),
        })
    }
}

fn validate_part(store: &str, field: &str, value: String) -> Result<String, ArtifactStoreError> {
    if value.is_empty() {
        return Err(ArtifactStoreError::Credential {
            store: store.to_owned(),
            reason: format!("{field} is empty"),
        });
    }
    if value.chars().any(|ch| ch.is_control()) {
        return Err(ArtifactStoreError::Credential {
            store: store.to_owned(),
            reason: format!("{field} contains a control character"),
        });
    }
    Ok(value)
}

/// One S3 bucket configured for presigning.
pub(crate) struct S3Signer {
    store: String,
    inner: object_store::aws::AmazonS3,
    ttl: Duration,
}

impl S3Signer {
    /// Builds the signer for one store. The endpoint scheme decides whether
    /// plain HTTP is allowed; `proxy` is the already-validated store proxy.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build(
        store: &str,
        endpoint: &str,
        region: &str,
        bucket: &str,
        path_style: bool,
        ttl_secs: u64,
        proxy: Option<&str>,
        credentials: &S3Credentials,
    ) -> Result<Self, ArtifactStoreError> {
        let endpoint_url =
            Url::parse(endpoint).map_err(|error| ArtifactStoreError::InvalidConfig {
                detail: format!("store `{store}`: endpoint is not a URL: {error}"),
            })?;

        let mut builder = AmazonS3Builder::new()
            .with_bucket_name(bucket)
            .with_region(region)
            .with_endpoint(endpoint)
            .with_access_key_id(credentials.access_key_id.expose())
            .with_secret_access_key(credentials.secret_access_key.expose())
            .with_allow_http(endpoint_url.scheme() == "http")
            .with_virtual_hosted_style_request(!path_style);
        if let Some(proxy) = proxy {
            // object_store builds its reqwest client with `Proxy::all`, so this
            // covers the metadata HEAD. Presigning is offline and unaffected.
            crate::config::validate_proxy_url(proxy)?;
            builder = builder.with_proxy_url(proxy);
        }
        if let Some(token) = &credentials.session_token {
            builder = builder.with_token(token.expose());
        }

        let inner = builder
            .build()
            .map_err(|error| ArtifactStoreError::Network {
                store: store.to_owned(),
                message: format!("could not configure S3: {}", backend_message(&error)),
            })?;

        Ok(Self {
            store: store.to_owned(),
            inner,
            ttl: Duration::from_secs(ttl_secs),
        })
    }

    /// Reads the object size with a HEAD request.
    ///
    /// Only called when the caller did not supply a size. It returns the size the
    /// store reports; it never computes or guesses a digest.
    pub(crate) async fn head_size(&self, key: &str) -> Result<u64, ArtifactStoreError> {
        let path = ObjectPath::from(key);
        self.inner
            .head(&path)
            .await
            .map(|meta| meta.size)
            .map_err(|error| ArtifactStoreError::Network {
                store: self.store.clone(),
                message: format!("could not stat the object: {}", backend_message(&error)),
            })
    }

    /// Signs a GET for one bucket-relative key.
    pub(crate) async fn presign_get(&self, key: &str) -> Result<Url, ArtifactStoreError> {
        let path = ObjectPath::from(key);
        self.inner
            .signed_url(Method::GET, &path, self.ttl)
            .await
            .map_err(|error| ArtifactStoreError::Network {
                store: self.store.clone(),
                message: format!("could not sign the object URL: {}", backend_message(&error)),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREDENTIALS: &str =
        r#"{"accessKeyId":"AKIAEXAMPLE","secretAccessKey":"super-secret","sessionToken":"token"}"#;

    #[test]
    fn debug_never_prints_secrets() {
        let credentials = S3Credentials::from_json("r2", CREDENTIALS).expect("parse");
        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("super-secret"));
        assert!(!rendered.contains("AKIAEXAMPLE"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn rejects_empty_and_multiline_parts() {
        for document in [
            r#"{"accessKeyId":"","secretAccessKey":"x"}"#,
            r#"{"accessKeyId":"a","secretAccessKey":""}"#,
            r#"{"accessKeyId":"a\nb","secretAccessKey":"x"}"#,
        ] {
            assert!(
                S3Credentials::from_json("r2", document).is_err(),
                "{document}"
            );
        }
    }

    #[tokio::test]
    async fn presigning_works_with_a_configured_proxy() {
        // The presign path is offline: handing the builder a proxy must still
        // produce a signed URL without touching the network.
        let credentials = S3Credentials::from_json("r2", CREDENTIALS).expect("parse");
        let signer = S3Signer::build(
            "r2",
            "https://s3.example.com",
            "auto",
            "packs",
            true,
            600,
            Some("socks5h://127.0.0.1:1080"),
            &credentials,
        )
        .expect("build");
        let url = signer.presign_get("a.jar").await.expect("sign");
        assert_eq!(url.host_str(), Some("s3.example.com"));
        assert!(url.query().expect("query").contains("X-Amz-Signature="));
    }

    #[test]
    fn an_invalid_proxy_is_rejected_before_the_client_is_built() {
        let credentials = S3Credentials::from_json("r2", CREDENTIALS).expect("parse");
        for proxy in [
            "ftp://proxy.example",
            "not a url",
            "http://proxy.example/?x=1",
        ] {
            let error = S3Signer::build(
                "r2",
                "https://s3.example.com",
                "auto",
                "packs",
                true,
                900,
                Some(proxy),
                &credentials,
            )
            .err()
            .unwrap_or_else(|| panic!("`{proxy}` should be rejected"));
            assert!(error.to_string().contains("proxy"), "{error}");
        }
    }

    #[tokio::test]
    async fn presigns_a_path_style_get_without_network() {
        let credentials = S3Credentials::from_json("r2", CREDENTIALS).expect("parse");
        let signer = S3Signer::build(
            "r2",
            "https://s3.example.com",
            "auto",
            "packs",
            true,
            900,
            None,
            &credentials,
        )
        .expect("build");
        let url = signer.presign_get("releases/a b.jar").await.expect("sign");

        assert_eq!(url.host_str(), Some("s3.example.com"));
        assert_eq!(url.path(), "/packs/releases/a%20b.jar");
        let query = url.query().expect("signed query");
        assert!(query.contains("X-Amz-Signature="), "{query}");
        assert!(query.contains("X-Amz-Credential="), "{query}");
        assert!(query.contains("X-Amz-Expires=900"), "{query}");
    }
}
