//! Live concurrency/rate limit changes against a real local origin.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use launcher_db::Database;
use launcher_download::{
    DownloadError, DownloadLimits, DownloadManager, DownloadManagerConfig, DownloadState,
    DownloadTask, HttpConfig, HttpTransport, Transport,
};
use launcher_utils::RetryPolicy;
use support::{Response, TestServer};
use tempfile::TempDir;

fn config(global: usize, per_host: usize) -> DownloadManagerConfig {
    DownloadManagerConfig {
        global_concurrency: global,
        per_host_concurrency: per_host,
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

async fn manager(dir: &Path, global: usize, per_host: usize) -> DownloadManager {
    let database = Database::open(dir.join("downloads.db")).expect("database");
    let transport: Arc<dyn Transport> =
        Arc::new(HttpTransport::new(HttpConfig::default()).expect("transport"));
    DownloadManager::open_with(config(global, per_host), database, transport, None)
        .await
        .expect("manager")
}

async fn enqueue_many(mgr: &DownloadManager, origin: &TestServer, dir: &Path, count: usize) {
    for index in 0..count {
        let task = DownloadTask::new(
            origin.url(&format!("/file-{index}.bin")),
            dir.join(format!("out/file-{index}.bin")),
        )
        .with_expected_size(2);
        mgr.enqueue(task).await.expect("enqueue");
    }
}

async fn wait_peak(peak: &AtomicUsize, at_least: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while peak.load(Ordering::SeqCst) < at_least {
        assert!(
            tokio::time::Instant::now() < deadline,
            "peak never reached {at_least} (last {})",
            peak.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_all(mgr: &DownloadManager) {
    for snapshot in mgr.list().await {
        assert_eq!(
            mgr.wait(&snapshot.id).await.expect("wait"),
            DownloadState::Completed
        );
    }
}

#[tokio::test]
async fn lowering_limits_applies_to_queued_work() {
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let origin = TestServer::start({
        let in_flight = Arc::clone(&in_flight);
        let peak = Arc::clone(&peak);
        move |_| {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            let done = Arc::clone(&in_flight);
            Response::new(200)
                .body(b"ok".to_vec())
                .hold(Duration::from_millis(200))
                .on_finish(Arc::new(move || {
                    done.fetch_sub(1, Ordering::SeqCst);
                }))
        }
    })
    .await;

    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), 6, 6).await;
    enqueue_many(&mgr, &origin, dir.path(), 6).await;

    mgr.set_limits(DownloadLimits {
        global: 2,
        per_host: 2,
        requests_per_second: None,
    })
    .expect("limits");
    mgr.start().expect("start");

    wait_peak(&peak, 2).await;
    wait_all(&mgr).await;
    assert_eq!(peak.load(Ordering::SeqCst), 2);
    assert_eq!(mgr.limits().global, 2);
    assert_eq!(mgr.limits().per_host, 2);
}

#[tokio::test]
async fn raising_limits_wakes_the_dispatcher() {
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let origin = TestServer::start({
        let in_flight = Arc::clone(&in_flight);
        let peak = Arc::clone(&peak);
        move |_| {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            let done = Arc::clone(&in_flight);
            Response::new(200)
                .body(b"ok".to_vec())
                .hold(Duration::from_millis(400))
                .on_finish(Arc::new(move || {
                    done.fetch_sub(1, Ordering::SeqCst);
                }))
        }
    })
    .await;

    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), 1, 4).await;
    enqueue_many(&mgr, &origin, dir.path(), 4).await;
    mgr.start().expect("start");

    wait_peak(&peak, 1).await;
    mgr.set_limits(DownloadLimits {
        global: 3,
        per_host: 3,
        requests_per_second: None,
    })
    .expect("limits");
    wait_peak(&peak, 3).await;

    wait_all(&mgr).await;
    assert_eq!(peak.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn lowering_limits_does_not_cancel_in_flight_transfers() {
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let origin = TestServer::start({
        let in_flight = Arc::clone(&in_flight);
        let peak = Arc::clone(&peak);
        move |_| {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            let done = Arc::clone(&in_flight);
            Response::new(200)
                .body(b"ok".to_vec())
                .hold(Duration::from_millis(250))
                .on_finish(Arc::new(move || {
                    done.fetch_sub(1, Ordering::SeqCst);
                }))
        }
    })
    .await;

    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), 2, 2).await;
    enqueue_many(&mgr, &origin, dir.path(), 2).await;
    mgr.start().expect("start");
    wait_peak(&peak, 2).await;

    // lower while both are running: they must still complete normally
    mgr.set_limits(DownloadLimits {
        global: 1,
        per_host: 1,
        requests_per_second: None,
    })
    .expect("limits");
    wait_all(&mgr).await;
}

#[tokio::test]
async fn invalid_limits_are_rejected() {
    let dir = TempDir::new().expect("tempdir");
    let mgr = manager(dir.path(), 4, 2).await;

    for limits in [
        DownloadLimits {
            global: 0,
            per_host: 1,
            requests_per_second: None,
        },
        DownloadLimits {
            global: 4,
            per_host: 0,
            requests_per_second: None,
        },
        DownloadLimits {
            global: 2,
            per_host: 4,
            requests_per_second: None,
        },
        DownloadLimits {
            global: 65,
            per_host: 1,
            requests_per_second: None,
        },
        DownloadLimits {
            global: usize::MAX,
            per_host: 1,
            requests_per_second: None,
        },
        DownloadLimits {
            global: 4,
            per_host: 2,
            requests_per_second: Some(0),
        },
        DownloadLimits {
            global: 4,
            per_host: 2,
            requests_per_second: Some(u32::MAX),
        },
    ] {
        let error = mgr.set_limits(limits).expect_err("limits must be rejected");
        assert!(matches!(error, DownloadError::InvalidLimits { .. }));
    }

    // the rejected values did not leak into the live settings
    assert_eq!(
        mgr.limits(),
        DownloadLimits {
            global: 4,
            per_host: 2,
            requests_per_second: None,
        }
    );
}

#[tokio::test]
async fn network_settings_snapshot_redacts_the_proxy() {
    let dir = TempDir::new().expect("tempdir");
    let database = Database::open(dir.path().join("downloads.db")).expect("database");
    let transport: Arc<dyn Transport> = Arc::new(
        HttpTransport::new(HttpConfig {
            proxy: Some("http://user:secret@127.0.0.1:3128".to_owned()),
            ..HttpConfig::default()
        })
        .expect("transport"),
    );
    let mgr = DownloadManager::open_with(config(3, 2), database, transport, None)
        .await
        .expect("manager");

    let settings = mgr.network_settings();
    assert_eq!(settings.global_concurrency, 3);
    assert_eq!(settings.per_host_concurrency, 2);
    assert_eq!(settings.requests_per_second, None);
    assert_eq!(settings.proxy.as_deref(), Some("http://127.0.0.1:3128"));
    assert!(!format!("{settings:?}").contains("secret"));
}
