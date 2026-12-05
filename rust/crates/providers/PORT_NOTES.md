# neo-providers: port notes

Port of `internal/llm/{retry,anthropic,openai,chatcompletions,openrouter,google}`.
Nothing outside `rust/crates/providers` was edited; `crates/base` and
`crates/llm` are used as they are.

## Public API

Every client implements `neo_llm::Provider` (`name()`, `complete(&ctx, req)`).
Every client has public `endpoint: String`, `http: reqwest::Client`,
`max_retries: u32` (default 4) and `base_delay: Duration` (default 500ms).
Constructors return `Result` because building the HTTP client can fail
(`create HTTP client: ...`); `from_env()` returns the exact missing-key error
from `neo_llm::api_key_from_env`.

```rust
// neo_providers::anthropic            Provider::name() == "anthropic"
pub const DEFAULT_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
pub const DEFAULT_VERSION: &str = "2023-06-01";
pub const DEFAULT_MAX_TOKENS: u32 = 16384;
pub struct Client { pub api_key: String, pub endpoint: String, pub version: String,
                    pub http: reqwest::Client, pub max_retries: u32, pub base_delay: Duration }
impl Client { pub fn new(api_key: impl Into<String>) -> Result<Self, neo_llm::Error>;
              pub fn from_env() -> Result<Self, neo_llm::Error>; }   // ANTHROPIC_API_KEY

// neo_providers::openai               "openai" / "openai-codex"
pub const DEFAULT_ENDPOINT: &str = "https://api.openai.com/v1/responses";
pub const DEFAULT_MODEL: &str = "gpt-6.1-sol";
pub const CODEX_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const DEFAULT_CODEX_MODEL: &str = "gpt-6.1-sol";
pub struct Client { pub api_key: String, pub endpoint: String, pub http: reqwest::Client,
                    pub max_retries: u32, pub base_delay: Duration }
impl Client { pub fn new(api_key: impl Into<String>) -> Result<Self, neo_llm::Error>;
              pub fn from_env() -> Result<Self, neo_llm::Error>; }   // OPENAI_API_KEY
pub struct Credential { pub access_token: String, pub account_id: String }
pub struct CredentialError { pub message: String, pub permanent: bool }   // Display = message
pub trait CredentialSource: Send + Sync {
    fn token<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Credential, CredentialError>>;
}
pub struct CodexClient { pub source: Arc<dyn CredentialSource>, pub endpoint: String,
                         pub http: reqwest::Client, pub max_retries: u32, pub base_delay: Duration }
impl CodexClient { pub fn new(source: Arc<dyn CredentialSource>) -> Result<Self, neo_llm::Error>; }

// neo_providers::chatcompletions      name() == provider_name
pub struct Client { pub provider_name: String, pub api_key: String, pub endpoint: String,
                    pub default_model: String, pub http: reqwest::Client,
                    pub max_retries: u32, pub base_delay: Duration }
pub fn build_request(req: &neo_llm::Request, model: &str) -> Request;
pub fn to_llm_response(out: Response) -> Result<neo_llm::Response, neo_llm::Error>;
// plus the wire types Request, Message, MessageContent, ContentPart, ImageUrl, ToolCall,
// FunctionCall, Tool, FunctionSpec, Response (with Response::decode), Choice,
// ResponseMessage, ResponseError, Usage

// neo_providers::openrouter           "openrouter"
pub const DEFAULT_ENDPOINT: &str = "https://openrouter.ai/api/v1/chat/completions";
pub const DEFAULT_MODEL: &str = "anthropic/claude-sonnet-5";
pub const MODELS_ENDPOINT: &str = "https://openrouter.ai/api/v1/models";
pub fn new(api_key: impl Into<String>) -> Result<chatcompletions::Client, neo_llm::Error>;
pub fn from_env() -> Result<chatcompletions::Client, neo_llm::Error>;   // OPENROUTER_API_KEY
pub struct Model { pub id: String, pub name: String, pub description: String }
pub async fn models(ctx: &Ctx, http: Option<&reqwest::Client>) -> Result<Vec<Model>, neo_llm::Error>;
pub async fn models_from(ctx: &Ctx, http: Option<&reqwest::Client>, endpoint: &str)
    -> Result<Vec<Model>, neo_llm::Error>;

// neo_providers::google               "google"
pub const DEFAULT_ENDPOINT: &str = "https://generativelanguage.googleapis.com/v1beta/models";
pub const DEFAULT_MODEL: &str = "gemini-3.5-flash";
pub struct Client { pub api_key: String, pub endpoint: String, pub http: reqwest::Client,
                    pub max_retries: u32, pub base_delay: Duration }
impl Client { pub fn new(api_key: impl Into<String>) -> Result<Self, neo_llm::Error>;
              pub fn from_env() -> Result<Self, neo_llm::Error>; }   // GOOGLE_API_KEY

// neo_providers::retry
pub const MAX_DELAY: Duration;               // 30s
pub const DEFAULT_BASE_DELAY: Duration;      // 500ms
pub const RESPONSE_HEADER_TIMEOUT: Duration; // 10 min
pub const IDLE_TIMEOUT: Duration;            // 3 min
pub const CONNECT_TIMEOUT: Duration;         // 30s
pub fn new_http_client() -> Result<reqwest::Client, neo_llm::Error>;
pub struct RetryAfter { pub delay: Duration, pub present: bool }   // ::absent(), ::after(d)
pub struct AttemptResult<T = ()> { pub body: Vec<u8>, pub status: u16,
                                   pub retry_after: RetryAfter, pub value: T }
pub enum AttemptError { Transient(String), Timeout(String), Permanent(String) }
pub struct Options<'a> { pub provider: &'a str, pub max_retries: u32, pub base_delay: Duration,
                         pub retryable: Option<fn(u16) -> bool>,
                         pub retry_after_body: Option<fn(&[u8]) -> RetryAfter>,
                         pub error_label: &'a str }                // Options::new(provider, retries, delay)
pub async fn run<T, F, Fut>(ctx: &Ctx, opts: Options<'_>, attempt: F)
    -> Result<AttemptResult<T>, neo_llm::Error>                    // Go's retry.Do
    where F: FnMut() -> Fut, Fut: Future<Output = Result<AttemptResult<T>, AttemptError>>;
pub async fn sleep(ctx: &Ctx, d: Duration) -> Result<(), CtxError>;
pub fn default_retryable_status(status: u16) -> bool;
pub fn delay / delay_with_jitter / backoff_delay_with_jitter / parse_retry_after_header(value, now: SystemTime)
pub fn go_duration(d: Duration) -> String;                         // "500ms", "3m0s"
pub async fn send(req: reqwest::RequestBuilder) -> Result<reqwest::Response, AttemptError>;
pub fn retry_after_from(resp: &reqwest::Response) -> RetryAfter;
pub async fn read_chunk_idle(resp: &mut reqwest::Response, idle: Duration) -> Result<Option<Vec<u8>>, AttemptError>;
pub async fn read_all_idle(resp: &mut reqwest::Response, idle: Duration) -> Result<Vec<u8>, AttemptError>;
pub async fn post_buffered(client, url, headers: &[(&str, &str)], body: &[u8],
                           read_error_prefix: Option<&str>) -> Result<AttemptResult, AttemptError>;
```

How errors come back from `complete`:

- context ended (deadline or cancel, during a request, a body read or a backoff
  sleep): `neo_llm::Error::Context(..)`, Display exactly `context deadline exceeded`
  / `context canceled`;
- HTTP error status (immediately for non-retryable ones, after the budget for
  retryable ones): `neo_llm::Error::Http(HttpError)`;
- everything else (decode errors, stream errors, credential errors, transport
  errors after the budget): `neo_llm::Error::Message(String)`.

A `CredentialSource` adapter in the CLI crate should return
`CredentialError { permanent: true, .. }` where Go wraps with `retry.Permanent`
(missing or rejected login) and `permanent: false` for a transient refresh
failure.

## Dependencies

No crate was added to the workspace. The crate uses `neo-base`, `neo-llm`,
`tokio`, `reqwest`, `serde`, `serde_json` and `thiserror`, all through
`{ workspace = true }`. The only extra is the tokio `net` feature, as a
dev-dependency, for the 127.0.0.1 test server.

Things deliberately written by hand instead of pulling a crate: HTTP-date
parsing (`httpdate`), jitter randomness (`rand`/`fastrand`; it uses the standard
library's randomly seeded hasher), URL path escaping (`percent-encoding`), SSE
line splitting.

Proxy and trust roots: `retry::new_http_client()` keeps reqwest's defaults, so
`HTTPS_PROXY`/`https_proxy`/`NO_PROXY` are read (reqwest 0.12.28
`async_impl/client.rs`: `if config.auto_sys_proxy { proxies.push(Proxy::system()) }`),
and the `rustls-tls-native-roots` feature loads roots through
`rustls-native-certs`, which honours `SSL_CERT_FILE`. This was also checked end
to end: a throwaway binary using these clients was run against
`conformance/fakeprovider.py` with only `HTTPS_PROXY` and `SSL_CERT_FILE` set, for
all five providers (retries, tool round trips, `--timeout`-style deadlines,
truncated and malformed streams). That binary is not part of the repository.

## Go tests ported

All 92 Go tests have a Rust counterpart, marked `// Go: TestName` in the source.
The crate has 159 tests in total; the rest cover the assertions in
`conformance/test_providers.py` and `test_retry.py` (marked `// conformance:`)
and edge cases found while porting.

| Go package | Go tests | Rust tests in the module | Notes |
| --- | --- | --- | --- |
| `retry` | 13 | 31 | 3 adapted, see below |
| `anthropic` | 21 (17 client + 4 stream) | 42 | table-driven subtests kept as loops |
| `openai` | 29 (21 client + 8 codex) | 38 (+1 in `jsonx` for `TestSystemText_FlattensBlocks`) | 1 adapted |
| `chatcompletions` | 7 | 12 | |
| `openrouter` | 4 | 5 | |
| `google` | 18 | 26 | |

None skipped. Adapted:

- `TestIdleBodyCancelsStalledReads`, `TestIdleBodyClosePreventsLateCancel`: Go
  wraps an `io.ReadCloser` and cancels a context; here the idle guard is a
  per-chunk timeout on the response body, so the tests drive a real response
  that sends three bytes and then stalls, and one that completes.
- `TestNewHTTPClientHasNoTotalTimeout`: reqwest does not expose a client's
  settings, so the test checks the constants and that the client builds; the
  absence of a total timeout is by construction (`.timeout()` is never called).
- `TestToInput_SkipsForeignAndMalformedRawItems`: Go feeds a truncated JSON
  document as `Raw`. `ContentBlock::raw` is a `serde_json::RawValue`, which can
  only hold valid JSON, so the truncated case is replaced by a string and an
  array (the closest invalid shapes); all other cases are the same.
- The three `...ReturnsRetryAfterHeader` tests and the OpenRouter `Models` tests
  use an endpoint argument (`models_from`) where Go mutates a package variable.

## Judgement calls

1. **Attempt errors are classified when they are created.** Go inspects errors
   after the fact (`retry.Permanent`, `net.Error.Timeout()`); here an attempt
   returns `AttemptError::{Transient, Timeout, Permanent}`. Only `Transient` is
   retried.
2. **Context handling.** `retry::run` runs each attempt under `ctx.run(..)`;
   when the context ends the attempt future is dropped (which aborts the
   request) and the error is `Error::Context`. This replaces Go's per-attempt
   `context.WithCancel` plumbing.
3. **Idle guard** is `tokio::time::timeout(IDLE_TIMEOUT, response.chunk())` per
   chunk. **Response-header timeout** is a 10-minute timeout around
   `request.send()`; unlike Go's it also covers connecting and writing the
   request. **Connect timeout** is 30s (Go: 30s dial plus 10s TLS handshake).
   All three are timeouts and therefore not retried, as in Go.
4. **Stream events and wire items are enums** (`StreamEvent`/`Delta`,
   `InputItem`, `OutputItem`/`OutputPart`, `CodexEvent`), decoded through a flat
   struct first so that a field of the wrong type fails the decode whatever the
   event type, exactly as Go's union structs do.
5. **JSON null tolerance.** Go leaves a field untouched on `null`; serde
   rejects `null` for `String`/integers. Every wire struct uses
   `neo_llm::null_as_default`, and nulls are stripped from an Anthropic
   `content_block` before it is decoded into the frozen `ContentBlock`.
6. **Tool-argument numbers are normalised** when decoded from a provider
   (`jsonx::normalize_numbers`): integral floats become integers (`5.0` -> `5`),
   integers beyond 2^53 are rounded through `f64`, as a Go `float64` round trip
   does. Verified against the Go binary.
7. **`arguments` strings are written with Go's spelling.** In the OpenAI
   Responses and Chat Completions APIs the tool arguments travel as JSON inside
   a string, so their spelling is part of the value the server receives. The
   Go binary sends `{"command":"echo <hi> & 1"}` for
   `echo <hi> & 1` and `0.000001`/`100000000000000000000` where serde would
   write `1e-6`/`1e20`. `jsonx::marshal_tool_arguments` reproduces both
   (HTML escapes and Go float format) instead of using
   `neo_llm::marshal_tool_input`.
8. **`User-Agent: neo/<version>`** is sent (Go sends `Go-http-client/1.1`); some
   provider front ends reject requests with no user agent.
9. Transport error text follows Go's shape, `Post "<url>": <cause>`, with
   reqwest/hyper's cause text. The conformance suite does not assert on it.
10. `chatcompletions::Client.http` is a `reqwest::Client`, not optional (Go
    falls back to a new client when `HTTP` is nil).
11. Debug logging is at the same points as Go, with the same message and field
    names. Chat Completions has no adapter-level log calls in Go, so it has none
    here either (the retry loop still logs).

## Known differences from Go

- **Byte-level JSON spelling in request bodies.** Go escapes `<`, `>`, `&`,
  U+2028, U+2029 as `\u00xx` and compacts replayed raw items; serde writes the
  characters as they are and replays raw items (OpenAI reasoning items, Gemini
  parts) byte for byte, including original whitespace. Floats inside *object*
  tool arguments (Anthropic `input`, Gemini `args`) use serde's format (`1e-6`)
  where Go writes `0.000001`. All of these parse to identical JSON; key order
  matches Go's struct order, and bodies are byte-identical across retries.
- Integral floats at or above 2^64 in tool arguments stay floats (`1e+21`
  prints the same as Go; values in [2^64, 1e21) print as `1.8446744073709552e19`
  where Go prints the digits). Same number, different spelling.
- Request headers: `accept: */*` is added by reqwest where Go sends none (the
  two SSE clients send `text/event-stream` as in Go); no `Accept-Encoding: gzip`
  (reqwest's gzip feature is off in the workspace); `User-Agent` differs.
- reqwest also honours `ALL_PROXY`, and does not exempt loopback addresses from
  `HTTP_PROXY` the way Go does. Irrelevant for the fixed https endpoints.
- Decoder strictness: serde rejects invalid UTF-8 and duplicate keys in a
  response body and matches keys case-sensitively; Go replaces invalid UTF-8,
  takes the last duplicate and matches case-insensitively. Error bodies are
  rendered with lossy UTF-8.
- Decoder messages embedded in neo's errors (`decode: <...> (body: ...)`,
  `decode stream event: <...> (data: ...)`, `decode tool input for X: <...>`)
  are serde's, as allowed; prefixes and suffixes are exact.
- Token counts are `u64`; a negative count from a provider reads as 0.
- `openrouter::models`: the status text is the canonical reason phrase
  (`500 Internal Server Error`), not the server's own status line; the timeout
  message differs from Go's `Client.Timeout exceeded` wording.
- A JSON-`null` `raw` on a block and the `"parts":[null]` corner decode to
  "nothing" rather than Go's literal `null` raw message.
- `go %q` in the two Gemini image errors is rendered with Rust's `{:?}`; the
  same for ordinary media types, different for control characters.

## Suspected Go bugs (behaviour kept)

1. **A stream cut in the middle of an SSE line is a permanent error.**
   `bufio.Scanner` hands the unterminated tail to the loop before reporting the
   read error, so `data: {"type":"content_bl` fails with
   `decode stream event: ... (data: {"type":"content_bl)` and is *not* retried,
   while a stream cut between events is retried. Confirmed against the Go
   binary; reproduced and pinned by
   `anthropic::tests::a_line_cut_mid_event_is_a_decode_error_like_go`.
2. **Request-construction errors are retried.** An invalid URL or header value
   fails every attempt identically but is treated as a transient transport
   error and spends the whole retry budget with backoff.
3. **`"system": ""` is sent to Anthropic when a request has no system prompt at
   all** (`omitempty` on an `any` holding an empty string does not omit).
   Likewise Chat Completions sends `"content": ""` on an assistant message that
   only calls tools (confirmed on the wire). Not reachable for `system` from the
   CLI today, which always sends a prompt.
4. A Gemini part carrying both text and a function call, with a thought
   signature, is replayed twice (once for the text block, once for the tool
   block), because both blocks keep the same raw part.
5. A mid-stream Anthropic `error` event is retried with plain backoff and no
   retry hint (already listed in `PORT_STATUS.md`).
6. `function_call` items are sent without `call_id`/`name` when those are empty
   (`omitempty`), which the API would reject; only reachable with a malformed
   transcript.

## Notes on the frozen crates

- `neo_llm::marshal_tool_input` does not reproduce Go's HTML escaping or float
  format (see judgement call 7). Worked around here for the two places where it
  is visible; other callers that put its output inside a JSON string would
  differ from Go for arguments containing `<`, `>`, `&` or non-integral floats.
- `neo_llm::ContentBlock` rejects JSON `null` for its string fields, where Go
  ignores it. Worked around for Anthropic stream blocks; a hand-edited session
  file with nulls would fail to load in the Rust port.
- `neo_base::logx` has no cheap "is logging enabled" check, so payload digests
  are computed for every request even when logging is off (Go does the same).
