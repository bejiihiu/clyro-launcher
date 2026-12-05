//! One loopback HTTP/1.1 origin used by every scenario.
//!
//! It serves generated metadata, Maven jars and sidecars, asset objects and pack
//! artifacts, and supports the bits the download manager actually uses: `HEAD`,
//! `Range` resume, delayed responses and per-path corruption. Counters are exact so a
//! test can assert that a repair fetched only the broken file or that two parallel
//! installs deduplicated a shared artifact.
//!
//! This is an external boundary, not a replacement for launcher logic: the real
//! reqwest transport talks to a real socket.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone)]
struct Route {
    body: Arc<Vec<u8>>,
    content_type: &'static str,
}

#[derive(Default)]
struct State {
    routes: Mutex<HashMap<String, Route>>,
    corrupt: Mutex<HashSet<String>>,
    delays: Mutex<HashMap<String, Duration>>,
    counts: Mutex<HashMap<String, usize>>,
    total: Mutex<usize>,
}

impl State {
    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set(&self, path: &str, body: Vec<u8>, content_type: &'static str) {
        Self::lock(&self.routes).insert(
            path.to_owned(),
            Route {
                body: Arc::new(body),
                content_type,
            },
        );
    }

    fn route(&self, path: &str) -> Option<Route> {
        Self::lock(&self.routes).get(path).cloned()
    }

    fn record(&self, path: &str) {
        *Self::lock(&self.counts).entry(path.to_owned()).or_insert(0) += 1;
        *Self::lock(&self.total) += 1;
    }

    fn delay(&self, path: &str) -> Option<Duration> {
        Self::lock(&self.delays)
            .get(path)
            .copied()
            .filter(|delay| !delay.is_zero())
    }

    fn is_corrupt(&self, path: &str) -> bool {
        Self::lock(&self.corrupt).contains(path)
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Cloneable handle to a running fixture origin.
#[derive(Clone)]
pub struct FixtureServer {
    addr: SocketAddr,
    state: Arc<State>,
    _handle: Arc<AbortOnDrop>,
}

impl FixtureServer {
    /// Bind an ephemeral loopback port and start accepting connections.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture server should bind a loopback port");
        let addr = listener
            .local_addr()
            .expect("fixture server should expose its address");
        let state = Arc::new(State::default());
        let task_state = Arc::clone(&state);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&task_state);
                tokio::spawn(async move {
                    let _ = serve(socket, state).await;
                });
            }
        });
        Self {
            addr,
            state,
            _handle: Arc::new(AbortOnDrop(handle)),
        }
    }

    /// Base URL without a trailing slash.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Full URL for a path.
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url(), path)
    }

    /// Install a byte route (content type `application/octet-stream`).
    pub fn set_bytes(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.state
            .set(path, body.into(), "application/octet-stream");
    }

    /// Install a JSON route.
    pub fn set_json(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.state.set(path, body.into(), "application/json");
    }

    /// Install a route with an explicit content type.
    pub fn set_typed(&self, path: &str, body: impl Into<Vec<u8>>, content_type: &'static str) {
        self.state.set(path, body.into(), content_type);
    }

    /// Flip the last byte of the response so the client's digest check fails.
    pub fn set_corrupt(&self, path: &str) {
        State::lock(&self.state.corrupt).insert(path.to_owned());
    }

    /// Stop corrupting a path.
    pub fn clear_corrupt(&self, path: &str) {
        State::lock(&self.state.corrupt).remove(path);
    }

    /// Delay the response headers for a path.
    pub fn set_delay(&self, path: &str, delay: Duration) {
        State::lock(&self.state.delays).insert(path.to_owned(), delay);
    }

    /// Remove a response delay.
    pub fn clear_delay(&self, path: &str) {
        State::lock(&self.state.delays).remove(path);
    }

    /// Number of requests seen for one path.
    pub fn count(&self, path: &str) -> usize {
        State::lock(&self.state.counts)
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    /// Total requests seen since the server started.
    pub fn total_requests(&self) -> usize {
        *State::lock(&self.state.total)
    }

    /// Wait until `path` has been requested at least `min` times.
    pub async fn wait_for_count(&self, path: &str, min: usize, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.count(path) >= min {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

async fn serve(mut socket: TcpStream, state: Arc<State>) -> io::Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if contains(&buffer, b"\r\n\r\n") {
            break;
        }
        if buffer.len() > 64 * 1024 {
            return Ok(());
        }
    }

    let request = String::from_utf8_lossy(&buffer);
    let mut lines = request.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/").to_owned();
    state.record(&path);

    let Some(route) = state.route(&path) else {
        return respond(&mut socket, 404, "text/plain", b"not found", None, false).await;
    };
    if let Some(delay) = state.delay(&path) {
        tokio::time::sleep(delay).await;
    }

    let mut body = route.body.as_ref().clone();
    if state.is_corrupt(&path)
        && let Some(last) = body.last_mut()
    {
        *last ^= 0x5a;
    }
    let total = u64::try_from(body.len()).unwrap_or(u64::MAX);

    if method.eq_ignore_ascii_case("HEAD") {
        return respond(&mut socket, 200, route.content_type, &body, None, true).await;
    }

    match parse_range(&request) {
        Some(start) if start < total => {
            let slice = body
                .get(usize::try_from(start).unwrap_or(usize::MAX)..)
                .unwrap_or_default()
                .to_vec();
            respond(
                &mut socket,
                206,
                route.content_type,
                &slice,
                Some((start, total.saturating_sub(1), total)),
                false,
            )
            .await
        }
        Some(_) => {
            respond(
                &mut socket,
                416,
                "text/plain",
                b"range not satisfiable",
                None,
                false,
            )
            .await
        }
        None => respond(&mut socket, 200, route.content_type, &body, None, false).await,
    }
}

fn parse_range(request: &str) -> Option<u64> {
    for line in request.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.eq_ignore_ascii_case("range") {
            continue;
        }
        let value = value.trim();
        let rest = value.strip_prefix("bytes=")?;
        let start = rest.split('-').next()?;
        return start.parse().ok();
    }
    None
}

async fn respond(
    socket: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    content_range: Option<(u64, u64, u64)>,
    head_only: bool,
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        206 => "Partial Content",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        _ => "OK",
    };
    let mut header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n",
        body.len()
    );
    if let Some((start, end, total)) = content_range {
        header.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
    }
    header.push_str("\r\n");
    socket.write_all(header.as_bytes()).await?;
    if !head_only {
        socket.write_all(body).await?;
    }
    socket.flush().await?;
    socket.shutdown().await
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}
