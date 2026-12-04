//! Adapter between `reqwest` 0.13 and `oauth2` 5.0.
//!
//! `oauth2` has a `reqwest` feature, but it pins `reqwest ^0.12`, and we already
//! standardised on 0.13 for everything else. Rather than drag a second copy of
//! reqwest into the graph, we plug into the public `AsyncHttpClient` trait with a
//! plain closure. Both crates speak `http` 1.x, so the request/response types on
//! the wire line up without conversion games.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// Hard ceiling for every outbound call. Nothing here should take longer than a
/// human can wait, and a hung TLS handshake shouldn't hang the launcher.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Build the shared client: no redirects, 30 second timeout.
///
/// Disabling redirects is not paranoia for its own sake — oauth2's own docs ask
/// for it, and it keeps a hijacked endpoint from bouncing a bearer token
/// somewhere else.
pub(crate) fn build_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()
        .unwrap_or_default()
}

/// Transport failure from our side (DNS, TLS, timeouts, malformed response).
///
/// Deliberately carries only a short message: request bodies contain tokens and
/// must never end up in an error string.
#[derive(Debug)]
pub(crate) struct HttpError(String);

impl HttpError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for HttpError {}

/// Boxed future so the closure below has one concrete return type.
type BoxFuture = Pin<Box<dyn Future<Output = Result<oauth2::HttpResponse, HttpError>> + Send>>;

/// Wrap a reqwest client into something `oauth2` can drive.
///
/// The returned closure is `Fn` (not `FnOnce`) because the device code flow polls
/// the token endpoint several times with the same client.
pub(crate) fn oauth_http(client: reqwest::Client) -> impl Fn(oauth2::HttpRequest) -> BoxFuture {
    move |request| {
        let client = client.clone();
        Box::pin(async move { send(client, request).await })
    }
}

async fn send(
    client: reqwest::Client,
    request: oauth2::HttpRequest,
) -> Result<oauth2::HttpResponse, HttpError> {
    let method = reqwest::Method::from_bytes(request.method().as_str().as_bytes())
        .map_err(|err| HttpError::new(format!("unsupported http method: {err}")))?;
    let url = request.uri().to_string();

    let mut builder = client.request(method, url);
    for (name, value) in request.headers() {
        builder = builder.header(name.as_str(), value.as_bytes());
    }

    let response = builder
        .body(request.into_body())
        .send()
        .await
        .map_err(|err| HttpError::new(format!("request failed: {err}")))?;

    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response
        .bytes()
        .await
        .map_err(|err| HttpError::new(format!("could not read response body: {err}")))?
        .to_vec();

    let mut out = oauth2::http::Response::builder().status(status);
    for (name, value) in headers.iter() {
        out = out.header(name.as_str(), value.as_bytes());
    }

    out.body(body)
        .map_err(|err| HttpError::new(format!("could not build oauth response: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_builds_without_panicking() {
        let _ = build_client();
    }

    #[test]
    fn http_error_display_is_plain() {
        let err = HttpError::new("boom");
        assert_eq!(err.to_string(), "boom");
    }
}
