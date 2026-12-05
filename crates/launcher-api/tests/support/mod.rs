//! Tiny local HTTP/1.1 origin for facade integration tests.
//!
//! The real reqwest client runs against a real socket; there is no mock transport and
//! no second web stack in the build graph.

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// One in-process origin serving fixed routes.
pub struct TestServer {
    base: String,
    task: JoinHandle<()>,
}

impl TestServer {
    /// Start a server with path -> body routes.
    pub async fn start(routes: BTreeMap<String, Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local test server");
        let address = listener.local_addr().expect("local addr");
        let routes = Arc::new(routes);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buffer = vec![0_u8; 8192];
                    let Ok(read) = socket.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    let request = String::from_utf8_lossy(&buffer[..read]);
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let path = path.split('?').next().unwrap_or(path);
                    let body = routes.get(path).cloned();
                    let response = match body {
                        Some(body) => {
                            let mut response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                            .into_bytes();
                            response.extend_from_slice(&body);
                            response
                        }
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec(),
                    };
                    let _ = socket.write_all(&response).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self {
            base: format!("http://{address}"),
            task,
        }
    }

    /// Base URL without a trailing slash.
    pub fn base(&self) -> &str {
        &self.base
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Minimal Mojang manifest with one release entry pointing back at the fixture.
#[allow(dead_code)]
pub fn manifest(base: &str) -> Vec<u8> {
    format!(
        r#"{{
            "latest": {{ "release": "1.21.1", "snapshot": "1.21.1" }},
            "versions": [
                {{
                    "id": "1.21.1",
                    "type": "release",
                    "url": "{base}/version.json",
                    "time": "2024-08-08T12:00:00Z",
                    "releaseTime": "2024-08-08T12:00:00Z",
                    "sha1": "0000000000000000000000000000000000000000",
                    "complianceLevel": 1
                }}
            ]
        }}"#
    )
    .into_bytes()
}
