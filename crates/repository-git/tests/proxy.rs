//! Proves the configured proxy actually reaches libgit2's transport.
//!
//! There is no live network here. The "proxy" is a loopback listener and the
//! remote host is under `.invalid`, which never resolves, so a connection to the
//! listener can only happen because libgit2 used the configured proxy instead of
//! resolving (and contacting) the remote itself.

use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use credential_store::MemoryStore;
use repository_git::{
    ClonePolicy, CommitIdentity, GitConfig, LoadedCredentials, PushRefSpec, RefSelector, RemoteRef,
    RepositoryCache, RepositoryWriter,
};
use tempfile::TempDir;

const UNREACHABLE_REMOTE: &str = "https://clyro-proxy-test.invalid/team/pack.git";

fn identity(name: &str) -> CommitIdentity {
    CommitIdentity {
        name: name.to_owned(),
        email: format!("{name}@example.com"),
        time_unix: 1_700_000_000,
        offset_minutes: 0,
    }
}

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
}

impl Drop for ProxyProbe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn clone_uses_the_configured_proxy() {
    let probe = ProxyProbe::start();
    let temp = TempDir::new().unwrap();
    let cache = RepositoryCache::with_config(
        temp.path().join("cache"),
        GitConfig::with_proxy(probe.endpoint()).expect("valid proxy"),
    );
    let remote = RemoteRef::new(UNREACHABLE_REMOTE).expect("remote");
    let store = MemoryStore::new();

    let result = cache
        .ensure_cloned(&remote, &store, ClonePolicy::default())
        .await;

    assert!(
        result.is_err(),
        "the probe closes every connection, so the clone cannot succeed"
    );
    assert!(
        probe.wait_for_hit(),
        "libgit2 never contacted the configured proxy; it resolved the remote itself"
    );
}

#[tokio::test]
async fn push_uses_the_configured_proxy() {
    let probe = ProxyProbe::start();
    let temp = TempDir::new().unwrap();
    let mut writer = RepositoryWriter::init(temp.path().join("work"), "main").expect("init");
    writer.set_config(GitConfig::with_proxy(probe.endpoint()).expect("valid proxy"));
    writer
        .stage_bytes("pack.toml", b"name = \"demo\"\n", false)
        .expect("stage");
    writer
        .commit("init", &identity("Alice"), &identity("Alice"))
        .expect("commit");

    let remote = RemoteRef::new(UNREACHABLE_REMOTE)
        .expect("remote")
        .with_selector(RefSelector::branch("main").expect("branch"));
    let result = writer.push(
        &remote,
        &[PushRefSpec::branch("main").expect("refspec")],
        &LoadedCredentials::none(),
        false,
    );

    assert!(result.is_err(), "the probe refuses the push");
    assert!(
        probe.wait_for_hit(),
        "the push never contacted the configured proxy"
    );
}

#[tokio::test]
async fn automatic_mode_does_not_use_the_probe() {
    // Control for the two tests above: with no explicit proxy libgit2 must not
    // contact the probe at all, so a hit there is caused by the config and by
    // nothing else.
    let probe = ProxyProbe::start();
    let temp = TempDir::new().unwrap();
    let cache = RepositoryCache::new(temp.path().join("cache"));
    let remote = RemoteRef::new(UNREACHABLE_REMOTE).expect("remote");

    let result = cache
        .ensure_cloned(&remote, &MemoryStore::new(), ClonePolicy::default())
        .await;

    assert!(result.is_err(), "`.invalid` never resolves");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        probe.hits.load(Ordering::SeqCst),
        0,
        "automatic mode must not route through the probe"
    );
}

#[tokio::test]
async fn automatic_mode_still_clones_local_repositories() {
    // Sanity check that the default config keeps working without a proxy in the
    // picture: a `file://` clone must not touch any listener at all.
    let probe = ProxyProbe::start();
    let temp = TempDir::new().unwrap();
    let bare = temp.path().join("bare.git");
    std::fs::create_dir_all(&bare).unwrap();
    git2::Repository::init_bare(&bare).unwrap();
    let work = RepositoryWriter::init(temp.path().join("work"), "main").unwrap();
    work.stage_bytes("pack.toml", b"name = \"demo\"\n", false)
        .unwrap();
    work.commit("init", &identity("Alice"), &identity("Alice"))
        .unwrap();
    let local = RemoteRef::new(format!(
        "file:///{}",
        bare.to_string_lossy().replace('\\', "/")
    ))
    .expect("file remote");
    work.push(
        &local,
        &[PushRefSpec::branch("main").unwrap()],
        &LoadedCredentials::none(),
        false,
    )
    .expect("local push");

    let cache = RepositoryCache::new(temp.path().join("cache"));
    assert!(cache.config().is_automatic());
    cache
        .ensure_cloned(&local, &MemoryStore::new(), ClonePolicy::default())
        .await
        .expect("local clone");
    assert_eq!(
        probe.hits.load(Ordering::SeqCst),
        0,
        "a local transport must not touch the probe"
    );
}
