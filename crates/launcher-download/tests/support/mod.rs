//! A tiny HTTP/1.1 test server.
//!
//! The only test double in this crate is the remote HTTP origin: a real socket
//! speaking real HTTP, with a scripted handler. The production `reqwest` client
//! and the whole transfer path run unchanged.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use url::Url;

/// A request as the server saw it.
#[derive(Debug, Clone)]
pub struct Request {
    /// HTTP method.
    pub method: String,
    /// Path plus query.
    pub path: String,
    /// Header names lowercased.
    pub headers: BTreeMap<String, String>,
}

impl Request {
    /// Value of a header, case-insensitive on the name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// A scripted response.
#[derive(Clone)]
pub struct Response {
    /// Status code.
    pub status: u16,
    /// Response headers.
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Vec<u8>,
    /// Split the body into chunks of this size.
    pub chunk_size: Option<usize>,
    /// Pause between body chunks.
    pub chunk_delay: Option<Duration>,
    /// Pause after the headers and before the body (simulates an origin that is
    /// still working while the client waits).
    pub hold: Option<Duration>,
    /// Stream chunks forever with `Transfer-Encoding: chunked` and no
    /// `Content-Length` (simulates an endless unknown-length origin).
    pub endless: bool,
    /// Called once the response (or the failed write) is finished.
    pub finish: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("body_len", &self.body.len())
            .field("chunk_size", &self.chunk_size)
            .field("chunk_delay", &self.chunk_delay)
            .field("hold", &self.hold)
            .finish_non_exhaustive()
    }
}

impl Response {
    /// Empty response with a status.
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            chunk_size: None,
            chunk_delay: None,
            hold: None,
            endless: false,
            finish: None,
        }
    }

    /// Add or replace a header.
    #[must_use]
    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    /// Set the body.
    #[must_use]
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    /// Split the body into chunks with a delay between them.
    #[must_use]
    pub fn chunked(mut self, chunk_size: usize, delay: Duration) -> Self {
        self.chunk_size = Some(chunk_size.max(1));
        self.chunk_delay = Some(delay);
        self
    }

    /// Run a callback when the response is done (success or reset).
    #[must_use]
    pub fn on_finish(mut self, finish: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.finish = Some(finish);
        self
    }

    /// Stream chunked frames forever with no `Content-Length`.
    #[must_use]
    pub fn endless(mut self, chunk_size: usize, delay: Duration) -> Self {
        self.endless = true;
        self.chunk_size = Some(chunk_size.max(1));
        self.chunk_delay = Some(delay);
        self
    }

    /// Hold the request open after the headers and before the body.
    #[must_use]
    pub fn hold(mut self, hold: Duration) -> Self {
        self.hold = Some(hold);
        self
    }
}

type Handler = Arc<dyn Fn(&Request) -> Response + Send + Sync + 'static>;

/// A running local server.
pub struct TestServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    task: JoinHandle<()>,
}

impl TestServer {
    /// Bind an ephemeral port and start accepting on it.
    pub async fn start<F>(handler: F) -> Self
    where
        F: Fn(&Request) -> Response + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("test server address");
        let handler: Handler = Arc::new(handler);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let task = {
            let requests = Arc::clone(&requests);
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let handler = Arc::clone(&handler);
                    let requests = Arc::clone(&requests);
                    tokio::spawn(async move {
                        let _ = serve(stream, handler, requests).await;
                    });
                }
            })
        };
        Self {
            addr,
            requests,
            task,
        }
    }

    /// Absolute URL for a path on this server.
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    /// Every request seen so far, in order.
    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("request log").clone()
    }

    /// Number of requests seen so far.
    pub fn request_count(&self) -> usize {
        self.requests.lock().expect("request log").len()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    mut stream: TcpStream,
    handler: Handler,
    requests: Arc<Mutex<Vec<Request>>>,
) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if buffer.len() > 64 * 1024 {
            return Ok(());
        }
    }

    let text = String::from_utf8_lossy(&buffer);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    let request = Request {
        method,
        path,
        headers,
    };
    requests.lock().expect("request log").push(request.clone());

    let response = handler(&request);
    let finish = response.finish.clone();
    let result = write_response(&mut stream, &response).await;
    if let Some(finish) = finish {
        finish();
    }
    result
}

async fn write_response(stream: &mut TcpStream, response: &Response) -> std::io::Result<()> {
    let mut output = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status,
        reason(response.status)
    );
    for (name, value) in &response.headers {
        output.push_str(name);
        output.push_str(": ");
        output.push_str(value);
        output.push_str("\r\n");
    }
    if response.endless {
        output.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    } else {
        output.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            response.body.len()
        ));
    }
    stream.write_all(output.as_bytes()).await?;

    if let Some(hold) = response.hold {
        tokio::time::sleep(hold).await;
    }

    if response.endless {
        let size = response.chunk_size.unwrap_or(4096).max(1);
        let delay = response.chunk_delay.unwrap_or(Duration::ZERO);
        let payload = vec![0x41u8; size];
        loop {
            let header = format!("{size:x}\r\n");
            if stream.write_all(header.as_bytes()).await.is_err() {
                break;
            }
            if stream.write_all(&payload).await.is_err() {
                break;
            }
            if stream.write_all(b"\r\n").await.is_err() || stream.flush().await.is_err() {
                break;
            }
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
        return Ok(());
    }

    match (response.chunk_size, response.chunk_delay) {
        (Some(size), Some(delay)) => {
            let chunks: Vec<_> = response.body.chunks(size).collect();
            for (index, chunk) in chunks.iter().enumerate() {
                stream.write_all(chunk).await?;
                stream.flush().await?;
                if index + 1 < chunks.len() {
                    tokio::time::sleep(delay).await;
                }
            }
        }
        _ => stream.write_all(&response.body).await?,
    }
    stream.flush().await?;
    stream.shutdown().await
}

/// A minimal HTTP/1.1 forward proxy.
///
/// It records the absolute-form request target (the thing the launcher must send
/// through a proxy) and forwards the request to the real origin. Only plain HTTP
/// targets are supported; the download tests never use TLS.
pub struct TestProxy {
    addr: SocketAddr,
    targets: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl TestProxy {
    /// Bind an ephemeral port and start accepting.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test proxy");
        let addr = listener.local_addr().expect("test proxy address");
        let targets = Arc::new(Mutex::new(Vec::new()));
        let task = {
            let targets = Arc::clone(&targets);
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let targets = Arc::clone(&targets);
                    tokio::spawn(async move {
                        let _ = serve_proxy(stream, targets).await;
                    });
                }
            })
        };
        Self {
            addr,
            targets,
            task,
        }
    }

    /// Proxy URL to hand to `HttpConfig::proxy`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Absolute-form targets seen so far, in order.
    pub fn targets(&self) -> Vec<String> {
        self.targets.lock().expect("proxy target log").clone()
    }

    /// Number of requests forwarded.
    pub fn request_count(&self) -> usize {
        self.targets.lock().expect("proxy target log").len()
    }
}

impl Drop for TestProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_proxy(
    mut client: TcpStream,
    targets: Arc<Mutex<Vec<String>>>,
) -> std::io::Result<()> {
    let head = read_head(&mut client).await?;
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let version = parts.next().unwrap_or("HTTP/1.1").to_owned();

    let Some(url) = Url::parse(&target)
        .ok()
        .filter(|url| url.scheme() == "http")
    else {
        let _ = client
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        return Ok(());
    };

    targets.lock().expect("proxy target log").push(target);

    let host = url.host_str().unwrap_or("127.0.0.1");
    let port = url.port_or_known_default().unwrap_or(80);
    let mut upstream = TcpStream::connect((host, port)).await?;

    let mut origin_target = url.path().to_owned();
    if let Some(query) = url.query() {
        origin_target.push('?');
        origin_target.push_str(query);
    }
    let mut request = format!("{method} {origin_target} {version}\r\n");
    for line in lines {
        if line.is_empty() {
            break;
        }
        if line
            .split_once(':')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case("proxy-connection"))
        {
            continue;
        }
        request.push_str(line);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    upstream.write_all(request.as_bytes()).await?;
    upstream.flush().await?;

    tokio::io::copy(&mut upstream, &mut client).await?;
    let _ = client.shutdown().await;
    Ok(())
}

async fn read_head(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(buffer);
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            return Ok(buffer);
        }
        if buffer.len() > 64 * 1024 {
            return Ok(buffer);
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}
