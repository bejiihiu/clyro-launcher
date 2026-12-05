//! End-to-end direct HTTP tests against a local origin.
//!
//! The local server is the only test double. HEAD/GET fallback, redirects and
//! trust checks all run against real sockets and real reqwest.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use pack_core::{ArtifactHashes, ArtifactSource};
use pack_resolver::{ContentProvider, ProviderError};
use pack_security::{TrustPolicy, TrustViolation};
use provider_direct_http::{
    DirectHttpConfig, DirectHttpError, DirectHttpProvider, ProvidedMetadata,
};
use support::{Request, Response, TestServer};

fn loopback_policy() -> TrustPolicy {
    TrustPolicy {
        allowed_hosts: vec!["127.0.0.1".into(), "localhost".into()],
        allow_unknown_hosts: false,
        require_https: true,
        allow_loopback_http: true,
        max_redirects: 5,
        require_signature: false,
    }
}

fn config(trust: TrustPolicy) -> DirectHttpConfig {
    DirectHttpConfig {
        trust,
        request_timeout: Duration::from_secs(5),
        ..DirectHttpConfig::default()
    }
}

fn provider(trust: TrustPolicy) -> DirectHttpProvider {
    DirectHttpProvider::new(config(trust)).expect("provider")
}

fn head_ok(path: &str) -> Response {
    if path == "/artifact.jar" {
        Response::new(200)
            .header("Content-Length", "1234")
            .header("Content-Type", "application/java-archive")
            .header(
                "Content-Disposition",
                "attachment; filename=\"server-name.jar\"",
            )
    } else {
        Response::new(404)
    }
}

#[tokio::test]
async fn head_success_reads_headers_only() {
    let server = TestServer::start(|request: &Request| {
        head_ok(request.path.split('?').next().unwrap_or_default())
    })
    .await;
    let provider = provider(loopback_policy());
    let metadata = provider
        .resolve_url(&server.url("/artifact.jar"))
        .await
        .expect("resolved");
    assert_eq!(metadata.size, Some(1234));
    assert_eq!(metadata.filename, "server-name.jar");
    assert_eq!(
        metadata.content_type.as_deref(),
        Some("application/java-archive")
    );
    assert_eq!(metadata.redirects, 0);
    assert!(metadata.trust.is_trusted());
    assert_eq!(server.request_count(), 1);
    assert_eq!(server.requests()[0].method, "HEAD");
}

#[tokio::test]
async fn head_not_allowed_falls_back_to_a_range_get() {
    let server = TestServer::start(|request: &Request| {
        if request.method == "HEAD" {
            return Response::new(405);
        }
        assert_eq!(
            request.headers.get("range").map(String::as_str),
            Some("bytes=0-0")
        );
        Response::new(206)
            .header("Content-Range", "bytes 0-0/4321")
            .header("Content-Length", "1")
            .body_bytes(vec![0u8])
    })
    .await;
    let provider = provider(loopback_policy());
    let metadata = provider
        .resolve_url(&server.url("/artifact.jar"))
        .await
        .expect("resolved");
    assert_eq!(metadata.size, Some(4321));
    assert_eq!(metadata.filename, "artifact.jar");
    let methods: Vec<_> = server
        .requests()
        .iter()
        .map(|request| request.method.clone())
        .collect();
    assert_eq!(methods, ["HEAD", "GET"]);
}

#[tokio::test]
async fn content_disposition_extended_filename_is_decoded() {
    let server = TestServer::start(|_request| {
        Response::new(200).header("Content-Length", "10").header(
            "Content-Disposition",
            "attachment; filename*=UTF-8''my%20mod.jar",
        )
    })
    .await;
    let provider = provider(loopback_policy());
    let metadata = provider
        .resolve_url(&server.url("/artifact.jar"))
        .await
        .expect("resolved");
    assert_eq!(metadata.filename, "my mod.jar");
}

#[tokio::test]
async fn unknown_size_stays_unknown_instead_of_zero() {
    let server = TestServer::start(|_request| Response::new(200).without_content_length()).await;
    let provider = provider(loopback_policy());
    let metadata = provider
        .resolve_url(&server.url("/artifact.jar"))
        .await
        .expect("resolved");
    assert_eq!(metadata.size, None);
    assert_eq!(metadata.filename, "artifact.jar");
}

#[tokio::test]
async fn redirect_within_the_allowed_hosts_is_followed() {
    let target = TestServer::start(|_request| {
        Response::new(200).header("Content-Length", "99").header(
            "Content-Disposition",
            "attachment; filename=\"redirected.jar\"",
        )
    })
    .await;
    let destination = target.url("/artifact.jar");
    let front =
        TestServer::start(move |_request| Response::new(302).header("Location", &destination))
            .await;
    let provider = provider(loopback_policy());
    let metadata = provider
        .resolve_url(&front.url("/start"))
        .await
        .expect("resolved");
    assert_eq!(metadata.redirects, 1);
    assert_eq!(metadata.filename, "redirected.jar");
    assert!(metadata.final_url.as_str().starts_with(&target.url("/")));
}

#[tokio::test]
async fn redirect_to_a_host_outside_the_allowlist_is_blocked() {
    let target = Arc::new(Mutex::new(String::new()));
    let handler_target = Arc::clone(&target);
    let server = TestServer::start(move |_request| {
        let location = handler_target.lock().expect("target").clone();
        Response::new(302).header("Location", &location)
    })
    .await;
    *target.lock().expect("target") = server.url_with_host("localhost", "/artifact.jar");

    let provider = provider(TrustPolicy {
        allowed_hosts: vec!["127.0.0.1".into()],
        allow_unknown_hosts: false,
        require_https: true,
        allow_loopback_http: true,
        max_redirects: 5,
        require_signature: false,
    });
    let error = provider
        .resolve_url(&server.url_with_host("127.0.0.1", "/start"))
        .await
        .expect_err("blocked redirect");
    assert!(
        matches!(
            error,
            DirectHttpError::Trust(TrustViolation::BlockedHost { .. })
        ),
        "got {error:?}"
    );
}

#[tokio::test]
async fn redirect_into_cloud_metadata_is_blocked() {
    // unknown hosts are allowed here on purpose: the guard, not the allowlist,
    // is what has to stop the hop into link-local space
    let server = TestServer::start(|_request| {
        Response::new(302).header("Location", "http://169.254.169.254/latest/meta-data/")
    })
    .await;
    let provider = provider(TrustPolicy {
        allow_unknown_hosts: true,
        ..loopback_policy()
    });
    let error = provider
        .resolve_url(&server.url("/start"))
        .await
        .expect_err("metadata redirect");
    assert!(
        matches!(
            error,
            DirectHttpError::Trust(TrustViolation::BlockedHost { ref host })
                if host == "169.254.169.254"
        ),
        "got {error:?}"
    );
    assert_eq!(server.request_count(), 1, "the metadata host was contacted");
}

#[tokio::test]
async fn blocked_host_is_rejected_before_a_request() {
    let server = TestServer::start(|_request| Response::new(200)).await;
    let provider = provider(TrustPolicy {
        allowed_hosts: vec!["example.com".into()],
        allow_unknown_hosts: false,
        allow_loopback_http: true,
        ..TrustPolicy::default()
    });
    let error = provider
        .resolve_url(&server.url("/artifact.jar"))
        .await
        .expect_err("blocked host");
    assert!(matches!(
        error,
        DirectHttpError::Trust(TrustViolation::BlockedHost { .. })
    ));
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn plain_http_is_rejected_outside_loopback() {
    let provider = provider(TrustPolicy {
        allowed_hosts: vec!["example.com".into()],
        allow_unknown_hosts: false,
        require_https: true,
        ..TrustPolicy::default()
    });
    let error = provider
        .resolve_url("http://example.com/artifact.jar")
        .await
        .expect_err("http rejected");
    assert!(matches!(
        error,
        DirectHttpError::Trust(TrustViolation::InsecureScheme { .. })
    ));
}

#[tokio::test]
async fn userinfo_is_rejected() {
    let provider = provider(TrustPolicy {
        allowed_hosts: vec!["example.com".into()],
        allow_unknown_hosts: false,
        ..TrustPolicy::default()
    });
    let error = provider
        .resolve_url("https://user:pass@example.com/artifact.jar")
        .await
        .expect_err("userinfo rejected");
    assert!(matches!(
        error,
        DirectHttpError::Trust(TrustViolation::UserInfoNotAllowed)
    ));
}

#[tokio::test]
async fn loopback_http_is_allowed_in_test_configuration() {
    let server =
        TestServer::start(|_request| Response::new(200).header("Content-Length", "7")).await;
    let provider = provider(loopback_policy());
    let metadata = provider
        .resolve_url(&server.url("/artifact.jar"))
        .await
        .expect("loopback allowed");
    assert!(metadata.trust.is_trusted());
    assert!(
        metadata
            .trust
            .warnings
            .iter()
            .any(|warning| matches!(warning, pack_security::TrustWarning::PlainHttp { .. }))
    );
}

#[tokio::test]
async fn not_found_and_forbidden_are_typed() {
    let not_found = TestServer::start(|_request| Response::new(404)).await;
    let provider = provider(loopback_policy());
    let error = provider
        .resolve_url(&not_found.url("/missing.jar"))
        .await
        .expect_err("404");
    assert!(matches!(error, DirectHttpError::NotFound { .. }));

    let forbidden = TestServer::start(|_request| Response::new(403)).await;
    let error = provider
        .resolve_url(&forbidden.url("/private.jar"))
        .await
        .expect_err("403");
    assert!(matches!(error, DirectHttpError::Forbidden { .. }));
}

#[tokio::test]
async fn provider_file_preserves_caller_hashes_and_uses_expected_size() {
    let server = TestServer::start(|_request| Response::new(200).without_content_length()).await;
    let provider = provider(loopback_policy());
    let source = ArtifactSource::Direct {
        url: server.url("/artifact.jar"),
    };
    let sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    let provided = ProvidedMetadata {
        hashes: ArtifactHashes::from_sha256(sha256),
        expected_size: Some(777),
    };
    let resolved = provider
        .resolve_file_with(&source, &provided)
        .await
        .expect("resolved");
    assert_eq!(resolved.size, 777);
    assert_eq!(resolved.hashes.sha256.as_deref(), Some(sha256));
    assert_eq!(resolved.filename, "artifact.jar");
    assert_eq!(resolved.project.project_id, source_url(&source));
}

#[tokio::test]
async fn resolve_file_rejects_a_foreign_source() {
    let provider = provider(loopback_policy());
    let source = ArtifactSource::Embedded {
        path: "objects/a.jar".into(),
    };
    let error = provider.resolve_file(&source).await.expect_err("foreign");
    assert!(matches!(error, ProviderError::Unsupported { .. }));
}

fn source_url(source: &ArtifactSource) -> String {
    match source {
        ArtifactSource::Direct { url } => url.clone(),
        _ => String::new(),
    }
}
