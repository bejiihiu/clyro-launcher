//! Real local-store, HTTP-join and S3-presign tests.

use std::collections::BTreeMap;
use std::sync::Arc;

use credential_store::{CredentialId, CredentialStore, MemoryStore, Secret};
use launcher_utils::{HashAlgorithm, hash_file};
use pack_core::{ArtifactHashes, ArtifactSource};
use pack_resolver::ContentProvider;
use provider_artifact_store::{
    ArtifactStoreConfig, ArtifactStoreError, ArtifactStoreProvider, ProvidedArtifact, StoreConfig,
};
use tempfile::TempDir;

fn local_config(root: &std::path::Path) -> ArtifactStoreConfig {
    ArtifactStoreConfig::new(BTreeMap::from([(
        "local".to_owned(),
        StoreConfig::Local {
            root: root.to_path_buf(),
        },
    )]))
    .expect("config")
}

fn http_config(bearer: Option<&str>) -> ArtifactStoreConfig {
    ArtifactStoreConfig::new(BTreeMap::from([(
        "cdn".to_owned(),
        StoreConfig::Http {
            base_url: "https://cdn.example.com/base/".to_owned(),
            bearer: bearer.map(str::to_owned),
        },
    )]))
    .expect("config")
}

fn s3_config() -> ArtifactStoreConfig {
    ArtifactStoreConfig::new(BTreeMap::from([(
        "r2".to_owned(),
        StoreConfig::S3 {
            endpoint: "https://s3.example.com".to_owned(),
            region: "auto".to_owned(),
            bucket: "packs".to_owned(),
            base_prefix: Some("releases/".to_owned()),
            path_style: true,
            credentials: "api_key:artifact-store.r2".to_owned(),
            presign_ttl_secs: 900,
        },
    )]))
    .expect("config")
}

#[tokio::test]
async fn local_store_returns_path_size_and_hash() {
    let dir = TempDir::new().expect("temp");
    let file = dir.path().join("packs").join("a.jar");
    std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
    std::fs::write(&file, b"hello artifact").expect("write");

    let credentials = Arc::new(MemoryStore::new());
    let provider =
        ArtifactStoreProvider::new(local_config(dir.path()), credentials).expect("provider");
    let source = ArtifactSource::ArtifactStore {
        store: "local".to_owned(),
        object: "packs/a.jar".to_owned(),
    };

    let resolved = provider.resolve_file(&source).await.expect("resolve");
    let expected = hash_file(HashAlgorithm::Sha256, &file).expect("hash");

    assert_eq!(resolved.provider.as_str(), "artifact-store");
    assert_eq!(resolved.filename, "a.jar");
    assert_eq!(resolved.size, 14);
    assert_eq!(resolved.hashes.sha256(), Some(expected.as_str()));
    assert_eq!(resolved.url, None);
    let local = resolved.local_path.expect("local path");
    assert!(local.ends_with("a.jar"), "{}", local.display());
    assert_eq!(std::fs::read(&local).expect("read"), b"hello artifact");
    assert!(resolved.distribution_allowed);
}

#[tokio::test]
async fn local_store_verifies_a_provided_hash_and_size() {
    let dir = TempDir::new().expect("temp");
    let file = dir.path().join("a.jar");
    std::fs::write(&file, b"hello").expect("write");
    let provider =
        ArtifactStoreProvider::new(local_config(dir.path()), Arc::new(MemoryStore::new()))
            .expect("provider");
    let source = ArtifactSource::ArtifactStore {
        store: "local".to_owned(),
        object: "a.jar".to_owned(),
    };

    let good = ProvidedArtifact {
        hashes: ArtifactHashes::from_sha256(hash_file(HashAlgorithm::Sha256, &file).expect("hash")),
        size: Some(5),
    };
    provider
        .resolve_file_with(&source, Some(&good))
        .await
        .expect("matching metadata");

    let bad = ProvidedArtifact {
        hashes: ArtifactHashes::from_sha256("0".repeat(64)),
        size: None,
    };
    let error = provider
        .resolve_file_provided(&source, Some(&bad))
        .await
        .expect_err("hash mismatch");
    assert!(matches!(error, ArtifactStoreError::Denied { .. }));
}

#[tokio::test]
async fn local_store_rejects_traversal_and_missing_files() {
    let dir = TempDir::new().expect("temp");
    let provider =
        ArtifactStoreProvider::new(local_config(dir.path()), Arc::new(MemoryStore::new()))
            .expect("provider");

    let traversal = ArtifactSource::ArtifactStore {
        store: "local".to_owned(),
        object: "../outside.jar".to_owned(),
    };
    let error = provider
        .resolve_file_provided(&traversal, None)
        .await
        .expect_err("traversal");
    assert!(matches!(error, ArtifactStoreError::InvalidObject { .. }));

    let missing = ArtifactSource::ArtifactStore {
        store: "local".to_owned(),
        object: "missing.jar".to_owned(),
    };
    let error = provider
        .resolve_file_provided(&missing, None)
        .await
        .expect_err("missing");
    assert!(matches!(error, ArtifactStoreError::NotFound { .. }));
}

#[tokio::test]
async fn http_store_joins_the_base_and_refuses_traversal() {
    let provider = ArtifactStoreProvider::new(http_config(None), Arc::new(MemoryStore::new()))
        .expect("provider");

    let source = ArtifactSource::ArtifactStore {
        store: "cdn".to_owned(),
        object: "packs/a b.jar".to_owned(),
    };
    let known_size = ProvidedArtifact {
        size: Some(1),
        ..ProvidedArtifact::default()
    };
    let resolved = provider
        .resolve_file_with(&source, Some(&known_size))
        .await
        .expect("resolve");
    assert_eq!(
        resolved.url.as_deref(),
        Some("https://cdn.example.com/base/packs/a%20b.jar")
    );
    assert_eq!(resolved.local_path, None);

    for object in ["../a.jar", "packs//a.jar", "a.jar?token=1", "a.jar#frag"] {
        let bad = ArtifactSource::ArtifactStore {
            store: "cdn".to_owned(),
            object: object.to_owned(),
        };
        let error = provider
            .resolve_file_provided(&bad, None)
            .await
            .expect_err(object);
        assert!(matches!(error, ArtifactStoreError::InvalidObject { .. }));
    }
}

#[tokio::test]
async fn http_bearer_is_read_but_never_serialized() {
    let store = Arc::new(MemoryStore::new());
    let id = CredentialId::api_key("artifact-store.cdn").expect("id");
    store
        .set(&id, Secret::new("private-token"))
        .await
        .expect("store");
    let provider =
        ArtifactStoreProvider::new(http_config(Some("api_key:artifact-store.cdn")), store)
            .expect("provider");

    let request = provider
        .resolve_http_request("cdn", "packs/a.jar")
        .await
        .expect("request");
    assert_eq!(
        request.url.as_str(),
        "https://cdn.example.com/base/packs/a.jar"
    );
    assert_eq!(request.authorization_header(), Some("Bearer private-token"));

    let debug = format!("{request:?}");
    assert!(!debug.contains("private-token"));
    assert!(debug.contains("[REDACTED]"));

    let source = ArtifactSource::ArtifactStore {
        store: "cdn".to_owned(),
        object: "packs/a.jar".to_owned(),
    };
    let known_size = ProvidedArtifact {
        size: Some(1),
        ..ProvidedArtifact::default()
    };
    let resolved = provider
        .resolve_file_with(&source, Some(&known_size))
        .await
        .expect("resolve");
    let url = resolved.url.expect("url");
    assert!(!url.contains("private-token"));
}

#[tokio::test]
async fn s3_store_presigns_and_redacts_the_secret() {
    let store = Arc::new(MemoryStore::new());
    let id = CredentialId::api_key("artifact-store.r2").expect("id");
    store
        .set(
            &id,
            Secret::new(r#"{"accessKeyId":"AKIAEXAMPLE","secretAccessKey":"super-secret-value"}"#),
        )
        .await
        .expect("store");
    let provider = ArtifactStoreProvider::new(s3_config(), store).expect("provider");

    let source = ArtifactSource::ArtifactStore {
        store: "r2".to_owned(),
        object: "a b.jar".to_owned(),
    };
    let known_size = ProvidedArtifact {
        size: Some(1),
        ..ProvidedArtifact::default()
    };
    let resolved = provider
        .resolve_file_with(&source, Some(&known_size))
        .await
        .expect("presign");
    let debug = format!("{resolved:?}");
    let url = resolved.url.expect("url");

    assert!(url.starts_with("https://s3.example.com/packs/releases/a%20b.jar?"));
    assert!(url.contains("X-Amz-Signature="));
    assert!(!url.contains("super-secret-value"));
    assert!(!debug.contains("super-secret-value"));
}

#[tokio::test]
async fn http_store_heads_the_object_when_no_size_is_known() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut buffer = [0u8; 1024];
        let _ = stream.read(&mut buffer).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4321\r\nConnection: close\r\n\r\n")
            .await
            .expect("write");
    });

    let config = ArtifactStoreConfig::new(BTreeMap::from([(
        "cdn".to_owned(),
        StoreConfig::Http {
            base_url: format!("http://{addr}/base/"),
            bearer: None,
        },
    )]))
    .expect("config");
    let provider =
        ArtifactStoreProvider::new(config, Arc::new(MemoryStore::new())).expect("provider");
    let source = ArtifactSource::ArtifactStore {
        store: "cdn".to_owned(),
        object: "packs/a.jar".to_owned(),
    };
    let resolved = provider.resolve_file(&source).await.expect("resolve");
    assert_eq!(resolved.size, 4321);
    assert!(resolved.hashes.is_empty(), "a HEAD never invents a hash");
    server.await.expect("server");
}

#[tokio::test]
async fn unknown_store_is_typed() {
    let provider = ArtifactStoreProvider::new(http_config(None), Arc::new(MemoryStore::new()))
        .expect("provider");
    let source = ArtifactSource::ArtifactStore {
        store: "nope".to_owned(),
        object: "a.jar".to_owned(),
    };
    let error = provider
        .resolve_file_provided(&source, None)
        .await
        .expect_err("unknown");
    assert_eq!(error.code(), "artifact_store_unknown");
    assert!(matches!(error, ArtifactStoreError::UnknownStore { .. }));

    let provider_error = pack_resolver::ProviderError::from(error);
    assert_eq!(provider_error.code(), "provider_not_found");
}

#[tokio::test]
async fn missing_credential_error_does_not_leak_a_value() {
    let provider = ArtifactStoreProvider::new(http_config(None), Arc::new(MemoryStore::new()))
        .expect("provider");
    let source = ArtifactSource::ArtifactStore {
        store: "cdn".to_owned(),
        object: "a.jar".to_owned(),
    };
    // No bearer configured, so this succeeds; now ask the S3 store without a secret.
    provider
        .resolve_file(&source)
        .await
        .expect("public resolve");

    let s3 =
        ArtifactStoreProvider::new(s3_config(), Arc::new(MemoryStore::new())).expect("provider");
    let source = ArtifactSource::ArtifactStore {
        store: "r2".to_owned(),
        object: "a.jar".to_owned(),
    };
    let error = s3
        .resolve_file_provided(&source, None)
        .await
        .expect_err("missing credential");
    let text = error.to_string();
    assert!(!text.contains("super-secret"));
    assert!(matches!(error, ArtifactStoreError::Credential { .. }));
}

/// A loopback listener that counts accepted connections and drops each one, so
/// a request through it fails fast without any real network.
async fn counting_listener() -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::AtomicUsize;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(stream);
        }
    });
    (addr, hits)
}

#[tokio::test]
async fn s3_metadata_probe_uses_the_configured_proxy() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    // The origin would answer a direct HEAD; the proxy records that the request
    // was routed. Both are loopback listeners, so nothing leaves the machine.
    let (origin, origin_hits) = counting_listener().await;
    let (proxy, proxy_hits) = counting_listener().await;

    let config = ArtifactStoreConfig {
        stores: BTreeMap::from([(
            "r2".to_owned(),
            StoreConfig::S3 {
                endpoint: format!("http://{origin}"),
                region: "auto".to_owned(),
                bucket: "packs".to_owned(),
                base_prefix: None,
                path_style: true,
                credentials: "api_key:artifact-store.r2".to_owned(),
                presign_ttl_secs: 900,
            },
        )]),
        proxy: Some(format!("http://{proxy}")),
    };
    config.validate().expect("loopback endpoint and proxy");

    let store = Arc::new(MemoryStore::new());
    let id = CredentialId::api_key("artifact-store.r2").expect("id");
    store
        .set(
            &id,
            Secret::new(r#"{"accessKeyId":"AKIAEXAMPLE","secretAccessKey":"super-secret-value"}"#),
        )
        .await
        .expect("store");
    let provider = ArtifactStoreProvider::new(config, store).expect("provider");

    let source = ArtifactSource::ArtifactStore {
        store: "r2".to_owned(),
        object: "a.jar".to_owned(),
    };
    let resolved = provider.resolve_file(&source).await.expect("presign works");
    assert_eq!(resolved.size, 0, "a failed HEAD never invents a size");
    assert!(
        resolved.url.expect("url").contains("X-Amz-Signature="),
        "signing stays local even with a proxy"
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        while proxy_hits.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the HEAD request went through the configured proxy");
    assert_eq!(
        origin_hits.load(Ordering::SeqCst),
        0,
        "the S3 origin must not be contacted directly"
    );
}
