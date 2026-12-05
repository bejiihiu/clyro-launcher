//! Scenario 8: cancel mid-download, reopen the launcher, resume without re-fetching verified files.

#![forbid(unsafe_code)]

use std::time::Duration;

use launcher_core::InstanceState;
use launcher_db::InstallationState;
use launcher_e2e::env::E2eEnv;
use launcher_e2e::fixture::FixtureServer;
use launcher_e2e::fixtures::publish_vanilla;
use launcher_install::CancelToken;
use tempfile::TempDir;

const GAME: &str = "1.20.12";

#[tokio::test]
async fn cancel_then_reopen_resumes_and_skips_verified_files() {
    let server = FixtureServer::start().await;
    let base = server.base_url();
    let fixture = publish_vanilla(&server, &base, GAME);
    let temp = TempDir::new().expect("temp dir");
    let data_root = temp.path().join("data");
    let env = E2eEnv::open(&data_root, &server).await;
    let instance = env.create_vanilla_instance("recovered", GAME).await;

    let slow_route = fixture.libraries[1].route.clone();
    server.set_delay(&slow_route, Duration::from_millis(350));

    let token = CancelToken::new();
    let canceller_token = token.clone();
    let cancel_server = server.clone();
    let slow = slow_route.clone();
    let canceller = tokio::spawn(async move {
        let _ = cancel_server
            .wait_for_count(&slow, 1, Duration::from_secs(5))
            .await;
        canceller_token.cancel();
    });

    let mut request = env.vanilla_request(&instance, GAME);
    request.options.concurrency = 1;
    let error = env
        .engine
        .install_cancellable(request.clone(), token)
        .await
        .expect_err("cancel must stop the install");
    canceller.await.expect("canceller");
    assert!(matches!(error, launcher_install::InstallError::Cancelled));

    assert_eq!(env.state(&instance).await, InstanceState::Cancelled);
    let record = env.latest_installation(&instance).await;
    assert_eq!(record.state, InstallationState::Paused);

    // Everything that finished before the slow artifact must not be fetched again.
    let stable_routes = [
        fixture.client_route.clone(),
        fixture.libraries[0].route.clone(),
        fixture.asset_index_route.clone(),
    ];
    let before: Vec<usize> = stable_routes
        .iter()
        .map(|route| server.count(route))
        .collect();
    assert!(
        before.iter().any(|count| *count > 0),
        "some artifacts should have completed before the cancellation"
    );

    server.clear_delay(&slow_route);

    env.downloads.shutdown();
    let env = env.reopen(&server).await;

    let outcome = env
        .engine
        .install(request)
        .await
        .expect("resume after reopen");
    assert!(outcome.resumed, "the persisted plan should be resumed");
    assert_eq!(outcome.generation, 1);
    assert_eq!(env.state(&instance).await, InstanceState::Ready);

    let after: Vec<usize> = stable_routes
        .iter()
        .map(|route| server.count(route))
        .collect();
    assert_eq!(
        after, before,
        "verified artifacts were downloaded again after the reopen"
    );

    // The corrected slow transfer was the only new request.
    let slow_requests = server.count(&slow_route);
    assert_eq!(slow_requests, 2, "cancelled attempt + resumed attempt");

    let record = env.latest_installation(&instance).await;
    assert_eq!(record.state, InstallationState::Committed);
    assert_eq!(record.generation, 1);
    assert!(
        env.paths(&instance)
            .root()
            .join(".generations/1/state/installation.json")
            .is_file()
    );
}
