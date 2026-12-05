//! Store configuration and validation.
//!
//! The config is data, not code: names are slugs, URLs are parsed, paths are
//! absolute, and credential fields hold credential ids only. Loading a config
//! never touches the OS credential store, so it is safe to do before a user is
//! unlocked.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use credential_store::CredentialId;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::error::ArtifactStoreError;
use crate::object::validate_object_key;

/// Default lifetime of a presigned S3 GET URL.
pub const DEFAULT_PRESIGN_TTL_SECS: u64 = 900;
/// Shortest presign lifetime accepted.
pub const MIN_PRESIGN_TTL_SECS: u64 = 30;
/// Longest presign lifetime accepted.
pub const MAX_PRESIGN_TTL_SECS: u64 = 3600;

/// All named stores the provider can resolve.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactStoreConfig {
    /// Stores keyed by the name used in `ArtifactSource::ArtifactStore`.
    #[serde(default)]
    pub stores: BTreeMap<String, StoreConfig>,
    /// Optional proxy URL for HTTP stores and HEAD probes (`http`, `https`,
    /// `socks5h` or `socks5`). Credentials in the URL are never printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
}

impl std::fmt::Debug for ArtifactStoreConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArtifactStoreConfig")
            .field("stores", &self.stores)
            .field("proxy", &self.proxy.as_deref().map(redact_proxy))
            .finish()
    }
}

impl ArtifactStoreConfig {
    /// Builds a config and validates every store.
    pub fn new(stores: BTreeMap<String, StoreConfig>) -> Result<Self, ArtifactStoreError> {
        let config = Self {
            stores,
            proxy: None,
        };
        config.validate()?;
        Ok(config)
    }

    /// Validates every store name and body, plus the proxy URL when set.
    pub fn validate(&self) -> Result<(), ArtifactStoreError> {
        for (name, store) in &self.stores {
            validate_store_name(name)?;
            store.validate(name)?;
        }
        if let Some(proxy) = &self.proxy {
            validate_proxy_url(proxy)?;
        }
        Ok(())
    }

    /// Looks up a store by name.
    pub fn store(&self, name: &str) -> Option<&StoreConfig> {
        self.stores.get(name)
    }

    /// Configured store names in sorted order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.stores.keys().map(String::as_str)
    }

    /// True when no store is configured.
    pub fn is_empty(&self) -> bool {
        self.stores.is_empty()
    }
}

/// One configured store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum StoreConfig {
    /// S3-compatible object storage.
    #[serde(rename_all = "camelCase")]
    S3 {
        /// Endpoint base, e.g. `https://s3.example.com` or a MinIO loopback URL.
        endpoint: String,
        /// Signing region. S3-compatible services still require one.
        region: String,
        /// Bucket name.
        bucket: String,
        /// Optional key prefix inside the bucket.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_prefix: Option<String>,
        /// Use `endpoint/bucket/key` instead of `bucket.endpoint/key`.
        #[serde(default)]
        path_style: bool,
        /// Credential-store id holding the access key/secret JSON.
        credentials: String,
        /// Presigned GET lifetime in seconds.
        #[serde(default = "default_presign_ttl")]
        presign_ttl_secs: u64,
    },
    /// A static HTTP(S) file host.
    #[serde(rename_all = "camelCase")]
    Http {
        /// Public base URL. A trailing slash is optional.
        base_url: String,
        /// Optional credential-store id for a `Bearer` token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bearer: Option<String>,
    },
    /// A directory on this machine.
    #[serde(rename_all = "camelCase")]
    Local {
        /// Absolute root directory.
        root: PathBuf,
    },
}

impl StoreConfig {
    /// Validates one store body under its configured name.
    pub fn validate(&self, name: &str) -> Result<(), ArtifactStoreError> {
        match self {
            Self::S3 {
                endpoint,
                region,
                bucket,
                base_prefix,
                credentials,
                presign_ttl_secs,
                ..
            } => {
                validate_endpoint(name, endpoint)?;
                validate_region(name, region)?;
                validate_bucket(name, bucket)?;
                if let Some(prefix) = base_prefix {
                    let prefix = prefix.trim_end_matches('/');
                    if prefix.is_empty() {
                        return Err(invalid(name, "basePrefix must not be empty when set"));
                    }
                    validate_object_key(prefix).map_err(|error| {
                        invalid(name, &format!("basePrefix is invalid: {error}"))
                    })?;
                }
                validate_credential_id(name, credentials)?;
                if !(MIN_PRESIGN_TTL_SECS..=MAX_PRESIGN_TTL_SECS).contains(presign_ttl_secs) {
                    return Err(invalid(
                        name,
                        &format!(
                            "presignTtlSecs must be between {MIN_PRESIGN_TTL_SECS} and {MAX_PRESIGN_TTL_SECS}"
                        ),
                    ));
                }
            }
            Self::Http { base_url, bearer } => {
                validate_http_base(name, base_url)?;
                if let Some(bearer) = bearer {
                    validate_credential_id(name, bearer)?;
                }
            }
            Self::Local { root } => validate_local_root(name, root)?,
        }
        Ok(())
    }
}

fn default_presign_ttl() -> u64 {
    DEFAULT_PRESIGN_TTL_SECS
}

fn invalid(name: &str, detail: &str) -> ArtifactStoreError {
    ArtifactStoreError::InvalidConfig {
        detail: format!("store `{name}`: {detail}"),
    }
}

/// Store names are the lock-visible identity, so they are strict slugs.
pub fn validate_store_name(name: &str) -> Result<(), ArtifactStoreError> {
    if name.is_empty() || name.len() > 64 {
        return Err(ArtifactStoreError::InvalidConfig {
            detail: "store names must be 1..=64 bytes".to_owned(),
        });
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err(ArtifactStoreError::InvalidConfig {
            detail: format!("store name `{name}` must start with a lowercase letter or digit"),
        });
    }
    if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit() {
        return Err(ArtifactStoreError::InvalidConfig {
            detail: format!("store name `{name}` must end with a lowercase letter or digit"),
        });
    }
    let mut previous_separator = false;
    for &byte in bytes {
        let separator = matches!(byte, b'-' | b'_' | b'.');
        if !(byte.is_ascii_lowercase() || byte.is_ascii_digit() || separator) {
            return Err(ArtifactStoreError::InvalidConfig {
                detail: format!("store name `{name}` has a forbidden character"),
            });
        }
        if separator && previous_separator {
            return Err(ArtifactStoreError::InvalidConfig {
                detail: format!("store name `{name}` has consecutive separators"),
            });
        }
        previous_separator = separator;
    }
    Ok(())
}

fn validate_credential_id(store: &str, value: &str) -> Result<(), ArtifactStoreError> {
    CredentialId::parse(value).map_err(|error| {
        invalid(
            store,
            &format!("credential reference is not a valid credential id: {error}"),
        )
    })?;
    Ok(())
}

fn validate_endpoint(store: &str, value: &str) -> Result<(), ArtifactStoreError> {
    let url = Url::parse(value)
        .map_err(|error| invalid(store, &format!("endpoint is not a URL: {error}")))?;
    validate_service_url(store, &url, "endpoint")?;
    Ok(())
}

fn validate_http_base(store: &str, value: &str) -> Result<(), ArtifactStoreError> {
    let url = Url::parse(value)
        .map_err(|error| invalid(store, &format!("baseUrl is not a URL: {error}")))?;
    validate_service_url(store, &url, "baseUrl")?;
    Ok(())
}

fn validate_service_url(store: &str, url: &Url, field: &str) -> Result<(), ArtifactStoreError> {
    if url.host().is_none() {
        return Err(invalid(store, &format!("{field} has no host")));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(
            store,
            &format!("{field} must not embed credentials"),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid(
            store,
            &format!("{field} must not have a query or fragment"),
        ));
    }
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback(url) => Ok(()),
        "http" => Err(invalid(
            store,
            &format!("{field} must use HTTPS unless it points at loopback"),
        )),
        other => Err(invalid(
            store,
            &format!("{field} uses unsupported scheme `{other}`"),
        )),
    }
}

/// Validate a proxy endpoint used for HTTP stores and HEAD probes.
pub fn validate_proxy_url(raw: &str) -> Result<Url, ArtifactStoreError> {
    let url = Url::parse(raw).map_err(|_| ArtifactStoreError::InvalidConfig {
        detail: "proxy URL is not a valid absolute URL".to_owned(),
    })?;
    if !matches!(url.scheme(), "http" | "https" | "socks5h" | "socks5") {
        return Err(ArtifactStoreError::InvalidConfig {
            detail: "proxy URL must use http, https, socks5h or socks5".to_owned(),
        });
    }
    if url.host().is_none() {
        return Err(ArtifactStoreError::InvalidConfig {
            detail: "proxy URL must name a host".to_owned(),
        });
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ArtifactStoreError::InvalidConfig {
            detail: "proxy URL must not contain a query or fragment".to_owned(),
        });
    }
    Ok(url)
}

fn redact_proxy(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) => {
            let host = url.host_str().unwrap_or("<unknown>");
            match url.port() {
                Some(port) => format!("{}://{host}:{port}", url.scheme()),
                None => format!("{}://{host}", url.scheme()),
            }
        }
        Err(_) => "<invalid proxy>".to_owned(),
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn validate_region(store: &str, region: &str) -> Result<(), ArtifactStoreError> {
    if region.is_empty() || region.len() > 64 {
        return Err(invalid(store, "region must be 1..=64 bytes"));
    }
    if !region
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(invalid(store, "region has a forbidden character"));
    }
    if region.starts_with('-') || region.ends_with('-') {
        return Err(invalid(store, "region must not start or end with `-`"));
    }
    Ok(())
}

fn validate_bucket(store: &str, bucket: &str) -> Result<(), ArtifactStoreError> {
    if !(3..=63).contains(&bucket.len()) {
        return Err(invalid(store, "bucket must be 3..=63 bytes"));
    }
    let bytes = bucket.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err(invalid(
            store,
            "bucket must start with a lowercase letter or digit",
        ));
    }
    if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit() {
        return Err(invalid(
            store,
            "bucket must end with a lowercase letter or digit",
        ));
    }
    if bucket.contains("..") {
        return Err(invalid(store, "bucket must not contain `..`"));
    }
    if !bucket.bytes().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
    }) {
        return Err(invalid(store, "bucket has a forbidden character"));
    }
    Ok(())
}

fn validate_local_root(store: &str, root: &Path) -> Result<(), ArtifactStoreError> {
    if root.as_os_str().is_empty() {
        return Err(invalid(store, "root must not be empty"));
    }
    if !root.is_absolute() {
        return Err(invalid(store, "root must be an absolute path"));
    }
    for component in root.components() {
        if matches!(component, Component::ParentDir) {
            return Err(invalid(store, "root must not contain `..`"));
        }
    }
    if root.exists() && !root.is_dir() {
        return Err(invalid(store, "root exists but is not a directory"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s3() -> StoreConfig {
        StoreConfig::S3 {
            endpoint: "https://s3.example.com".into(),
            region: "auto".into(),
            bucket: "packs".into(),
            base_prefix: Some("releases".into()),
            path_style: true,
            credentials: "api_key:artifact-store.s3".into(),
            presign_ttl_secs: DEFAULT_PRESIGN_TTL_SECS,
        }
    }

    #[test]
    fn parses_named_stores() {
        let root = std::env::temp_dir().join("clyro-artifact-store-config");
        let json = serde_json::json!({
            "stores": {
                "r2": {
                    "kind": "s3",
                    "endpoint": "https://r2.example.com",
                    "region": "auto",
                    "bucket": "packs",
                    "basePrefix": "releases/",
                    "pathStyle": true,
                    "credentials": "api_key:artifact-store.r2"
                },
                "cdn": { "kind": "http", "baseUrl": "https://cdn.example.com/base" },
                "local": { "kind": "local", "root": root }
            }
        });
        let config: ArtifactStoreConfig = serde_json::from_value(json).expect("parse");
        config.validate().expect("valid");
        assert_eq!(config.proxy, None);
        assert_eq!(config.names().collect::<Vec<_>>(), ["cdn", "local", "r2"]);
    }

    #[test]
    fn proxy_roundtrips_and_is_validated() {
        let config = ArtifactStoreConfig {
            stores: BTreeMap::new(),
            proxy: Some("http://user:secret@proxy.example:8080".to_owned()),
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("http://proxy.example:8080"));

        let json = serde_json::to_value(&config).expect("serialize");
        let parsed: ArtifactStoreConfig = serde_json::from_value(json).expect("parse");
        assert_eq!(
            parsed.proxy.as_deref(),
            Some("http://user:secret@proxy.example:8080")
        );

        for raw in [
            "ftp://proxy.example",
            "http://proxy.example/?q=1",
            "not a url",
        ] {
            let bad = ArtifactStoreConfig {
                stores: BTreeMap::new(),
                proxy: Some(raw.to_owned()),
            };
            assert!(bad.validate().is_err(), "{raw} should be rejected");
        }
        ArtifactStoreConfig {
            stores: BTreeMap::new(),
            proxy: Some("socks5h://127.0.0.1:1080".to_owned()),
        }
        .validate()
        .expect("socks5h proxy is valid");
    }

    #[test]
    fn rejects_bad_names_and_credentials() {
        assert!(validate_store_name("R2").is_err());
        assert!(validate_store_name("r2/evil").is_err());
        assert!(validate_store_name("r2..x").is_err());
        assert!(validate_store_name("r2").is_ok());

        let mut store = s3();
        if let StoreConfig::S3 { credentials, .. } = &mut store {
            *credentials = "api_key:bad provider".into();
        }
        assert!(store.validate("r2").is_err());
    }

    #[test]
    fn rejects_unsafe_endpoints_and_buckets() {
        for endpoint in [
            "http://s3.example.com",
            "https://user:pass@s3.example.com",
            "https://s3.example.com/?x=1",
            "ftp://s3.example.com",
        ] {
            let mut store = s3();
            if let StoreConfig::S3 {
                endpoint: value, ..
            } = &mut store
            {
                *value = endpoint.into();
            }
            assert!(store.validate("r2").is_err(), "{endpoint} should fail");
        }

        let mut store = s3();
        if let StoreConfig::S3 { bucket, .. } = &mut store {
            *bucket = "Bad_Bucket".into();
        }
        assert!(store.validate("r2").is_err());
    }

    #[test]
    fn allows_loopback_http_for_tests_and_minio() {
        let mut store = s3();
        if let StoreConfig::S3 { endpoint, .. } = &mut store {
            *endpoint = "http://127.0.0.1:9000".into();
        }
        store.validate("minio").expect("loopback http is fine");
    }

    #[test]
    fn local_root_must_be_absolute_without_parent() {
        let relative = StoreConfig::Local {
            root: PathBuf::from("packs"),
        };
        assert!(relative.validate("local").is_err());
        let parent = StoreConfig::Local {
            root: std::env::temp_dir().join("packs").join("..").join("other"),
        };
        assert!(parent.validate("local").is_err());
    }
}
