//! Loopback listener for the authorization code redirect.
//!
//! The browser hits `http://localhost:<port>/<path>?code=…&state=…`; this module owns
//! the tiny HTTP server that accepts exactly that request and hands the query back to
//! the caller. No external HTTP stack: the request is small and the response is static,
//! so a `TcpListener` plus two `tokio::io` traits are all it takes.

use std::net::SocketAddr;
use std::time::Duration;

use auth_core::AuthError;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

use crate::oauth;

/// How long the user has to finish the login in the browser.
pub(crate) const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Unrelated requests (favicon, `/`, bots, probes) we answer before giving up. Without
/// a cap a local machine could keep the listener alive forever by poking it.
pub(crate) const MAX_JUNK_REQUESTS: usize = 10;

/// Request head cap. A browser sends a few hundred bytes; 8 KiB is generous and stops
/// a client from streaming an endless body into memory.
const MAX_REQUEST_BYTES: usize = 8 * 1024;

const SUCCESS_PAGE: &str = "<!doctype html><html><body><p>You can close this window and return to the launcher.</p></body></html>";
const ERROR_PAGE: &str = "<!doctype html><html><body><p>Sign-in failed. Return to the launcher and try again.</p></body></html>";
const NOT_FOUND_PAGE: &str = "<!doctype html><html><body><p>Not found.</p></body></html>";

/// Where the listener has to sit, derived from the configured redirect URI.
///
/// Only the port and the path matter: the bind address is always `127.0.0.1`, so the
/// callback is never exposed on a public interface even if the redirect says
/// `localhost`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallbackEndpoint {
    port: u16,
    path: String,
}

impl CallbackEndpoint {
    /// Parse the redirect URI into the address and path the listener has to serve.
    pub(crate) fn parse(redirect_uri: &str) -> Result<Self, AuthError> {
        let url = Url::parse(redirect_uri).map_err(|err| {
            AuthError::Configuration(format!("invalid redirect uri {redirect_uri:?}: {err}"))
        })?;

        // https would need a certificate; a loopback listener is plain http by design
        if url.scheme() != "http" {
            return Err(AuthError::Configuration(format!(
                "the loopback redirect uri must use http, got {}",
                url.scheme()
            )));
        }

        match url.host_str() {
            Some("localhost" | "127.0.0.1") => {}
            other => {
                return Err(AuthError::Configuration(format!(
                    "the loopback redirect uri must point at localhost or 127.0.0.1, got {}",
                    other.unwrap_or("<none>")
                )));
            }
        }

        let port = url
            .port_or_known_default()
            .ok_or_else(|| AuthError::Configuration("the redirect uri has no port".to_string()))?;

        let path = match url.path() {
            "" => "/".to_string(),
            path => path.to_string(),
        };

        Ok(Self { port, path })
    }
}

/// Bind the listener on `127.0.0.1:<port>`. A busy port is a configuration problem, not
/// a network failure: the launcher has to pick another one.
pub(crate) async fn bind_callback_listener(
    endpoint: &CallbackEndpoint,
) -> Result<TcpListener, AuthError> {
    let addr = SocketAddr::from(([127, 0, 0, 1], endpoint.port));

    TcpListener::bind(addr).await.map_err(|err| {
        AuthError::Configuration(format!(
            "could not bind the browser callback listener on {addr}: {err}; \
             another app may already be using port {}",
            endpoint.port
        ))
    })
}

/// Wait for the redirect, then return its query rebuilt as `code=…&state=…`.
///
/// The whole wait is bounded by [`CALLBACK_TIMEOUT`]; on timeout the listener is dropped
/// (and closed) because it lives in the future that is being cancelled.
pub(crate) async fn accept_callback(
    listener: TcpListener,
    endpoint: &CallbackEndpoint,
    expected_state: &str,
) -> Result<String, AuthError> {
    tokio::time::timeout(
        CALLBACK_TIMEOUT,
        accept_until_callback(listener, endpoint, expected_state),
    )
    .await
    .map_err(|_| AuthError::OAuth("timed out waiting for the browser callback".to_string()))?
}

async fn accept_until_callback(
    listener: TcpListener,
    endpoint: &CallbackEndpoint,
    expected_state: &str,
) -> Result<String, AuthError> {
    let mut junk = 0usize;

    loop {
        let (mut stream, _peer) = listener
            .accept()
            .await
            .map_err(|err| local_io("accept a callback connection", err))?;

        let head = match read_request_head(&mut stream).await {
            Ok(head) => head,
            // a half-open or broken connection is just noise, not a fatal error
            Err(_) => {
                count_junk(&mut junk)?;
                continue;
            }
        };

        let Some((method, target)) = request_line(&head) else {
            let _ = write_http_response(&mut stream, 400, ERROR_PAGE).await;
            count_junk(&mut junk)?;
            continue;
        };

        let (path, query) = split_target(target);

        // favicon requests, probes, POSTs to the right path: answer and keep waiting
        if method != "GET" || path != endpoint.path {
            let _ = write_http_response(&mut stream, 404, NOT_FOUND_PAGE).await;
            count_junk(&mut junk)?;
            continue;
        }

        match parse_callback_query(query) {
            CallbackQuery::Code { code, state } => {
                // verify before answering, so a spoofed callback does not look like success
                if let Err(err) = oauth::verify_state(expected_state, state.as_deref()) {
                    let _ = write_http_response(&mut stream, 400, ERROR_PAGE).await;
                    return Err(err);
                }

                let _ = write_http_response(&mut stream, 200, SUCCESS_PAGE).await;
                return Ok(rebuild_query(&code, state.as_deref()));
            }
            CallbackQuery::Failure { error, description } => {
                let _ = write_http_response(&mut stream, 400, ERROR_PAGE).await;
                return Err(rejection(error, description));
            }
            CallbackQuery::Empty => {
                let _ = write_http_response(&mut stream, 400, ERROR_PAGE).await;
                return Err(AuthError::OAuth(
                    "the browser callback has no authorization code".to_string(),
                ));
            }
        }
    }
}

/// The bits of the redirect we care about, already URL-decoded.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CallbackQuery {
    /// Happy path: a code and (normally) the state that came with it.
    Code { code: String, state: Option<String> },
    /// Microsoft declined the request, e.g. `error=access_denied`.
    Failure {
        error: String,
        description: Option<String>,
    },
    /// No code and no error — not a callback we can use.
    Empty,
}

/// Parse a redirect query string. Values are URL-decoded; an empty `code=` counts as
/// missing.
pub(crate) fn parse_callback_query(query: &str) -> CallbackQuery {
    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut description = None;

    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "error" => error = Some(value.into_owned()),
            "error_description" => description = Some(value.into_owned()),
            _ => {}
        }
    }

    if let Some(error) = error {
        return CallbackQuery::Failure { error, description };
    }

    match code.filter(|code| !code.is_empty()) {
        Some(code) => CallbackQuery::Code { code, state },
        None => CallbackQuery::Empty,
    }
}

/// Write one tiny static HTTP response and close the connection.
pub(crate) async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    body: &str,
) -> Result<(), AuthError> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    };

    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len()
    );

    stream
        .write_all(response.as_bytes())
        .await
        .map_err(|err| local_io("write the callback response", err))?;
    stream
        .shutdown()
        .await
        .map_err(|err| local_io("close the callback connection", err))
}

/// Read the request head (up to the blank line) without trusting the client's size.
async fn read_request_head(stream: &mut TcpStream) -> Result<String, AuthError> {
    let mut buffer = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];

    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|err| local_io("read the callback request", err))?;
        if read == 0 {
            break;
        }

        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n")
            || buffer.len() >= MAX_REQUEST_BYTES
        {
            break;
        }
    }

    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

/// Method and request target from the first line, if there is one.
fn request_line(head: &str) -> Option<(&str, &str)> {
    let mut parts = head.lines().next()?.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    Some((method, target))
}

/// Split `/callback?code=…` into the path and the query.
fn split_target(target: &str) -> (&str, &str) {
    match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    }
}

/// Rebuild the query for [`crate::MicrosoftProvider::exchange_authorization_code`],
/// percent-encoding the values again so a code with `+` or `=` survives.
fn rebuild_query(code: &str, state: Option<&str>) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("code", code);
    if let Some(state) = state {
        serializer.append_pair("state", state);
    }
    serializer.finish()
}

/// A short OAuth error for a declined request; the description is trimmed and capped.
fn rejection(error: String, description: Option<String>) -> AuthError {
    match description {
        Some(description) if !description.trim().is_empty() => {
            let description: String = description.trim().chars().take(200).collect();
            AuthError::OAuth(format!("{error}: {description}"))
        }
        _ => AuthError::OAuth(error),
    }
}

fn count_junk(junk: &mut usize) -> Result<(), AuthError> {
    *junk += 1;
    if *junk >= MAX_JUNK_REQUESTS {
        return Err(AuthError::OAuth(format!(
            "gave up after {MAX_JUNK_REQUESTS} unrelated requests to the browser callback"
        )));
    }
    Ok(())
}

fn local_io(action: &str, err: std::io::Error) -> AuthError {
    AuthError::Network(format!("could not {action}: {err}"))
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    fn endpoint_for(port: u16) -> CallbackEndpoint {
        CallbackEndpoint::parse(&format!("http://127.0.0.1:{port}/callback"))
            .expect("test redirect uri is valid")
    }

    async fn send_request(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.expect("read");
        String::from_utf8_lossy(&response).into_owned()
    }

    async fn spawn_callback_server() -> (
        SocketAddr,
        tokio::task::JoinHandle<Result<String, AuthError>>,
    ) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let endpoint = endpoint_for(addr.port());
        let handle = tokio::spawn(async move { accept_callback(listener, &endpoint, "xyz").await });
        (addr, handle)
    }

    #[test]
    fn endpoint_comes_from_the_redirect_uri() {
        let endpoint =
            CallbackEndpoint::parse("http://localhost:27666/callback").expect("valid uri");
        assert_eq!(endpoint.port, 27666);
        assert_eq!(endpoint.path, "/callback");
    }

    #[test]
    fn endpoint_defaults_an_empty_path_to_root() {
        let endpoint = CallbackEndpoint::parse("http://localhost:27666").expect("valid uri");
        assert_eq!(endpoint.path, "/");
    }

    #[test]
    fn endpoint_rejects_non_loopback_targets() {
        assert!(CallbackEndpoint::parse("https://example.com/callback").is_err());
        assert!(CallbackEndpoint::parse("http://0.0.0.0:8080/callback").is_err());
        assert!(CallbackEndpoint::parse("not a url").is_err());
    }

    #[test]
    fn parses_code_and_state() {
        let parsed = parse_callback_query("code=abc&state=xyz");
        assert!(
            matches!(&parsed, CallbackQuery::Code { code, state } if code == "abc" && state.as_deref() == Some("xyz")),
            "{parsed:?}"
        );
    }

    #[test]
    fn decodes_url_encoded_values() {
        let parsed = parse_callback_query("code=M.R3_BAY.abc%2B123%3D&state=st%20ate");
        assert!(
            matches!(&parsed, CallbackQuery::Code { code, state } if code == "M.R3_BAY.abc+123=" && state.as_deref() == Some("st ate")),
            "{parsed:?}"
        );
    }

    #[test]
    fn parses_an_error_callback() {
        let parsed = parse_callback_query("error=access_denied&error_description=user%20said%20no");
        assert!(
            matches!(&parsed, CallbackQuery::Failure { error, description } if error == "access_denied" && description.as_deref() == Some("user said no")),
            "{parsed:?}"
        );
    }

    #[test]
    fn missing_code_is_empty() {
        assert_eq!(parse_callback_query("state=xyz"), CallbackQuery::Empty);
        assert_eq!(parse_callback_query(""), CallbackQuery::Empty);
        assert_eq!(parse_callback_query("code="), CallbackQuery::Empty);
    }

    #[test]
    fn rebuild_roundtrips_special_characters() {
        let rebuilt = rebuild_query("abc+123=", Some("st ate"));
        let parsed = parse_callback_query(&rebuilt);
        assert!(
            matches!(&parsed, CallbackQuery::Code { code, state } if code == "abc+123=" && state.as_deref() == Some("st ate")),
            "{parsed:?}"
        );
    }

    #[tokio::test]
    async fn accepts_the_callback_and_answers_200() {
        let (addr, server) = spawn_callback_server().await;

        let response = send_request(
            addr,
            "GET /callback?code=abc&state=xyz HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("Connection: close"), "{response}");
        assert!(response.contains("You can close this window"), "{response}");

        let query = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server task timed out")
            .expect("server task panicked")
            .expect("callback accepted");
        assert_eq!(query, "code=abc&state=xyz");
    }

    #[tokio::test]
    async fn wrong_path_answers_404_and_the_listener_keeps_waiting() {
        let (addr, server) = spawn_callback_server().await;

        let first =
            send_request(addr, "GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(first.starts_with("HTTP/1.1 404"), "{first}");

        let second = send_request(
            addr,
            "GET /callback?code=abc&state=xyz HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(second.starts_with("HTTP/1.1 200"), "{second}");

        let query = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server task timed out")
            .expect("server task panicked")
            .expect("callback accepted");
        assert_eq!(query, "code=abc&state=xyz");
    }

    #[tokio::test]
    async fn error_callback_answers_400_without_tokens() {
        let (addr, server) = spawn_callback_server().await;

        let response = send_request(
            addr,
            "GET /callback?error=access_denied&error_description=nope&state=xyz HTTP/1.1\r\n\r\n",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");

        let error = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server task timed out")
            .expect("server task panicked")
            .expect_err("declined request is an error");
        assert!(
            matches!(&error, AuthError::OAuth(message) if message.contains("access_denied")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn wrong_state_answers_400_and_is_rejected() {
        let (addr, server) = spawn_callback_server().await;

        let response =
            send_request(addr, "GET /callback?code=abc&state=wrong HTTP/1.1\r\n\r\n").await;
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");

        let error = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server task timed out")
            .expect("server task panicked")
            .expect_err("state mismatch is an error");
        assert!(matches!(error, AuthError::OAuth(_)), "{error}");
    }

    #[tokio::test]
    async fn gives_up_after_ten_junk_requests() {
        let (addr, server) = spawn_callback_server().await;

        for _ in 0..MAX_JUNK_REQUESTS {
            let response = send_request(addr, "GET /nope HTTP/1.1\r\n\r\n").await;
            assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        }

        let error = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server task timed out")
            .expect("server task panicked")
            .expect_err("too much noise is an error");
        assert!(matches!(error, AuthError::OAuth(_)), "{error}");
    }

    #[tokio::test]
    async fn busy_port_is_a_configuration_error() {
        let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let port = occupied.local_addr().expect("local addr").port();
        let endpoint = endpoint_for(port);

        let error = bind_callback_listener(&endpoint)
            .await
            .expect_err("port is occupied");
        assert!(matches!(error, AuthError::Configuration(_)), "{error}");
        assert!(error.to_string().contains("bind"), "{error}");
    }
}
