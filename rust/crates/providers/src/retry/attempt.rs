//! The attempt loop. Port of `attempt.go` and the error classification from
//! `transport.go`.

use std::future::Future;
use std::time::Duration;

use neo_base::{logx, Ctx, CtxError};
use neo_llm::{Error, HttpError};
use serde_json::json;

use super::backoff::{delay, go_duration, RetryAfter};

pub const DEFAULT_BASE_DELAY: Duration = Duration::from_millis(500);

/// What one attempt produced: an HTTP status with its buffered body, plus an
/// adapter-specific `value` for responses that are not a buffered body (the
/// Anthropic adapter returns its reassembled stream this way).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttemptResult<T = ()> {
    pub body: Vec<u8>,
    pub status: u16,
    pub retry_after: RetryAfter,
    pub value: T,
}

/// Why an attempt failed before producing an HTTP status worth judging.
///
/// Go classifies errors after the fact (`retry.Permanent`, `net.Error.Timeout`);
/// here the attempt says which kind it is when it builds the error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AttemptError {
    /// Worth repeating: connection reset, truncated stream, refresh hiccup.
    #[error("{0}")]
    Transient(String),
    /// A deadline passed. Not repeated: the request already ran for the full
    /// deadline, and repeating a generation that long compounds the wait.
    #[error("{0}")]
    Timeout(String),
    /// Retrying cannot fix it: a missing login, a malformed response body.
    #[error("{0}")]
    Permanent(String),
}

impl AttemptError {
    pub fn transient(message: impl Into<String>) -> Self {
        AttemptError::Transient(message.into())
    }

    pub fn permanent(message: impl Into<String>) -> Self {
        AttemptError::Permanent(message.into())
    }

    /// The provider sent nothing for `idle`.
    pub fn idle_timeout(idle: Duration) -> Self {
        AttemptError::Timeout(format!(
            "no data received from provider for {}",
            go_duration(idle)
        ))
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            AttemptError::Transient(_) => true,
            AttemptError::Timeout(_) | AttemptError::Permanent(_) => false,
        }
    }

    /// Prefix the message (Go's `fmt.Errorf("prefix: %w", err)`), keeping the kind.
    pub fn context(self, prefix: &str) -> Self {
        match self {
            AttemptError::Transient(m) => AttemptError::Transient(format!("{prefix}: {m}")),
            AttemptError::Timeout(m) => AttemptError::Timeout(format!("{prefix}: {m}")),
            AttemptError::Permanent(m) => AttemptError::Permanent(format!("{prefix}: {m}")),
        }
    }
}

/// Reads a retry hint out of an error body (Anthropic's `retry_after`).
pub type RetryAfterBodyFn = fn(&[u8]) -> RetryAfter;

#[derive(Debug, Clone, Copy)]
pub struct Options<'a> {
    /// Adapter name, for log records.
    pub provider: &'a str,
    /// Retries after the first attempt.
    pub max_retries: u32,
    /// Zero means [`DEFAULT_BASE_DELAY`].
    pub base_delay: Duration,
    /// Which statuses to retry; `None` means [`default_retryable_status`].
    pub retryable: Option<fn(u16) -> bool>,
    /// Consulted only when the response had no usable `Retry-After` header.
    pub retry_after_body: Option<RetryAfterBodyFn>,
    /// Provider name used in the error once retries run out; empty means `provider`.
    pub error_label: &'a str,
}

impl<'a> Options<'a> {
    pub fn new(provider: &'a str, max_retries: u32, base_delay: Duration) -> Self {
        Options {
            provider,
            max_retries,
            base_delay,
            retryable: None,
            retry_after_body: None,
            error_label: provider,
        }
    }
}

/// 429 and every 5xx.
pub fn default_retryable_status(status: u16) -> bool {
    status == 429 || status >= 500
}

/// Sleep for `d`, or return early with the reason `ctx` ended.
pub async fn sleep(ctx: &Ctx, d: Duration) -> Result<(), CtxError> {
    if let Some(err) = ctx.err() {
        return Err(err);
    }
    ctx.sleep(d).await
}

/// Run `attempt` until it yields a status that is not retryable, a failure
/// that is not worth repeating, or the retry budget is spent (Go's `retry.Do`).
///
/// A non-retryable error status (for example 400) is returned as `Ok`: the
/// adapter turns it into its own [`HttpError`]. When `ctx` ends, the error is
/// [`Error::Context`], so it reads exactly "context deadline exceeded" or
/// "context canceled" whatever the transport was doing at the time.
pub async fn run<T, F, Fut>(
    ctx: &Ctx,
    opts: Options<'_>,
    mut attempt: F,
) -> Result<AttemptResult<T>, Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<AttemptResult<T>, AttemptError>>,
{
    let max_retries = opts.max_retries;
    let base_delay = if opts.base_delay.is_zero() {
        DEFAULT_BASE_DELAY
    } else {
        opts.base_delay
    };
    let retryable = opts.retryable.unwrap_or(default_retryable_status);
    let label = if opts.error_label.is_empty() {
        opts.provider
    } else {
        opts.error_label
    };

    let mut tries: u32 = 0;
    loop {
        logx::debug(
            "provider attempt",
            &[
                ("provider", json!(opts.provider)),
                ("attempt", json!(u64::from(tries) + 1)),
                ("max_attempts", json!(u64::from(max_retries) + 1)),
            ],
        );
        // Dropping the attempt when the context ends cancels the request,
        // which is what cancelling a Go request context does.
        let outcome = match ctx.run(attempt()).await {
            Ok(outcome) => outcome,
            Err(ended) => return Err(canceled(opts.provider, ended)),
        };
        let result = match outcome {
            Ok(result) => result,
            Err(err) => {
                if let Some(ended) = ctx.err() {
                    return Err(canceled(opts.provider, ended));
                }
                if tries == max_retries || !err.is_retryable() {
                    logx::debug(
                        "provider transport failed",
                        &[
                            ("provider", json!(opts.provider)),
                            ("attempt", json!(u64::from(tries) + 1)),
                            ("error", json!(err.to_string())),
                        ],
                    );
                    return Err(Error::Message(err.to_string()));
                }
                let wait = delay(base_delay, tries, RetryAfter::absent());
                logx::debug(
                    "provider retry scheduled",
                    &[
                        ("provider", json!(opts.provider)),
                        ("attempt", json!(u64::from(tries) + 1)),
                        ("reason", json!("transport_error")),
                        ("delay", json!(go_duration(wait))),
                        ("error", json!(err.to_string())),
                    ],
                );
                sleep(ctx, wait).await?;
                tries += 1;
                continue;
            }
        };

        if !retryable(result.status) {
            return Ok(result);
        }
        if tries == max_retries {
            logx::debug(
                "provider retries exhausted",
                &[
                    ("provider", json!(opts.provider)),
                    ("status", json!(result.status)),
                    (
                        "body",
                        logx::payload_value(&String::from_utf8_lossy(&result.body)),
                    ),
                ],
            );
            return Err(Error::Http(HttpError::new(
                label,
                result.status,
                &result.body,
            )));
        }
        let mut retry_after = result.retry_after;
        if !retry_after.present {
            if let Some(from_body) = opts.retry_after_body {
                retry_after = from_body(&result.body);
            }
        }
        let wait = delay(base_delay, tries, retry_after);
        logx::debug(
            "provider retry scheduled",
            &[
                ("provider", json!(opts.provider)),
                ("attempt", json!(u64::from(tries) + 1)),
                ("reason", json!("http_retryable")),
                ("status", json!(result.status)),
                ("delay", json!(go_duration(wait))),
                ("retry_after_present", json!(retry_after.present)),
                (
                    "body",
                    logx::payload_value(&String::from_utf8_lossy(&result.body)),
                ),
            ],
        );
        sleep(ctx, wait).await?;
        tries += 1;
    }
}

fn canceled(provider: &str, ended: CtxError) -> Error {
    logx::debug(
        "provider request canceled",
        &[
            ("provider", json!(provider)),
            ("error", json!(ended.to_string())),
        ],
    );
    Error::Context(ended)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    fn opts(max_retries: u32) -> Options<'static> {
        Options::new("p", max_retries, Duration::from_millis(1))
    }

    fn status(status: u16, retry_after: RetryAfter) -> AttemptResult {
        AttemptResult {
            status,
            retry_after,
            body: br#"{"error":{"type":"overloaded_error","message":"Overloaded"}}"#.to_vec(),
            value: (),
        }
    }

    // Go: TestSleepReturnsContextCancellation
    #[tokio::test]
    async fn sleep_returns_context_cancellation() {
        let ctx = Ctx::background().with_cancel();
        ctx.cancel();
        assert_eq!(
            sleep(&ctx, Duration::from_secs(3600)).await,
            Err(CtxError::Canceled)
        );
        // Even a zero-length sleep reports an ended context.
        assert_eq!(sleep(&ctx, Duration::ZERO).await, Err(CtxError::Canceled));
        assert_eq!(sleep(&Ctx::background(), Duration::ZERO).await, Ok(()));
    }

    // Go: TestDoDoesNotRetryPermanentErrors
    #[tokio::test]
    async fn does_not_retry_permanent_errors() {
        let attempts = AtomicU32::new(0);
        let err = run(&Ctx::background(), opts(3), || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err::<AttemptResult, _>(AttemptError::permanent("not logged in"))
        })
        .await
        .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(err.to_string(), "not logged in");
    }

    // Go: TestDoDoesNotRetryTimeouts
    #[tokio::test]
    async fn does_not_retry_timeouts() {
        let attempts = AtomicU32::new(0);
        let err = run(&Ctx::background(), opts(3), || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err::<AttemptResult, _>(AttemptError::idle_timeout(Duration::from_secs(180)))
        })
        .await
        .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(err.to_string(), "no data received from provider for 3m0s");
    }

    // Go: TestDoStillRetriesTransientTransportErrors
    #[tokio::test]
    async fn still_retries_transient_transport_errors() {
        let attempts = AtomicU32::new(0);
        let result = run(&Ctx::background(), opts(2), || async {
            if attempts.fetch_add(1, Ordering::SeqCst) + 1 < 3 {
                return Err(AttemptError::transient("connection reset"));
            }
            Ok(status(200, RetryAfter::absent()))
        })
        .await
        .unwrap();
        assert_eq!(result.status, 200);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn transient_errors_surface_after_the_budget_is_spent() {
        let attempts = AtomicU32::new(0);
        let err = run(&Ctx::background(), opts(2), || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err::<AttemptResult, _>(AttemptError::transient("connection reset"))
        })
        .await
        .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(matches!(&err, Error::Message(m) if m == "connection reset"));
    }

    // conformance: Retries.test_gives_up_after_five_attempts
    #[tokio::test]
    async fn gives_up_after_max_retries_with_the_last_http_error() {
        let attempts = AtomicU32::new(0);
        let mut options = opts(4);
        options.error_label = "anthropic";
        let err = run(&Ctx::background(), options, || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Ok(status(503, RetryAfter::after(Duration::ZERO)))
        })
        .await
        .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 5);
        assert_eq!(
            err.to_string(),
            "anthropic 503 overloaded_error: Overloaded"
        );
        assert!(matches!(err, Error::Http(e) if e.status == 503));
    }

    #[tokio::test]
    async fn retryable_statuses() {
        for (code, want) in [
            (200, false),
            (400, false),
            (408, false),
            (429, true),
            (499, false),
            (500, true),
            (502, true),
            (529, true),
        ] {
            assert_eq!(default_retryable_status(code), want, "{code}");
        }
        // A client error is handed back for the adapter to report.
        let attempts = AtomicU32::new(0);
        let result = run(&Ctx::background(), opts(3), || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Ok(status(400, RetryAfter::absent()))
        })
        .await
        .unwrap();
        assert_eq!((result.status, attempts.load(Ordering::SeqCst)), (400, 1));
        // A custom predicate replaces the default.
        let attempts = AtomicU32::new(0);
        let mut options = opts(1);
        options.retryable = Some(|s| s == 408);
        let result = run(&Ctx::background(), options, || async {
            let n = attempts.fetch_add(1, Ordering::SeqCst);
            Ok(status(if n == 0 { 408 } else { 503 }, RetryAfter::absent()))
        })
        .await
        .unwrap();
        assert_eq!((result.status, attempts.load(Ordering::SeqCst)), (503, 2));
    }

    // conformance: Backoff.test_exponential_backoff_without_retry_after
    #[tokio::test]
    async fn backs_off_exponentially_without_a_hint() {
        let stamps = std::sync::Mutex::new(Vec::new());
        let options = Options::new("p", 4, Duration::from_millis(40));
        run(&Ctx::background(), options, || async {
            let mut stamps = stamps.lock().unwrap();
            stamps.push(Instant::now());
            Ok(status(
                if stamps.len() < 3 { 503 } else { 200 },
                RetryAfter::absent(),
            ))
        })
        .await
        .unwrap();
        let stamps = stamps.lock().unwrap();
        let (first, second) = (stamps[1] - stamps[0], stamps[2] - stamps[1]);
        assert!(first >= Duration::from_millis(40), "{first:?}");
        assert!(second >= Duration::from_millis(80), "{second:?}");
    }

    // conformance: Backoff.test_retry_after_zero_skips_the_backoff and
    // test_anthropic_retry_after_in_the_error_body / test_body_retry_after_is_anthropic_only
    #[tokio::test]
    async fn header_hint_wins_then_body_hint_then_backoff() {
        async fn elapsed(options: Options<'_>, hint: RetryAfter) -> Duration {
            let attempts = AtomicU32::new(0);
            let start = Instant::now();
            run(&Ctx::background(), options, || async {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                Ok(status(if n == 0 { 429 } else { 200 }, hint))
            })
            .await
            .unwrap();
            start.elapsed()
        }
        // Generous margins: the bounds must hold on a loaded machine.
        let base = Duration::from_millis(1200);
        let fast = Duration::from_millis(900);
        let slow = Options::new("p", 2, base);
        // Header says "now".
        assert!(elapsed(slow, RetryAfter::after(Duration::ZERO)).await < fast);
        // No header, no body parser: plain backoff.
        assert!(elapsed(slow, RetryAfter::absent()).await >= base);
        // No header, body parser says "now".
        let mut with_body = slow;
        with_body.retry_after_body = Some(|_| RetryAfter::after(Duration::ZERO));
        assert!(elapsed(with_body, RetryAfter::absent()).await < fast);
        // The header beats the body parser.
        with_body.retry_after_body = Some(|_| RetryAfter::after(Duration::from_secs(30)));
        assert!(elapsed(with_body, RetryAfter::after(Duration::ZERO)).await < fast);
    }

    // conformance: Backoff.test_run_timeout_interrupts_the_backoff
    #[tokio::test]
    async fn deadline_interrupts_the_backoff() {
        let ctx = Ctx::background().with_timeout(Duration::from_millis(50));
        let attempts = AtomicU32::new(0);
        let start = Instant::now();
        let err = run(&ctx, opts(4), || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Ok(status(429, RetryAfter::after(Duration::from_secs(20))))
        })
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "context deadline exceeded");
        assert!(matches!(err, Error::Context(CtxError::DeadlineExceeded)));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    // conformance: Backoff.test_run_timeout_interrupts_a_slow_response
    #[tokio::test]
    async fn deadline_and_cancellation_interrupt_a_running_attempt() {
        let ctx = Ctx::background().with_timeout(Duration::from_millis(30));
        let err = run(&ctx, opts(4), || async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(status(200, RetryAfter::absent()))
        })
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "context deadline exceeded");

        let ctx = Ctx::background().with_cancel();
        let canceller = ctx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            canceller.cancel();
        });
        let err = run(&ctx, opts(4), || {
            std::future::pending::<Result<AttemptResult, _>>()
        })
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "context canceled");
    }

    // An attempt that fails because the context ended reports the context,
    // not whatever the transport said, and is not retried.
    #[tokio::test]
    async fn an_error_after_the_context_ended_reports_the_context() {
        let ctx = Ctx::background().with_cancel();
        let attempts = AtomicU32::new(0);
        let err = run(&ctx, opts(4), || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            ctx.cancel();
            Err::<AttemptResult, _>(AttemptError::transient("connection reset"))
        })
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "context canceled");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn context_keeps_the_error_kind() {
        let err = AttemptError::idle_timeout(Duration::from_secs(180)).context("read stream");
        assert_eq!(
            err,
            AttemptError::Timeout("read stream: no data received from provider for 3m0s".into())
        );
        assert!(!err.is_retryable());
        assert!(AttemptError::transient("x").context("y").is_retryable());
        assert!(!AttemptError::permanent("x").context("y").is_retryable());
    }
}
