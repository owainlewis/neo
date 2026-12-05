//! Anthropic Messages API adapter. Port of `internal/llm/anthropic`.
//!
//! Requests always stream. Streaming is the transport, not a UI feature:
//! nothing is emitted as it arrives. It keeps a long generation from being one
//! long silent request, and the Messages API requires it above a `max_tokens`
//! threshold.

mod stream;

use std::time::Duration;

use neo_base::{logx, BoxFuture, Ctx};
use neo_llm::{
    api_key_from_env, BlockKind, ContentBlock, Error, HttpError, ImageSource, Input, Message,
    Provider, Request, Response, Role, ToolSpec,
};
use serde::Serialize;
use serde_json::{json, Value};

use crate::jsonx::lossy;
use crate::retry::{self, AttemptError, AttemptResult, RetryAfter};

pub const DEFAULT_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
pub const DEFAULT_VERSION: &str = "2023-06-01";
const API_KEY_URL: &str = "https://console.anthropic.com/settings/keys";
const NAME: &str = "anthropic";

/// Caps output for a single completion. Responses stream and the transport has
/// no total deadline, so this is a cost and runaway guard rather than a
/// timeout budget.
pub const DEFAULT_MAX_TOKENS: u32 = 16384;

#[derive(Debug, Clone)]
pub struct Client {
    pub api_key: String,
    pub endpoint: String,
    pub version: String,
    pub http: reqwest::Client,
    /// Retries after the first attempt (default 4).
    pub max_retries: u32,
    /// First backoff step (default 500ms).
    pub base_delay: Duration,
}

impl Client {
    /// A client for the public API with the given key.
    pub fn new(api_key: impl Into<String>) -> Result<Self, Error> {
        Ok(Client {
            api_key: api_key.into(),
            endpoint: DEFAULT_ENDPOINT.to_string(),
            version: DEFAULT_VERSION.to_string(),
            http: retry::new_http_client()?,
            max_retries: 4,
            base_delay: Duration::from_millis(500),
        })
    }

    /// A client keyed from `ANTHROPIC_API_KEY`, or the error that explains how
    /// to set one.
    pub fn from_env() -> Result<Self, Error> {
        Client::new(api_key_from_env("ANTHROPIC_API_KEY", API_KEY_URL)?)
    }

    async fn complete_request(&self, ctx: &Ctx, mut req: Request) -> Result<Response, Error> {
        if req.max_tokens == 0 {
            req.max_tokens = DEFAULT_MAX_TOKENS;
        }
        let body = serde_json::to_vec(&ApiRequest {
            model: &req.model,
            system: system_payload(&req),
            messages: wire_messages(&req.messages, cache_requested(&req)),
            tools: &req.tools,
            max_tokens: req.max_tokens,
            stream: true,
        })
        .map_err(|e| Error::Message(e.to_string()))?;
        logx::debug(
            "provider request",
            &[
                ("provider", json!(NAME)),
                ("model", json!(req.model)),
                ("messages", json!(req.messages.len())),
                ("tools", json!(req.tools.len())),
                ("payload", logx::payload_value(&lossy(&body))),
            ],
        );

        let mut options = retry::Options::new(NAME, self.max_retries, self.base_delay);
        options.retry_after_body = Some(parse_retry_after_body);
        let result = retry::run(ctx, options, || self.attempt(&body)).await?;
        if result.status >= 400 {
            logx::debug(
                "provider client error",
                &[
                    ("provider", json!(NAME)),
                    ("status", json!(result.status)),
                    ("body", logx::payload_value(&lossy(&result.body))),
                ],
            );
            return Err(Error::Http(HttpError::new(
                NAME,
                result.status,
                &result.body,
            )));
        }
        let response = result.value.ok_or_else(stream::incomplete)?;
        logx::debug(
            "provider response",
            &[
                ("provider", json!(NAME)),
                ("status", json!(result.status)),
                ("items", json!(response.content.len())),
                ("stop_reason", json!(response.stop_reason)),
                (
                    "usage",
                    serde_json::to_value(response.usage).unwrap_or(Value::Null),
                ),
            ],
        );
        Ok(response)
    }

    /// One POST. An error status is returned with its buffered body for the
    /// retry loop to judge; a success is consumed as an event stream.
    async fn attempt(&self, body: &[u8]) -> Result<AttemptResult<Option<Response>>, AttemptError> {
        let mut response = self.send(body).await?;
        let status = response.status().as_u16();
        let retry_after = retry::retry_after_from(&response);
        if status >= 400 {
            let body = retry::read_all_idle(&mut response, retry::IDLE_TIMEOUT).await?;
            return Ok(AttemptResult {
                body,
                status,
                retry_after,
                value: None,
            });
        }
        let parsed = stream::read_stream(&mut response, retry::IDLE_TIMEOUT).await?;
        Ok(AttemptResult {
            body: Vec::new(),
            status,
            retry_after,
            value: Some(parsed),
        })
    }

    /// Issue one POST and return the live response with its body unread.
    async fn send(&self, body: &[u8]) -> Result<reqwest::Response, AttemptError> {
        retry::send(
            self.http
                .post(&self.endpoint)
                .header("Content-Type", "application/json")
                .header("Accept", "text/event-stream")
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", &self.version)
                .body(body.to_vec()),
        )
        .await
    }
}

impl Provider for Client {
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

#[derive(Serialize)]
struct ApiRequest<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "SystemPayload::is_absent")]
    system: SystemPayload<'a>,
    messages: Vec<WireMessage<'a>>,
    #[serde(skip_serializing_if = "no_tools")]
    tools: &'a [ToolSpec],
    max_tokens: u32,
    stream: bool,
}

/// The `system` field: a plain string, or content blocks that can carry cache
/// breakpoints.
#[derive(Debug, PartialEq, Serialize)]
#[serde(untagged)]
enum SystemPayload<'a> {
    Text(&'a str),
    Blocks(Vec<SystemBlock<'a>>),
    Absent,
}

impl SystemPayload<'_> {
    fn is_absent(&self) -> bool {
        matches!(self, SystemPayload::Absent)
    }
}

/// An Anthropic system content block. `cache_control` marks a prompt-cache
/// breakpoint: this block and everything before it are cached.
#[derive(Debug, PartialEq, Serialize)]
struct SystemBlock<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
}

const EPHEMERAL: CacheControl = CacheControl { kind: "ephemeral" };

#[derive(Debug, Serialize)]
struct WireMessage<'a> {
    role: Role,
    content: Vec<WireBlock<'a>>,
}

/// A content block as the Messages API takes it: the neutral block without
/// its `raw` replay data, with `input` always present on a `tool_use`, plus an
/// optional cache breakpoint the neutral block has no reason to know about.
#[derive(Debug, Serialize)]
struct WireBlock<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(skip_serializing_if = "is_empty")]
    text: &'a str,
    #[serde(skip_serializing_if = "is_empty")]
    id: &'a str,
    #[serde(skip_serializing_if = "is_empty")]
    name: &'a str,
    #[serde(skip_serializing_if = "is_empty")]
    tool_use_id: &'a str,
    #[serde(skip_serializing_if = "is_empty")]
    content: &'a str,
    #[serde(skip_serializing_if = "is_false")]
    is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'a ImageSource>,
    /// The Messages API requires `input` on every `tool_use`, so a
    /// zero-argument call must still send `{}` or the replay is rejected.
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<Input>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_empty(s: &&str) -> bool {
    s.is_empty()
}

fn no_tools(tools: &&[ToolSpec]) -> bool {
    tools.is_empty()
}

fn new_wire_block(block: &ContentBlock) -> WireBlock<'_> {
    WireBlock {
        kind: &block.kind,
        text: &block.text,
        id: &block.id,
        name: &block.name,
        tool_use_id: &block.tool_use_id,
        content: &block.content,
        is_error: block.is_error,
        source: block.source.as_ref(),
        input: (block.kind() == BlockKind::ToolUse).then(|| block.input_or_empty()),
        cache_control: None,
    }
}

/// Render the system prompt for the API. With system blocks it is a
/// content-block array with a breakpoint on each block flagged for caching;
/// otherwise it is the plain `system` string.
fn system_payload(req: &Request) -> SystemPayload<'_> {
    if req.system_blocks.is_empty() {
        return SystemPayload::Text(&req.system);
    }
    let blocks: Vec<SystemBlock<'_>> = req
        .system_blocks
        .iter()
        .filter(|block| !block.text.is_empty())
        .map(|block| SystemBlock {
            kind: "text",
            text: &block.text,
            cache_control: block.cache.then_some(EPHEMERAL),
        })
        .collect();
    if blocks.is_empty() {
        SystemPayload::Absent
    } else {
        SystemPayload::Blocks(blocks)
    }
}

/// Strip content blocks the Messages API does not accept, drop
/// provider-specific replay data from the ones it does, and place the
/// conversation cache breakpoint. Messages left with no content are dropped.
///
/// The breakpoint goes on the very last block, so the cached prefix is tools +
/// system + the whole conversation. Next turn the server matches that prefix
/// and only the new messages are written. One rolling breakpoint is enough: a
/// cache entry outlives the request that created it, so the earlier entry is
/// still matched after the breakpoint has moved on.
fn wire_messages(messages: &[Message], cache: bool) -> Vec<WireMessage<'_>> {
    let mut out: Vec<WireMessage<'_>> = Vec::with_capacity(messages.len());
    for message in messages {
        let blocks: Vec<WireBlock<'_>> = message
            .content
            .iter()
            .filter(|block| match block.kind() {
                BlockKind::Text | BlockKind::ToolUse | BlockKind::ToolResult | BlockKind::Image => {
                    true
                }
                BlockKind::Raw | BlockKind::Other => false,
            })
            .map(new_wire_block)
            .collect();
        if blocks.is_empty() {
            continue;
        }
        out.push(WireMessage {
            role: message.role,
            content: blocks,
        });
    }
    if cache {
        if let Some(block) = out.last_mut().and_then(|m| m.content.last_mut()) {
            block.cache_control = Some(EPHEMERAL);
        }
    }
    out
}

/// Whether the caller asked for prompt caching. Derived from the system blocks
/// rather than carried as its own request field: the same feature flag governs
/// both, so one signal keeps the two breakpoints from drifting apart.
fn cache_requested(req: &Request) -> bool {
    req.system_blocks.iter().any(|block| block.cache)
}

/// A retry hint in an error body: `{"retry_after": 2}` or `{"retry_after": "2"}`.
fn parse_retry_after_body(body: &[u8]) -> RetryAfter {
    let Ok(Value::Object(probe)) = serde_json::from_slice::<Value>(body) else {
        return RetryAfter::absent();
    };
    match probe.get("retry_after") {
        Some(Value::Number(seconds)) => match seconds.as_f64() {
            Some(seconds) if seconds >= 0.0 => Duration::try_from_secs_f64(seconds)
                .map(RetryAfter::after)
                .unwrap_or_else(|_| RetryAfter::after(retry::MAX_DELAY)),
            _ => RetryAfter::absent(),
        },
        Some(Value::String(text)) => match text.parse::<i64>() {
            Ok(seconds) if seconds >= 0 => {
                RetryAfter::after(Duration::from_secs(seconds.unsigned_abs()))
            }
            _ => RetryAfter::absent(),
        },
        _ => RetryAfter::absent(),
    }
}

#[cfg(test)]
mod tests;
