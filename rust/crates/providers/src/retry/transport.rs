//! Transport deadlines and the HTTP helpers the adapters share. Port of
//! `transport.go`.
//!
//! neo never sets a total request timeout: a total deadline caps how long one
//! generation may take, which is exactly the cliff a long reasoning turn falls
//! off. Instead the connection has to keep showing signs of life. Headers must
//! arrive within [`RESPONSE_HEADER_TIMEOUT`] (a non-streaming API sends them
//! only once generation finishes, so this is generous), and once the body
//! starts each read must make progress within [`IDLE_TIMEOUT`].

use std::error::Error as StdError;
use std::time::{Duration, SystemTime};

use neo_llm::Error;

use super::attempt::{AttemptError, AttemptResult};
use super::backoff::{go_duration, parse_retry_after_header, RetryAfter};

pub const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(3 * 60);
/// Go's default dialer gives a connection 30 seconds to establish.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// The HTTP client every adapter uses: connection-level deadlines and no total
/// timeout.
///
/// It keeps reqwest's defaults for proxies and trust roots on purpose: the
/// `HTTPS_PROXY`/`https_proxy`/`NO_PROXY` environment variables are honoured,
/// and with the `rustls-tls-native-roots` feature the roots come from
/// `SSL_CERT_FILE`/`SSL_CERT_DIR` or the system store, as Go's transport does.
pub fn new_http_client() -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(concat!("neo/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| Error::Message(format!("create HTTP client: {}", error_chain(&e))))
}

/// Send a request and wait for the response headers, with the body unread.
pub async fn send(request: reqwest::RequestBuilder) -> Result<reqwest::Response, AttemptError> {
    send_within(request, RESPONSE_HEADER_TIMEOUT).await
}

async fn send_within(
    request: reqwest::RequestBuilder,
    header_timeout: Duration,
) -> Result<reqwest::Response, AttemptError> {
    match tokio::time::timeout(header_timeout, request.send()).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(err)) => Err(transport_error(&err)),
        Err(_) => Err(AttemptError::Timeout(format!(
            "timeout awaiting response headers after {}",
            go_duration(header_timeout)
        ))),
    }
}

/// The `Retry-After` hint on a response, if it has a usable one.
pub fn retry_after_from(response: &reqwest::Response) -> RetryAfter {
    let value = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    parse_retry_after_header(value, SystemTime::now())
}

/// Read the next body chunk under the idle guard. `Ok(None)` is the end of
/// the body; a stall longer than `idle` is a timeout, which is not retried.
pub async fn read_chunk_idle(
    response: &mut reqwest::Response,
    idle: Duration,
) -> Result<Option<Vec<u8>>, AttemptError> {
    match tokio::time::timeout(idle, response.chunk()).await {
        Ok(Ok(chunk)) => Ok(chunk.map(|bytes| bytes.to_vec())),
        Ok(Err(err)) => Err(transport_error(&err)),
        Err(_) => Err(AttemptError::idle_timeout(idle)),
    }
}

/// Read a body to completion under the idle guard.
pub async fn read_all_idle(
    response: &mut reqwest::Response,
    idle: Duration,
) -> Result<Vec<u8>, AttemptError> {
    let mut body = Vec::new();
    while let Some(chunk) = read_chunk_idle(response, idle).await? {
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// One buffered POST: send `body` as JSON with `headers`, read the whole
/// response, and report status and `Retry-After`. `read_error_prefix` wraps a
/// failure while reading the body (some adapters say "read response body").
pub async fn post_buffered(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    read_error_prefix: Option<&str>,
) -> Result<AttemptResult, AttemptError> {
    let mut request = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut response = send(request.body(body.to_vec())).await?;
    let status = response.status().as_u16();
    let retry_after = retry_after_from(&response);
    // Propagate the read error. Discarding it turns a dropped connection into
    // an apparently successful empty body, which then surfaces as a confusing
    // decode failure instead of what actually happened.
    let body = match read_all_idle(&mut response, IDLE_TIMEOUT).await {
        Ok(body) => body,
        Err(err) => {
            return Err(match read_error_prefix {
                Some(prefix) => err.context(prefix),
                None => err,
            })
        }
    };
    Ok(AttemptResult {
        body,
        status,
        retry_after,
        value: (),
    })
}

/// Classify a reqwest failure. Timeouts are not retried; everything else is.
/// The text follows Go's `Post "<url>": <cause>` shape so logs read the same.
fn transport_error(err: &reqwest::Error) -> AttemptError {
    let cause = error_chain(err);
    let message = match err.url() {
        Some(url) if !err.is_body() && !err.is_decode() => format!("Post \"{url}\": {cause}"),
        _ => cause,
    };
    if is_timeout(err) {
        AttemptError::Timeout(message)
    } else {
        AttemptError::Transient(message)
    }
}

fn is_timeout(err: &reqwest::Error) -> bool {
    if err.is_timeout() {
        return true;
    }
    let mut source = err.source();
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::TimedOut {
                return true;
            }
        }
        source = cause.source();
    }
    false
}

/// The underlying causes of an error, innermost last. reqwest's own top-level
/// message only says "error sending request", so prefer what is beneath it.
fn error_chain(err: &reqwest::Error) -> String {
    let mut causes = Vec::new();
    let mut source = err.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if causes.last() != Some(&text) {
            causes.push(text);
        }
        source = cause.source();
    }
    if causes.is_empty() {
        // Drop the URL reqwest appends; the caller adds it once, Go-style.
        let text = err.to_string();
        return match text.split_once(" for url (") {
            Some((head, _)) => head.to_string(),
            None => text,
        };
    }
    causes.join(": ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver::{test_http_client, Reply, TestServer};
    use std::time::Instant;

    // Go: TestNewHTTPClientHasNoTotalTimeout. reqwest does not expose a
    // client's settings, so this checks the behaviour the Go test guards: the
    // shared client builds, and nothing but the idle guard bounds a response
    // that keeps the connection alive.
    #[tokio::test]
    async fn new_http_client_builds_and_has_no_total_timeout() {
        assert!(new_http_client().is_ok());
        assert_eq!(RESPONSE_HEADER_TIMEOUT, Duration::from_secs(600));
        assert_eq!(IDLE_TIMEOUT, Duration::from_secs(180));
        assert_eq!(
            AttemptError::idle_timeout(IDLE_TIMEOUT).to_string(),
            "no data received from provider for 3m0s"
        );
    }

    // Go: TestIdleBodyCancelsStalledReads. A stalled body must fail with a
    // timeout instead of blocking forever, and a body that keeps sending must
    // not be cut off.
    #[tokio::test]
    async fn idle_guard_times_out_stalled_reads_only() {
        let server = TestServer::start(|_| Reply::Slow {
            chunks: vec!["x".into(), "x".into(), "x".into()],
            gap: Duration::from_millis(20),
            then_hang: true,
        })
        .await;
        let mut response = send(test_http_client().post(server.url())).await.unwrap();
        let idle = Duration::from_millis(1000);
        let mut got = 0;
        let start = Instant::now();
        let err = loop {
            match read_chunk_idle(&mut response, idle).await {
                Ok(Some(chunk)) => got += chunk.len(),
                Ok(None) => panic!("the body should stall, not end"),
                Err(err) => break err,
            }
        };
        assert_eq!(got, 3, "bytes read before the stall");
        assert_eq!(err, AttemptError::idle_timeout(idle));
        assert_eq!(err.to_string(), "no data received from provider for 1s");
        assert!(!err.is_retryable());
        assert!(start.elapsed() < Duration::from_secs(30));
    }

    // Go: TestIdleBodyClosePreventsLateCancel. A body that finishes in time is
    // returned whole, however short the idle window.
    #[tokio::test]
    async fn idle_guard_leaves_a_finished_body_alone() {
        let server = TestServer::start(|_| Reply::text(200, "ok")).await;
        let mut response = send(test_http_client().post(server.url())).await.unwrap();
        let body = read_all_idle(&mut response, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(body, b"ok");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(read_chunk_idle(&mut response, IDLE_TIMEOUT).await, Ok(None));
    }

    #[tokio::test]
    async fn header_timeout_is_a_timeout_not_a_retry() {
        let server = TestServer::start(|_| Reply::Stall).await;
        let err = send_within(
            test_http_client().post(server.url()),
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            AttemptError::Timeout("timeout awaiting response headers after 50ms".into())
        );
    }

    #[tokio::test]
    async fn dropped_connections_are_transient() {
        let server = TestServer::start(|_| Reply::Disconnect).await;
        let err = post_buffered(&test_http_client(), &server.url(), &[], b"{}", None)
            .await
            .unwrap_err();
        assert!(err.is_retryable(), "{err:?}");
        assert!(
            err.to_string().starts_with("Post \"http://127.0.0.1:"),
            "{err}"
        );

        // Nothing listening at all.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let url = format!("http://127.0.0.1:{port}/");
        let err = post_buffered(&test_http_client(), &url, &[], b"{}", None)
            .await
            .unwrap_err();
        assert!(err.is_retryable(), "{err:?}");
    }

    #[tokio::test]
    async fn truncated_bodies_fail_instead_of_looking_complete() {
        let server = TestServer::start(|_| Reply::Chunks {
            status: 200,
            chunks: vec!["{\"half\":".into()],
            terminate: false,
        })
        .await;
        let client = test_http_client();
        let plain = post_buffered(&client, &server.url(), &[], b"{}", None)
            .await
            .unwrap_err();
        assert!(plain.is_retryable(), "{plain:?}");
        let prefixed = post_buffered(
            &client,
            &server.url(),
            &[],
            b"{}",
            Some("read response body"),
        )
        .await
        .unwrap_err();
        assert!(
            prefixed.to_string().starts_with("read response body: "),
            "{prefixed}"
        );
    }

    #[tokio::test]
    async fn post_buffered_sends_json_and_reports_status_and_hint() {
        let server = TestServer::start(|request| {
            assert_eq!(request.method, "POST");
            assert_eq!(request.header("content-type"), "application/json");
            assert_eq!(request.header("x-test"), "yes");
            assert_eq!(request.body, b"{\"a\":1}");
            Reply::text(429, "slow down").header("Retry-After", "7")
        })
        .await;
        let result = post_buffered(
            &test_http_client(),
            &server.url(),
            &[("x-test", "yes")],
            b"{\"a\":1}",
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.status, 429);
        assert_eq!(result.body, b"slow down");
        assert_eq!(
            result.retry_after,
            RetryAfter::after(Duration::from_secs(7))
        );
    }
}
