//! The ChatGPT/Codex subscription backend. Port of `codex.go`.
//!
//! It speaks the same Responses shape as the public API but at a different
//! host, requires OAuth bearer auth plus a `chatgpt-account-id` header, and
//! streams results over SSE.

use std::sync::Arc;
use std::time::Duration;

use neo_base::{logx, BoxFuture, Ctx};
use neo_llm::{null_as_default, Error, HttpError, Provider, Request, Response};
use serde::{Deserialize, Deserializer};
use serde_json::json;
use serde_json::value::RawValue;

use super::responses::{build_api_request, to_response, ApiResponse, OutputItem, ResponseError};
use crate::jsonx::lossy;
use crate::retry::{self, AttemptError, AttemptResult};

pub const CODEX_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";

/// The model used for subscription requests when the config omits one.
pub const DEFAULT_CODEX_MODEL: &str = "gpt-6.1-sol";

const NAME: &str = "openai-codex";

/// One SSE line may carry a whole response object.
const MAX_STREAM_LINE_BYTES: usize = 8 * 1024 * 1024;

/// A subscription access token and the ChatGPT account it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credential {
    pub access_token: String,
    pub account_id: String,
}

/// Why a credential could not be produced. `message` surfaces as the error
/// text. `permanent` means retrying cannot help (a missing or rejected login);
/// a transient refresh failure is retried like a transport error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct CredentialError {
    pub message: String,
    pub permanent: bool,
}

/// Yields a valid subscription credential, refreshing it as needed.
pub trait CredentialSource: Send + Sync {
    fn token<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Credential, CredentialError>>;
}

/// Talks to the ChatGPT/Codex subscription backend using OAuth credentials
/// from a [`CredentialSource`].
#[derive(Clone)]
pub struct CodexClient {
    pub source: Arc<dyn CredentialSource>,
    pub endpoint: String,
    pub http: reqwest::Client,
    /// Retries after the first attempt (default 4).
    pub max_retries: u32,
    /// First backoff step (default 500ms).
    pub base_delay: Duration,
}

impl std::fmt::Debug for CodexClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexClient")
            .field("endpoint", &self.endpoint)
            .field("max_retries", &self.max_retries)
            .field("base_delay", &self.base_delay)
            .finish_non_exhaustive()
    }
}

impl CodexClient {
    /// A subscription client backed by `source`.
    pub fn new(source: Arc<dyn CredentialSource>) -> Result<Self, Error> {
        Ok(CodexClient {
            source,
            endpoint: CODEX_ENDPOINT.to_string(),
            http: retry::new_http_client()?,
            max_retries: 4,
            base_delay: Duration::from_millis(500),
        })
    }

    async fn complete_request(&self, ctx: &Ctx, req: Request) -> Result<Response, Error> {
        let model = if req.model.is_empty() {
            DEFAULT_CODEX_MODEL
        } else {
            req.model.as_str()
        };
        let body = serde_json::to_vec(&build_api_request(&req, model, true, "auto", true))
            .map_err(|e| Error::Message(e.to_string()))?;
        logx::debug(
            "provider request",
            &[
                ("provider", json!(NAME)),
                ("model", json!(model)),
                ("messages", json!(req.messages.len())),
                ("tools", json!(req.tools.len())),
                ("payload", logx::payload_value(&lossy(&body))),
            ],
        );

        let options = retry::Options::new(NAME, self.max_retries, self.base_delay);
        let result = retry::run(ctx, options, || self.do_request(ctx, &body)).await?;
        let (raw, status) = (result.body, result.status);
        if status >= 400 {
            logx::debug(
                "provider client error",
                &[
                    ("provider", json!(NAME)),
                    ("status", json!(status)),
                    ("body", logx::payload_value(&lossy(&raw))),
                ],
            );
            return Err(Error::Http(HttpError::new(NAME, status, &raw)));
        }

        logx::debug(
            "provider response",
            &[
                ("provider", json!(NAME)),
                ("status", json!(status)),
                ("response", logx::payload_value(&lossy(&raw))),
            ],
        );
        parse_codex_stream(&raw)
    }

    /// Fetch a fresh token (refreshing if needed), issue one POST, and return
    /// the buffered body, status, and any `Retry-After` hint. The SSE body is
    /// small enough to buffer fully: neo presents blocking results, so there
    /// is no need to consume deltas incrementally.
    pub(super) async fn do_request(
        &self,
        ctx: &Ctx,
        body: &[u8],
    ) -> Result<AttemptResult, AttemptError> {
        // The source decides whether a failure is permanent: a missing or
        // rejected login is, a transient refresh failure is not.
        let credential = self.source.token(ctx).await.map_err(|err| {
            if err.permanent {
                AttemptError::Permanent(err.message)
            } else {
                AttemptError::Transient(err.message)
            }
        })?;
        let authorization = format!("Bearer {}", credential.access_token);
        retry::post_buffered(
            &self.http,
            &self.endpoint,
            &[
                ("Accept", "text/event-stream"),
                ("Authorization", &authorization),
                ("chatgpt-account-id", &credential.account_id),
                ("originator", "neo"),
                ("OpenAI-Beta", "responses=experimental"),
            ],
            body,
            None,
        )
        .await
    }
}

impl Provider for CodexClient {
    fn name(&self) -> String {
        NAME.to_string()
    }

    fn complete<'a>(
        &'a self,
        ctx: &'a Ctx,
        req: Request,
    ) -> BoxFuture<'a, Result<Response, Error>> {
        Box::pin(self.complete_request(ctx, req))
    }
}

/// The envelope of a Responses streaming event. `response` and `item` are
/// kept as raw JSON (a present `null` included) and decoded per event type.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WireEvent {
    #[serde(rename = "type", deserialize_with = "null_as_default")]
    kind: String,
    #[serde(deserialize_with = "present_raw")]
    response: Option<Box<RawValue>>,
    #[serde(deserialize_with = "present_raw")]
    item: Option<Box<RawValue>>,
    error: Option<ResponseError>,
    #[serde(deserialize_with = "null_as_default")]
    message: String,
}

fn present_raw<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Box<RawValue>>, D::Error> {
    Box::<RawValue>::deserialize(de).map(Some)
}

/// A streaming event, reduced to what the final result needs.
enum CodexEvent {
    /// One fully assembled output item: the authoritative source of content
    /// on the Codex backend.
    OutputItemDone(Option<Box<RawValue>>),
    /// `response.completed` or `response.incomplete`: status and usage.
    Finished {
        kind: String,
        response: Option<Box<RawValue>>,
    },
    /// `response.failed` or `error`.
    Failed {
        error: Option<ResponseError>,
        message: String,
        response: Option<Box<RawValue>>,
    },
    /// Deltas and lifecycle events neo does not need.
    Ignored,
}

impl From<WireEvent> for CodexEvent {
    fn from(wire: WireEvent) -> Self {
        match wire.kind.as_str() {
            "response.output_item.done" => CodexEvent::OutputItemDone(wire.item),
            "response.completed" | "response.incomplete" => CodexEvent::Finished {
                kind: wire.kind,
                response: wire.response,
            },
            "response.failed" | "error" => CodexEvent::Failed {
                error: wire.error,
                message: wire.message,
                response: wire.response,
            },
            _ => CodexEvent::Ignored,
        }
    }
}

fn raw_text(raw: &Option<Box<RawValue>>) -> &str {
    raw.as_ref().map(|r| r.get()).unwrap_or("")
}

/// Extract the final result from a Responses SSE stream.
///
/// The output items are assembled from the per-item
/// `response.output_item.done` events. The terminal `response.completed`
/// event is used for status and usage: the ChatGPT/Codex backend omits the
/// `output` array from it, so it must not be relied on for content. As a
/// fallback, a `response.completed` that does include output (the public API
/// shape) is honoured, and a non-SSE body is parsed directly.
pub(super) fn parse_codex_stream(raw: &[u8]) -> Result<Response, Error> {
    let text = lossy(raw);
    if !text.contains("data:") {
        let out = ApiResponse::decode(&text)
            .map_err(|err| Error::Message(format!("decode: {err} (body: {text})")))?;
        return to_response(out);
    }

    let mut completed: Option<ApiResponse> = None;
    let mut items: Vec<OutputItem> = Vec::new();
    for line in text.split('\n') {
        if line.len() >= MAX_STREAM_LINE_BYTES {
            return Err(Error::msg(
                "read codex stream: bufio.Scanner: token too long",
            ));
        }
        let Some(data) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        // Malformed event lines are ignored.
        let Ok(Some(wire)) = serde_json::from_str::<Option<WireEvent>>(data) else {
            continue;
        };
        match CodexEvent::from(wire) {
            CodexEvent::OutputItemDone(item) => {
                if let Some(Ok(item)) = item.as_deref().map(OutputItem::decode) {
                    items.push(item);
                }
            }
            CodexEvent::Finished { kind, response } => {
                let out = ApiResponse::decode(raw_text(&response))
                    .map_err(|err| Error::Message(format!("decode {kind}: {err}")))?;
                completed = Some(out);
            }
            CodexEvent::Failed {
                error,
                message,
                response,
            } => {
                if let Some(error) = error.filter(|e| !e.message.is_empty()) {
                    return Err(Error::Message(format!("openai-codex: {}", error.message)));
                }
                if !message.is_empty() {
                    return Err(Error::Message(format!("openai-codex: {message}")));
                }
                // response.failed may nest the error inside the response object.
                if let Some(response) = &response {
                    if let Ok(ApiResponse {
                        error: Some(error), ..
                    }) = ApiResponse::decode(response.get())
                    {
                        return Err(Error::Message(format!("openai-codex: {}", error.message)));
                    }
                }
                return Err(Error::msg("openai-codex: request failed"));
            }
            CodexEvent::Ignored => {}
        }
    }
    let Some(mut completed) = completed else {
        return Err(Error::msg(
            "openai-codex: stream ended without a completed response",
        ));
    };
    // The Codex backend leaves `output` empty on response.completed; fill it
    // from the per-item done events. If the server did include output (public
    // API shape), prefer it.
    if completed.output.is_empty() {
        completed.output = items;
    }
    to_response(completed)
}
