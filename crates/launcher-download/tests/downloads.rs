//! Integration tests for the download manager against a real local HTTP server.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use launcher_db::Database;
use launcher_download::{
    DownloadError, DownloadEvent, DownloadManager, DownloadManagerConfig, DownloadState,
    DownloadTask, ErrorCategory, HttpConfig, HttpTransport, Transport,
};
use launcher_utils::{HashAlgorithm, RetryPolicy, hash_reader};
use support::{Response, TestServer};
use tempfile::TempDir;

fn sha256(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha256, bytes).expect("hash")
}

fn fast_retry() -> RetryPolicy {
    RetryPolicy {
        max_attempts: 3,
        base_delay: Duration::from_millis(5),
        max_delay: Duration::from_millis(20),
        jitter: false,
    }
}

fn config() -> DownloadManagerConfig {
    DownloadManagerConfig {
        global_concurrency: 4,
        per_host_concurrency: 4,
        retry: fast_retry(),
        progress_interval: Duration::from_millis(5),
        reserve_bytes: 0,
        ..DownloadManagerConfig::default()
    }
}

async fn manager(dir: &Path, config: DownloadManagerConfig) -> DownloadManager {
    manager_with(dir, config, Arc::new(default_transport()), None).await
}

async fn manager_with(
    dir: &Path,
    config: DownloadManagerConfig,
    transport: Arc<dyn Transport>,
    cas: Option<launcher_storage::CasStore>,
) -> DownloadManager {
    let database = Database::open(dir.join("downloads.db")).expect("database");
    DownloadManager::open_with(config, database, transport, cas)
        .await
        .expect("manager")
}

fn default_transport() -> HttpTransport {
    HttpTransport::new(HttpConfig::default()).expect("transport")
}

async fn wait(mgr: &DownloadManager, id: &str) -> DownloadState {
    match tokio::time::timeout(Duration::from_secs(10), mgr.wait(id)).await {
        Ok(Ok(state)) => state,
        other => {
            let snapshots = mgr.list().await;
            panic!("download {id} did not settle ({other:?}): {snapshots:#?}");
        }
    }
}

async fn wait_state(mgr: &DownloadManager, id: &str, wanted: DownloadState) -> DownloadState {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(snapshot) = mgr.snapshot(id).await
            && snapshot.state == wanted
        {
            return snapshot.state;
        }
        if tokio::time::Instant::now() >= deadline {
            let snapshots = mgr.list().await;
            panic!("download {id} never reached {wanted:?}: {snapshots:#?}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn successful_download_verifies_and_commits() {
    let body = b"hello download world".to_vec();
    let server = TestServer::start({
        let body = body.clone();
        move |_| Response::new(200).body(body.clone())
    })
    .await;
    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), config()).await;
    let mut events = mgr.subscribe();
    mgr.start().expect("start");

    let destination = dir.path().join("out/file.bin");
    let task = DownloadTask::new(server.url("/file.bin"), &destination)
        .with_expected_size(body.len() as u64)
        .with_expected_sha256(sha256(&body));
    let id = mgr.enqueue(task).await.expect("enqueue");

    assert_eq!(wait(&mgr, &id).await, DownloadState::Completed);
    assert_eq!(std::fs::read(&destination).expect("read"), body);
    assert!(!dir.path().join("out/file.bin.part").exists());
    assert_eq!(server.request_count(), 1);

    let mut started = false;
    let completed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Ok(DownloadEvent::Started { .. }) => started = true,
                Ok(DownloadEvent::Completed { bytes, .. }) => {
                    assert_eq!(bytes, body.len() as u64);
                    return true;
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
            }
        }
    })
    .await
    .expect("events timed out");
    assert!(started && completed);
}

#[tokio::test]
async fn not_found_is_not_retried() {
    let server = TestServer::start(|_| Response::new(404)).await;
    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), config()).await;
    mgr.start().expect("start");

    let id = mgr
        .enqueue(DownloadTask::new(
            server.url("/gone"),
            dir.path().join("gone.bin"),
        ))
        .await
        .expect("enqueue");
    assert_eq!(wait(&mgr, &id).await, DownloadState::Failed);
    assert_eq!(server.request_count(), 1);
    let snapshot = mgr.snapshot(&id).await.expect("snapshot");
    assert!(
        snapshot
            .error
            .as_deref()
            .is_some_and(|text| text.contains("404"))
    );
    assert_eq!(snapshot.state, DownloadState::Failed);
}

#[tokio::test]
async fn rate_limit_is_retried() {
    let body = b"rate limited body".to_vec();
    let calls = Arc::new(AtomicUsize::new(0));
    let server = TestServer::start({
        let body = body.clone();
        let calls = Arc::clone(&calls);
        move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Response::new(429).header("Retry-After", "0")
            } else {
                Response::new(200).body(body.clone())
            }
        }
    })
    .await;
    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), config()).await;
    mgr.start().expect("start");

    let destination = dir.path().join("limited.bin");
    let task =
        DownloadTask::new(server.url("/limited"), &destination).with_expected_sha256(sha256(&body));
    let id = mgr.enqueue(task).await.expect("enqueue");
    assert_eq!(wait(&mgr, &id).await, DownloadState::Completed);
    assert_eq!(std::fs::read(&destination).expect("read"), body);
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn server_errors_are_retried() {
    let body = b"eventually fine".to_vec();
    let calls = Arc::new(AtomicUsize::new(0));
    let server = TestServer::start({
        let body = body.clone();
        let calls = Arc::clone(&calls);
        move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                Response::new(500)
            } else {
                Response::new(200).body(body.clone())
            }
        }
    })
    .await;
    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), config()).await;
    mgr.start().expect("start");

    let destination = dir.path().join("retry.bin");
    let id = mgr
        .enqueue(DownloadTask::new(server.url("/retry"), &destination))
        .await
        .expect("enqueue");
    assert_eq!(wait(&mgr, &id).await, DownloadState::Completed);
    assert_eq!(server.request_count(), 3);
}

#[tokio::test]
async fn redirect_limit_is_reported() {
    let server = TestServer::start(|_| Response::new(302).header("Location", "/loop")).await;
    let transport = HttpTransport::new(HttpConfig {
        max_redirects: 2,
        ..HttpConfig::default()
    })
    .expect("transport");
    let dir = TempDir::new().expect("tempdir");
    let mgr = manager_with(dir.path(), config(), Arc::new(transport), None).await;
    mgr.start().expect("start");

    let id = mgr
        .enqueue(DownloadTask::new(
            server.url("/loop"),
            dir.path().join("loop.bin"),
        ))
        .await
        .expect("enqueue");
    assert_eq!(wait(&mgr, &id).await, DownloadState::Failed);
    let snapshot = mgr.snapshot(&id).await.expect("snapshot");
    assert!(
        snapshot
            .error
            .as_deref()
            .is_some_and(|text| text.contains("redirect limit"))
    );
    assert!(server.request_count() >= 2);
}

#[tokio::test]
async fn range_resume_continues_from_the_part_file() {
    let full = vec![0xA5u8; 4096];
    let server = TestServer::start({
        let full = full.clone();
        move |request| match request.header("range") {
            Some(range) => {
                let start = range
                    .strip_prefix("bytes=")
                    .and_then(|value| value.strip_suffix('-'))
                    .and_then(|value| value.parse::<usize>().ok())
                    .expect("range header");
                Response::new(206)
                    .header(
                        "Content-Range",
                        format!("bytes {start}-{}/{}", full.len() - 1, full.len()),
                    )
                    .body(full[start..].to_vec())
            }
            None => Response::new(200).body(full.clone()),
        }
    })
    .await;
    let dir = TempDir::new().expect("tempdir");
    let destination = dir.path().join("resume.bin");
    std::fs::write(dir.path().join("resume.bin.part"), &full[..1500]).expect("seed part");

    let mgr = manager(dir.path(), config()).await;
    mgr.start().expect("start");
    let task = DownloadTask::new(server.url("/resume"), &destination)
        .with_expected_size(full.len() as u64)
        .with_expected_sha256(sha256(&full));
    let id = mgr.enqueue(task).await.expect("enqueue");
    assert_eq!(wait(&mgr, &id).await, DownloadState::Completed);

    assert_eq!(std::fs::read(&destination).expect("read"), full);
    assert!(!dir.path().join("resume.bin.part").exists());
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("range"), Some("bytes=1500-"));
}

#[tokio::test]
async fn identical_urls_share_one_transfer() {
    let body = vec![7u8; 8192];
    let server = TestServer::start({
        let body = body.clone();
        move |_| Response::new(200).body(body.clone())
    })
    .await;
    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), config()).await;

    let mut tasks = Vec::new();
    for index in 0..4 {
        tasks.push(DownloadTask::new(
            server.url("/same"),
            dir.path().join(format!("copies/{index}.bin")),
        ));
    }
    let ids = mgr.enqueue_many(tasks).await.expect("enqueue");
    mgr.start().expect("start");
    for id in &ids {
        assert_eq!(wait(&mgr, id).await, DownloadState::Completed);
    }

    assert_eq!(server.request_count(), 1);
    for index in 0..4 {
        assert_eq!(
            std::fs::read(dir.path().join(format!("copies/{index}.bin"))).expect("read"),
            body
        );
    }
}

#[tokio::test]
async fn cancellation_stops_the_transfer_and_removes_the_part() {
    let body = vec![3u8; 64 * 1024];
    let server = TestServer::start({
        let body = body.clone();
        move |_| {
            Response::new(200)
                .body(body.clone())
                .chunked(1024, Duration::from_millis(5))
        }
    })
    .await;
    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), config()).await;
    mgr.start().expect("start");

    let destination = dir.path().join("cancel.bin");
    let id = mgr
        .enqueue(
            DownloadTask::new(server.url("/late"), &destination)
                .with_expected_size(body.len() as u64),
        )
        .await
        .expect("enqueue");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(snapshot) = mgr.snapshot(&id).await
            && snapshot.state == DownloadState::Active
            && snapshot.downloaded_bytes > 0
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "no progress");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    mgr.cancel(&id).await.expect("cancel");
    assert_eq!(wait(&mgr, &id).await, DownloadState::Cancelled);
    assert!(!destination.exists());
    assert!(!dir.path().join("cancel.bin.part").exists());
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn unknown_length_chunked_body_aborts_at_the_cap() {
    // endless chunked body, no Content-Length: only the running byte count can stop it
    let server =
        TestServer::start(|_| Response::new(200).endless(8 * 1024, Duration::from_millis(1))).await;
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = config();
    cfg.max_body_bytes = 32 * 1024;
    let mgr = manager(dir.path(), cfg).await;
    mgr.start().expect("start");

    let destination = dir.path().join("endless.bin");
    let id = mgr
        .enqueue(DownloadTask::new(server.url("/endless"), &destination))
        .await
        .expect("enqueue");
    assert_eq!(wait(&mgr, &id).await, DownloadState::Failed);
    let snapshot = mgr.snapshot(&id).await.expect("snapshot");
    assert!(
        snapshot
            .error
            .as_deref()
            .is_some_and(|text| text.contains("download limit")),
        "unexpected error: {:?}",
        snapshot.error
    );
    assert!(!destination.exists());
    assert!(!dir.path().join("endless.bin.part").exists());
}

#[tokio::test]
async fn declared_content_length_above_the_cap_is_rejected_before_reading() {
    let server = TestServer::start(|_| Response::new(200).body(vec![7u8; 64 * 1024])).await;
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = config();
    cfg.max_body_bytes = 32 * 1024;
    let mgr = manager(dir.path(), cfg).await;
    mgr.start().expect("start");

    let destination = dir.path().join("too-big.bin");
    let id = mgr
        .enqueue(DownloadTask::new(server.url("/too-big"), &destination))
        .await
        .expect("enqueue");
    assert_eq!(wait(&mgr, &id).await, DownloadState::Failed);
    let snapshot = mgr.snapshot(&id).await.expect("snapshot");
    assert!(
        snapshot
            .error
            .as_deref()
            .is_some_and(|text| text.contains("download limit")),
        "unexpected error: {:?}",
        snapshot.error
    );
    assert!(!destination.exists());
}

#[tokio::test]
async fn hash_mismatch_cleans_up() {
    let server = TestServer::start(|_| Response::new(200).body(b"actual bytes".to_vec())).await;
    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), config()).await;
    mgr.start().expect("start");

    let destination = dir.path().join("bad.bin");
    let id = mgr
        .enqueue(
            DownloadTask::new(server.url("/bad"), &destination)
                .with_expected_sha256(sha256(b"expected bytes")),
        )
        .await
        .expect("enqueue");
    assert_eq!(wait(&mgr, &id).await, DownloadState::Failed);
    let snapshot = mgr.snapshot(&id).await.expect("snapshot");
    assert!(
        snapshot
            .error
            .as_deref()
            .is_some_and(|text| text.contains("hash mismatch"))
    );
    assert!(!destination.exists());
    assert!(!dir.path().join("bad.bin.part").exists());
}

#[tokio::test]
async fn disk_space_preflight_rejects() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = config();
    cfg.reserve_bytes = u64::MAX;
    let mgr = manager(dir.path(), cfg).await;

    let result = mgr
        .enqueue(
            DownloadTask::new("https://example.com/a.bin", dir.path().join("a.bin"))
                .with_expected_size(1024),
        )
        .await;
    assert!(matches!(result, Err(DownloadError::DiskFull { .. })));
}

#[tokio::test]
async fn queued_task_survives_a_restart() {
    let body = b"persist me".to_vec();
    let server = TestServer::start({
        let body = body.clone();
        move |_| Response::new(200).body(body.clone())
    })
    .await;
    let dir = TempDir::new().expect("tempdir");
    let destination = dir.path().join("restart.bin");

    let first = manager(dir.path(), config()).await;
    let task =
        DownloadTask::new(server.url("/restart"), &destination).with_expected_sha256(sha256(&body));
    let id = first.enqueue(task).await.expect("enqueue");
    drop(first);

    let second = manager(dir.path(), config()).await;
    let recovered = second.snapshot(&id).await.expect("recovered");
    assert_eq!(recovered.state, DownloadState::Queued);
    second.start().expect("start");
    assert_eq!(wait(&second, &id).await, DownloadState::Completed);
    assert_eq!(std::fs::read(&destination).expect("read"), body);
}

#[tokio::test]
async fn complete_part_is_verified_without_a_request() {
    let body = b"already on disk".to_vec();
    let server =
        TestServer::start(|_| Response::new(200).body(b"should not be used".to_vec())).await;
    let dir = TempDir::new().expect("tempdir");
    let destination = dir.path().join("recover.bin");

    let first = manager(dir.path(), config()).await;
    let task = DownloadTask::new(server.url("/recover"), &destination)
        .with_expected_size(body.len() as u64)
        .with_expected_sha256(sha256(&body));
    let id = first.enqueue(task).await.expect("enqueue");
    std::fs::write(dir.path().join("recover.bin.part"), &body).expect("seed part");
    drop(first);

    let second = manager(dir.path(), config()).await;
    let recovered = second.snapshot(&id).await.expect("recovered");
    assert_eq!(recovered.state, DownloadState::Completed);
    assert_eq!(std::fs::read(&destination).expect("read"), body);
    assert!(!dir.path().join("recover.bin.part").exists());
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn per_host_concurrency_is_capped() {
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let server = TestServer::start({
        let in_flight = Arc::clone(&in_flight);
        let peak = Arc::clone(&peak);
        move |_| {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            let finish = {
                let in_flight = Arc::clone(&in_flight);
                Arc::new(move || {
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                })
            };
            Response::new(200)
                .body(vec![1u8; 2048])
                .hold(Duration::from_millis(80))
                .on_finish(finish)
        }
    })
    .await;
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = config();
    cfg.global_concurrency = 6;
    cfg.per_host_concurrency = 2;
    let mgr = manager(dir.path(), cfg).await;

    let mut tasks = Vec::new();
    for index in 0..6 {
        tasks.push(DownloadTask::new(
            server.url(&format!("/host/{index}")),
            dir.path().join(format!("host/{index}.bin")),
        ));
    }
    let ids = mgr.enqueue_many(tasks).await.expect("enqueue");
    mgr.start().expect("start");
    for id in &ids {
        if let Ok(Ok(state)) = tokio::time::timeout(Duration::from_secs(5), mgr.wait(id)).await {
            assert_eq!(state, DownloadState::Completed);
        } else {
            let snapshots = mgr.list().await;
            panic!("task {id} did not finish: {snapshots:#?}");
        }
    }

    let observed = peak.load(Ordering::SeqCst);
    assert!(observed <= 2, "peak concurrency was {observed}");
    assert!(observed >= 2, "per-host slots were never both used");
    assert_eq!(server.request_count(), 6);
}

#[tokio::test]
async fn pause_keeps_the_part_and_resume_finishes() {
    let body = vec![9u8; 32 * 1024];
    let server = TestServer::start({
        let body = body.clone();
        move |_| {
            Response::new(200)
                .body(body.clone())
                .chunked(1024, Duration::from_millis(3))
        }
    })
    .await;
    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), config()).await;
    mgr.start().expect("start");

    let destination = dir.path().join("pause.bin");
    let id = mgr
        .enqueue(
            DownloadTask::new(server.url("/pause"), &destination)
                .with_expected_size(body.len() as u64),
        )
        .await
        .expect("enqueue");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(snapshot) = mgr.snapshot(&id).await
            && snapshot.downloaded_bytes > 0
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "no progress");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    mgr.pause(&id).await.expect("pause");
    assert_eq!(
        wait_state(&mgr, &id, DownloadState::Paused).await,
        DownloadState::Paused
    );
    let part = dir.path().join("pause.bin.part");
    assert!(part.exists(), "paused download must keep its part");

    mgr.resume(&id).await.expect("resume");
    assert_eq!(wait(&mgr, &id).await, DownloadState::Completed);
    assert_eq!(std::fs::read(&destination).expect("read"), body);
}

#[tokio::test]
async fn cas_put_and_link_when_sha256_is_present() {
    let body = b"content addressed".to_vec();
    let server = TestServer::start({
        let body = body.clone();
        move |_| Response::new(200).body(body.clone())
    })
    .await;
    let dir = TempDir::new().expect("tempdir");
    let database = Database::open(dir.path().join("cas.db")).expect("database");
    let storage_config =
        launcher_storage::StorageConfig::default_layout(dir.path().join("storage"))
            .expect("config");
    let cas = launcher_storage::CasStore::new(storage_config, database.clone()).expect("cas");

    let mgr = manager_with(
        dir.path(),
        config(),
        Arc::new(default_transport()),
        Some(cas.clone()),
    )
    .await;
    mgr.start().expect("start");

    let destination = dir.path().join("instance/mod.jar");
    let hash = sha256(&body);
    let id = mgr
        .enqueue(
            DownloadTask::new(server.url("/mod"), &destination)
                .with_expected_size(body.len() as u64)
                .with_expected_sha256(hash.clone()),
        )
        .await
        .expect("enqueue");
    assert_eq!(wait(&mgr, &id).await, DownloadState::Completed);
    assert_eq!(std::fs::read(&destination).expect("read"), body);

    let content_hash =
        launcher_utils::ContentHash::new(HashAlgorithm::Sha256, hash).expect("content hash");
    assert!(cas.contains(&content_hash).await.expect("contains"));
}

#[test]
fn error_categories_are_stable() {
    assert_eq!(ErrorCategory::Integrity.as_str(), "integrity");
    assert_eq!(ErrorCategory::NotFound.as_str(), "not_found");
}
