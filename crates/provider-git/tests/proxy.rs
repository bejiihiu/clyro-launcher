//! Proves the provider's bare-mirror fetch honours the configured proxy.
//!
//! No live network: the "proxy" is a loopback listener and the remote host is
//! under `.invalid`, which never resolves. A connection to the listener can only
//! happen because libgit2 used the configured proxy instead of resolving the
//! remote itself.

use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use git2::Repository;
use provider_git::{GitProvider, GitProviderConfig};
use repository_git::GitConfig;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const UNREACHABLE_REMOTE: &str = "https://clyro-proxy-test.invalid/team/pack.git";

/// A loopback TCP listener that counts connections and drops them immediately.
struct ProxyProbe {
    port: u16,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl ProxyProbe {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the probe");
        listener.set_nonblocking(true).expect("non-blocking probe");
        let port = listener.local_addr().expect("probe address").port();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let counter = Arc::clone(&hits);
        let flag = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        counter.fetch_add(1, Ordering::SeqCst);
                        drop(stream);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, hits, stop }
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn wait_for_hit(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if self.hits.load(Ordering::SeqCst) > 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for ProxyProbe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Seeds an empty bare mirror for `repository` so the provider takes the fetch
/// path instead of the clone path.
fn seed_mirror(cache_dir: &std::path::Path, repository: &str) {
    let digest = hex::encode(Sha256::digest(repository.as_bytes()));
    let repo_dir = cache_dir.join("repos").join(format!("{digest}.git"));
    std::fs::create_dir_all(&repo_dir).expect("mirror dir");
    let bare = Repository::init_bare(&repo_dir).expect("bare mirror");
    bare.remote("origin", repository).expect("origin remote");
}

#[tokio::test]
async fn fetch_uses_the_configured_proxy() {
    let probe = ProxyProbe::start();
    let temp = TempDir::new().unwrap();
    let cache_dir = temp.path().join("cache");
    let config = GitProviderConfig::new(&cache_dir)
        .with_git_config(GitConfig::with_proxy(probe.endpoint()).expect("valid proxy"));
    let provider = GitProvider::with_config(config).expect("provider");
    seed_mirror(&cache_dir, UNREACHABLE_REMOTE);

    let result = provider
        .resolve_blob_with(UNREACHABLE_REMOTE, &"a".repeat(40), "a.jar", None)
        .await;

    assert!(
        result.is_err(),
        "the probe closes every connection, so the fetch cannot succeed"
    );
    assert!(
        probe.wait_for_hit(),
        "libgit2 never contacted the configured proxy"
    );
}

#[tokio::test]
async fn automatic_mode_does_not_use_the_probe() {
    let probe = ProxyProbe::start();
    let temp = TempDir::new().unwrap();
    let cache_dir = temp.path().join("cache");
    let provider = GitProvider::new(&cache_dir).expect("provider without explicit proxy");
    seed_mirror(&cache_dir, UNREACHABLE_REMOTE);

    let result = provider
        .resolve_blob_with(UNREACHABLE_REMOTE, &"b".repeat(40), "a.jar", None)
        .await;

    assert!(result.is_err(), "`.invalid` never resolves");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        probe.hits(),
        0,
        "automatic mode must not route through the probe"
    );
}
