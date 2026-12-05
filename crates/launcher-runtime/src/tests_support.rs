//! A tiny local HTTP/1.1 server for integration tests.
//!
//! The download manager and the manifest clients run against a real socket, so
//! tests exercise the production reqwest path without touching the network. This
//! is intentionally a GET-only server: it is the origin under test, not a web
//! framework.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// Running test origin.
pub(crate) struct TestServer {
    addr: SocketAddr,
    routes: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    handle: JoinHandle<()>,
}

impl TestServer {
    /// Bind `127.0.0.1:0` and start accepting requests.
    pub(crate) async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let routes = Arc::new(Mutex::new(HashMap::<String, Vec<u8>>::new()));
        let routes_for_task = Arc::clone(&routes);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let routes = Arc::clone(&routes_for_task);
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 16 * 1024];
                    let Ok(read) = socket.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    let request = String::from_utf8_lossy(&buffer[..read]);
                    let target = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let path = target.split('?').next().unwrap_or(target);
                    let body = routes
                        .lock()
                        .ok()
                        .and_then(|routes| routes.get(path).cloned());
                    let response = match body {
                        Some(body) => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let mut response = header.into_bytes();
                            response.extend_from_slice(&body);
                            response
                        }
                        None => {
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_vec()
                        }
                    };
                    let _ = socket.write_all(&response).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self {
            addr,
            routes,
            handle,
        }
    }

    /// Register or replace one route body.
    pub(crate) fn add(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.routes
            .lock()
            .expect("routes")
            .insert(path.to_owned(), body.into());
    }

    /// Absolute URL for one path; an empty path returns the origin.
    pub(crate) fn url(&self, path: &str) -> String {
        if path.is_empty() {
            format!("http://{}", self.addr)
        } else if path.starts_with('/') {
            format!("http://{}{}", self.addr, path)
        } else {
            format!("http://{}/{}", self.addr, path)
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}
