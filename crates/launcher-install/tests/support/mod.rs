//! A tiny local HTTP/1.1 fixture server for installation tests.
//!
//! It serves deterministic bytes, supports `Range` requests (the download
//! manager resumes with one), per-path delays for cancellation/crash scenarios
//! and per-path corruption for integrity failures. No real network is used.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl State {
    fn set(&self, path: &str, body: Vec<u8>, content_type: &'static str) {
        self.routes.lock().unwrap().insert(
            path.to_owned(),
            Route {
                body: Arc::new(body),
                content_type,
            },
        );
    }

    fn route(&self, path: &str) -> Option<Route> {
        self.routes.lock().unwrap().get(path).cloned()
    }

    fn record(&self, path: &str) {
        *self
            .counts
            .lock()
            .unwrap()
            .entry(path.to_owned())
            .or_insert(0) += 1;
    }

    fn delay(&self, path: &str) -> Option<Duration> {
        self.delays
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .filter(|delay| !delay.is_zero())
    }

    fn is_corrupt(&self, path: &str) -> bool {
        self.corrupt.lock().unwrap().contains(path)
    }

    fn enter(&self) {
        let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(current, Ordering::SeqCst);
    }

    fn leave(&self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Counts one response as in flight until it is written or dropped.
struct InFlightGuard(Arc<State>);

impl InFlightGuard {
    fn enter(state: Arc<State>) -> Self {
        state.enter();
        Self(state)
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.leave();
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Cloneable handle to a running fixture server.
#[derive(Clone)]
pub struct FixtureServer {
    addr: SocketAddr,
    state: Arc<State>,
    _handle: Arc<AbortOnDrop>,
}

impl FixtureServer {
    /// Bind an ephemeral port and start accepting connections.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture server");
        let addr = listener.local_addr().expect("fixture address");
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

    /// Install a byte route.
    pub fn set_bytes(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.state
            .set(path, body.into(), "application/octet-stream");
    }

    /// Install a JSON route.
    pub fn set_json(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.state.set(path, body.into(), "application/json");
    }

    /// Current body of a route, if one is installed.
    pub fn body(&self, path: &str) -> Option<Vec<u8>> {
        self.state
            .route(path)
            .map(|route| route.body.as_ref().clone())
    }

    /// Remove a route so requests for it answer 404.
    pub fn remove_route(&self, path: &str) {
        self.state.routes.lock().unwrap().remove(path);
    }

    /// Responses currently being served (headers or body not finished).
    pub fn in_flight(&self) -> usize {
        self.state.in_flight.load(Ordering::SeqCst)
    }

    /// Highest simultaneous in-flight response count seen so far.
    pub fn max_in_flight(&self) -> usize {
        self.state.max_in_flight.load(Ordering::SeqCst)
    }

    /// Clear the peak counter before a measured section.
    pub fn reset_max_in_flight(&self) {
        self.state.max_in_flight.store(0, Ordering::SeqCst);
    }

    /// Serve bytes that do not match the advertised digest.
    pub fn set_corrupt(&self, path: &str) {
        self.state.corrupt.lock().unwrap().insert(path.to_owned());
    }

    /// Stop corrupting this path.
    pub fn clear_corrupt(&self, path: &str) {
        self.state.corrupt.lock().unwrap().remove(path);
    }

    /// Delay the response headers for a path.
    pub fn set_delay(&self, path: &str, delay: Duration) {
        self.state
            .delays
            .lock()
            .unwrap()
            .insert(path.to_owned(), delay);
    }

    /// Remove a response delay.
    pub fn clear_delay(&self, path: &str) {
        self.state.delays.lock().unwrap().remove(path);
    }

    /// Number of requests seen for a path since the server started.
    pub fn count(&self, path: &str) -> usize {
        self.state
            .counts
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .unwrap_or(0)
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
    let _in_flight = InFlightGuard::enter(Arc::clone(&state));
    if let Some(delay) = state.delay(&path) {
        tokio::time::sleep(delay).await;
    }

    let mut body = route.body.as_ref().clone();
    if state.is_corrupt(&path)
        && let Some(last) = body.last_mut()
    {
        *last ^= 0x5A;
    }
    let total = body.len() as u64;

    if method.eq_ignore_ascii_case("HEAD") {
        return respond(&mut socket, 200, route.content_type, &body, None, true).await;
    }

    match parse_range(&request) {
        Some(start) if start < total => {
            let slice = body[start as usize..].to_vec();
            respond(
                &mut socket,
                206,
                route.content_type,
                &slice,
                Some((start, total - 1, total)),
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
