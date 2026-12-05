//! Retry, backoff and transport deadlines shared by every provider adapter.
//! Port of `internal/llm/retry`.

mod attempt;
mod backoff;
mod transport;

pub use attempt::{
    default_retryable_status, run, sleep, AttemptError, AttemptResult, Options, RetryAfterBodyFn,
    DEFAULT_BASE_DELAY,
};
pub use backoff::{
    backoff_delay_with_jitter, delay, delay_with_jitter, go_duration, parse_retry_after_header,
    JitterFn, RetryAfter, MAX_DELAY,
};
pub use transport::{
    new_http_client, post_buffered, read_all_idle, read_chunk_idle, retry_after_from, send,
    CONNECT_TIMEOUT, IDLE_TIMEOUT, RESPONSE_HEADER_TIMEOUT,
};
