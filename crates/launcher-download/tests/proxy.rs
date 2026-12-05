//! Proxy passthrough against a real local forward proxy.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use launcher_db::Database;
use launcher_download::{
    DownloadManager, DownloadManagerConfig, DownloadState, DownloadTask, HttpConfig, HttpTransport,
    Transport, TransportError,
};
use launcher_utils::{HashAlgorithm, RetryPolicy, hash_reader};
use support::{Response, TestProxy, TestServer};
use tempfile::TempDir;

fn sha256(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha256, bytes).expect("hash")
}

fn config() -> DownloadManagerConfig {
    DownloadManagerConfig {
        global_concurrency: 2,
        per_host_concurrency: 2,
        retry: RetryPolicy {
            max_attempts: 2,
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(20),
            jitter: false,
        },
        progress_interval: Duration::from_millis(5),
        reserve_bytes: 0,
        ..DownloadManagerConfig::default()
    }
}

async fn manager_with(dir: &Path, transport: Arc<dyn Transport>) -> DownloadManager {
    let database = Database::open(dir.join("downloads.db")).expect("database");
    DownloadManager::open_with(config(), database, transport, None)
        .await
        .expect("manager")
}

#[tokio::test]
async fn download_uses_the_configured_proxy() {
    let body = b"proxied bytes".to_vec();
    let origin = TestServer::start({
        let body = body.clone();
        move |_| Response::new(200).body(body.clone())
    })
    .await;
    let proxy = TestProxy::start().await;

    let transport = HttpTransport::new(HttpConfig {
        proxy: Some(proxy.url()),
        ..HttpConfig::default()
    })
    .expect("proxy transport");
    assert_eq!(
        transport.proxy_endpoint().as_deref(),
        Some(proxy.url().as_str())
    );

    let dir = TempDir::new().expect("tempdir");
    let mgr = manager_with(dir.path(), Arc::new(transport)).await;
    mgr.start().expect("start");

    let destination = dir.path().join("out/file.bin");
    let task = DownloadTask::new(origin.url("/file.bin"), &destination)
        .with_expected_size(body.len() as u64)
        .with_expected_sha256(sha256(&body));
    let id = mgr.enqueue(task).await.expect("enqueue");

    assert_eq!(mgr.wait(&id).await.expect("wait"), DownloadState::Completed);
    assert_eq!(std::fs::read(&destination).expect("read"), body);

    // the origin itself never saw an absolute-form target; the proxy did
    assert_eq!(origin.request_count(), 1);
    let targets = proxy.targets();
    assert_eq!(targets.len(), 1);
    assert!(
        targets[0].starts_with(&origin.url("/file.bin")),
        "proxy saw {}",
        targets[0]
    );
}

#[tokio::test]
async fn invalid_proxy_is_rejected_before_any_request() {
    let error = HttpTransport::new(HttpConfig {
        proxy: Some("ftp://proxy.example".to_owned()),
        ..HttpConfig::default()
    })
    .expect_err("ftp proxy must be rejected");
    assert!(matches!(error, TransportError::InvalidProxy { .. }));

    let error = HttpTransport::new(HttpConfig {
        proxy: Some("http://".to_owned()),
        ..HttpConfig::default()
    })
    .expect_err("hostless proxy must be rejected");
    assert!(matches!(error, TransportError::InvalidProxy { .. }));
}

#[tokio::test]
async fn socks5h_proxy_config_is_accepted() {
    let transport = HttpTransport::new(HttpConfig {
        proxy: Some("socks5h://127.0.0.1:1080".to_owned()),
        ..HttpConfig::default()
    })
    .expect("socks5h transport");
    assert_eq!(
        transport.proxy_endpoint().as_deref(),
        Some("socks5h://127.0.0.1:1080")
    );
}
