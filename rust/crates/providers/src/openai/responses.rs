//! Wire types and translation for OpenAI's Responses API, shared by both
//! transports in this module. Port of `responses.go`.
//!
//! neo's message model is Anthropic-shaped (content blocks of type "text",
//! "tool_use", "tool_result", "image"). Unlike Chat Completions, the Responses
//! API makes tool calls and their outputs top-level input items rather than
//! fields nested inside a message.

use neo_llm::{
    null_as_default, BlockKind, ContentBlock, Error, Message, Request, Response, Role, ToolSpec,
    Usage,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::jsonx::{marshal_tool_arguments, parse_tool_input, system_text};

/// Used when an API-key request carries no model.
pub const DEFAULT_MODEL: &str = "gpt-6.1-sol";

// --- request ----------------------------------------------------------------

/// The Responses API request body. `store` is always false: neo is stateless
/// and replays the full transcript each turn, so there is nothing to persist
/// server-side. `stream` is set per transport.
#[derive(Debug, Serialize)]
pub(super) struct ApiRequest {
    pub(super) model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) instructions: String,
    pub(super) input: Vec<InputItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) tools: Vec<ApiTool>,
    #[serde(skip_serializing_if = "is_unset")]
    pub(super) tool_choice: &'static str,
    #[serde(skip_serializing_if = "is_zero")]
    pub(super) max_output_tokens: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) include: Vec<&'static str>,
    pub(super) store: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub(super) stream: bool,
}

fn is_unset(s: &&'static str) -> bool {
    s.is_empty()
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

pub(super) fn build_api_request(
    req: &Request,
    model: &str,
    stream: bool,
    tool_choice: &'static str,
    require_instructions: bool,
) -> ApiRequest {
    let mut instructions = system_text(req);
    if require_instructions && instructions.is_empty() {
        instructions = "You are a helpful assistant.".to_string();
    }
    ApiRequest {
        model: model.to_string(),
        instructions,
        input: to_input(&req.messages),
        tools: to_api_tools(&req.tools),
        tool_choice,
        max_output_tokens: req.max_tokens,
        include: vec!["reasoning.encrypted_content"],
        store: false,
        stream,
    }
}

/// One entry in the Responses `input` array.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum InputItem {
    Message {
        role: &'static str,
        content: Vec<ContentPart>,
    },
    FunctionCall {
        #[serde(skip_serializing_if = "String::is_empty")]
        call_id: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        name: String,
        /// JSON-encoded arguments, never empty.
        arguments: String,
    },
    /// `output` is always sent: the API requires it on every
    /// function_call_output, so a tool that printed nothing still needs `""`
    /// or the request is rejected (missing_required_parameter).
    FunctionCallOutput {
        #[serde(skip_serializing_if = "String::is_empty")]
        call_id: String,
        output: String,
    },
    /// An opaque provider item (reasoning) written back verbatim, so stateless
    /// conversations can replay items the API requires but neo does not
    /// interpret.
    #[serde(untagged)]
    Raw(Box<RawValue>),
}

/// A piece of a message's content. User messages carry input_text and
/// input_image; assistant messages carry output_text echoed from a prior turn.
#[derive(Debug, PartialEq, Serialize)]
pub(super) struct ContentPart {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    text: String,
    /// input_image: a `data:` URL.
    #[serde(skip_serializing_if = "String::is_empty")]
    image_url: String,
}

impl ContentPart {
    fn text(kind: &'static str, text: &str) -> Self {
        ContentPart {
            kind,
            text: text.to_string(),
            image_url: String::new(),
        }
    }
}

/// A Responses tool. Note the flat shape (name, description and parameters at
/// the top level), unlike Chat Completions which nests them under "function".
#[derive(Debug, Serialize)]
pub(super) struct ApiTool {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    description: String,
    #[serde(skip_serializing_if = "Map::is_empty")]
    parameters: Map<String, Value>,
}

/// Whether a stored raw block is a reasoning item this API will accept back:
/// it needs an id and encrypted content, and a summary that is a list if it is
/// present at all. Raw blocks from other providers fail this and are skipped.
fn replayable_raw_item(raw: &RawValue) -> bool {
    let Ok(Value::Object(item)) = serde_json::from_str::<Value>(raw.get()) else {
        return false;
    };
    // A field of the wrong type fails the probe, as a typed decode would.
    let text = |key: &str| match item.get(key) {
        None | Some(Value::Null) => Some(""),
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => None,
    };
    let (Some(kind), Some(id), Some(encrypted)) =
        (text("type"), text("id"), text("encrypted_content"))
    else {
        return false;
    };
    if kind != "reasoning" || id.is_empty() || encrypted.is_empty() {
        return false;
    }
    matches!(item.get("summary"), None | Some(Value::Array(_)))
}

/// Convert neo's content-block messages into Responses input items. Assistant
/// tool_use blocks and user tool_result blocks become top-level function_call
/// and function_call_output items; text and images become message items with
/// the role-appropriate content parts.
pub(super) fn to_input(messages: &[Message]) -> Vec<InputItem> {
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        match message.role {
            Role::Assistant => assistant_items(&message.content, &mut out),
            // A user message may carry tool_result blocks (the agent records
            // tool outputs on a user-role message) and/or text and images.
            Role::User | Role::Tool => user_items(&message.content, &mut out),
        }
    }
    out
}

fn assistant_items(blocks: &[ContentBlock], out: &mut Vec<InputItem>) {
    fn flush(parts: &mut Vec<ContentPart>, out: &mut Vec<InputItem>) {
        if !parts.is_empty() {
            out.push(InputItem::Message {
                role: "assistant",
                content: std::mem::take(parts),
            });
        }
    }
    let mut parts = Vec::new();
    for block in blocks {
        match block.kind() {
            BlockKind::Text => {
                if !block.text.is_empty() {
                    parts.push(ContentPart::text("output_text", &block.text));
                }
            }
            BlockKind::ToolUse => {
                flush(&mut parts, out);
                out.push(InputItem::FunctionCall {
                    call_id: block.id.clone(),
                    name: block.name.clone(),
                    arguments: marshal_tool_arguments(block.input.as_ref()),
                });
            }
            BlockKind::Raw => {
                if let Some(raw) = block.raw.as_ref().filter(|raw| replayable_raw_item(raw)) {
                    flush(&mut parts, out);
                    out.push(InputItem::Raw(raw.clone()));
                }
            }
            BlockKind::ToolResult | BlockKind::Image | BlockKind::Other => {}
        }
    }
    flush(&mut parts, out);
}

fn user_items(blocks: &[ContentBlock], out: &mut Vec<InputItem>) {
    let mut parts = Vec::new();
    for block in blocks {
        match block.kind() {
            BlockKind::ToolResult => out.push(InputItem::FunctionCallOutput {
                call_id: block.tool_use_id.clone(),
                output: block.content.clone(),
            }),
            BlockKind::Text => {
                if !block.text.is_empty() {
                    parts.push(ContentPart::text("input_text", &block.text));
                }
            }
            BlockKind::Image => {
                if let Some(source) = block.source.as_ref().filter(|s| !s.data.is_empty()) {
                    parts.push(ContentPart {
                        kind: "input_image",
                        text: String::new(),
                        image_url: format!("data:{};base64,{}", source.media_type, source.data),
                    });
                }
            }
            BlockKind::ToolUse | BlockKind::Raw | BlockKind::Other => {}
        }
    }
    if !parts.is_empty() {
        out.push(InputItem::Message {
            role: "user",
            content: parts,
        });
    }
}

fn to_api_tools(tools: &[ToolSpec]) -> Vec<ApiTool> {
    tools
        .iter()
        .map(|tool| ApiTool {
            kind: "function",
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: tool.input_schema.clone(),
        })
        .collect()
}

// --- response ---------------------------------------------------------------

/// The (non-streaming) Responses result. It is also the payload carried by the
/// terminal `response.completed` streaming event, so the Codex client reuses
/// this type and [`to_response`] to assemble its result.
#[derive(Debug, Default)]
pub(super) struct ApiResponse {
    pub(super) status: String,
    pub(super) output: Vec<OutputItem>,
    pub(super) incomplete_reason: String,
    pub(super) usage: Option<ResponseUsage>,
    pub(super) error: Option<ResponseError>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WireResponse {
    #[serde(deserialize_with = "null_as_default")]
    status: String,
    #[serde(deserialize_with = "null_as_default")]
    output: Vec<Box<RawValue>>,
    incomplete_details: Option<Incomplete>,
    usage: Option<ResponseUsage>,
    error: Option<ResponseError>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Incomplete {
    #[serde(deserialize_with = "null_as_default")]
    reason: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct ResponseError {
    #[serde(deserialize_with = "null_as_default")]
    pub(super) message: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct ResponseUsage {
    #[serde(deserialize_with = "null_as_default")]
    input_tokens: i64,
    #[serde(deserialize_with = "null_as_default")]
    output_tokens: i64,
    input_tokens_details: Option<InputTokensDetails>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct InputTokensDetails {
    #[serde(deserialize_with = "null_as_default")]
    cached_tokens: i64,
}

/// The fields of an output item neo reads, whatever its type. A field of the
/// wrong type fails the decode even on an item type neo ignores, as in Go.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WireOutputItem {
    #[serde(rename = "type", deserialize_with = "null_as_default")]
    kind: String,
    #[serde(rename = "role", deserialize_with = "null_as_default")]
    _role: String,
    #[serde(deserialize_with = "null_as_default")]
    content: Vec<WireOutputPart>,
    #[serde(deserialize_with = "null_as_default")]
    call_id: String,
    #[serde(deserialize_with = "null_as_default")]
    name: String,
    #[serde(deserialize_with = "null_as_default")]
    arguments: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WireOutputPart {
    #[serde(rename = "type", deserialize_with = "null_as_default")]
    kind: String,
    #[serde(deserialize_with = "null_as_default")]
    text: String,
    #[serde(deserialize_with = "null_as_default")]
    refusal: String,
}

/// One entry in the response `output` array.
#[derive(Debug)]
pub(super) enum OutputItem {
    Message {
        parts: Vec<OutputPart>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    /// Kept whole, to be replayed on the next request.
    Reasoning {
        raw: Box<RawValue>,
    },
    /// Item types neo does not interpret (web search calls and the like).
    Other,
}

#[derive(Debug)]
pub(super) enum OutputPart {
    OutputText(String),
    Refusal(String),
    Other,
}

impl OutputItem {
    /// Decode one output item, keeping its exact bytes for replay.
    pub(super) fn decode(raw: &RawValue) -> Result<OutputItem, serde_json::Error> {
        let wire = serde_json::from_str::<Option<WireOutputItem>>(raw.get())?.unwrap_or_default();
        Ok(match wire.kind.as_str() {
            "message" => OutputItem::Message {
                parts: wire
                    .content
                    .into_iter()
                    .map(|part| match part.kind.as_str() {
                        "output_text" => OutputPart::OutputText(part.text),
                        "refusal" => OutputPart::Refusal(part.refusal),
                        _ => OutputPart::Other,
                    })
                    .collect(),
            },
            "function_call" => OutputItem::FunctionCall {
                call_id: wire.call_id,
                name: wire.name,
                arguments: wire.arguments,
            },
            "reasoning" => OutputItem::Reasoning {
                raw: raw.to_owned(),
            },
            _ => OutputItem::Other,
        })
    }
}

impl ApiResponse {
    /// Decode a response object. JSON `null` reads as an empty response.
    pub(super) fn decode(text: &str) -> Result<ApiResponse, serde_json::Error> {
        let wire = serde_json::from_str::<Option<WireResponse>>(text)?.unwrap_or_default();
        let output = wire
            .output
            .iter()
            .map(|raw| OutputItem::decode(raw))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ApiResponse {
            status: wire.status,
            output,
            incomplete_reason: wire
                .incomplete_details
                .map(|details| details.reason)
                .unwrap_or_default(),
            usage: wire.usage,
            error: wire.error,
        })
    }
}

/// Convert a Responses result into neo's neutral response.
pub(super) fn to_response(out: ApiResponse) -> Result<Response, Error> {
    if let Some(error) = &out.error {
        return Err(Error::Message(format!("openai: {}", error.message)));
    }

    let mut content = Vec::new();
    let mut saw_tool_call = false;
    for item in out.output {
        match item {
            OutputItem::Message { parts } => {
                let mut text = String::new();
                for part in parts {
                    match part {
                        OutputPart::OutputText(t) => text.push_str(&t),
                        OutputPart::Refusal(refusal) if refusal.is_empty() => {
                            text.push_str("The model refused to provide a response.");
                        }
                        OutputPart::Refusal(refusal) => text.push_str(&refusal),
                        OutputPart::Other => {}
                    }
                }
                if !text.is_empty() {
                    content.push(ContentBlock::text(text));
                }
            }
            OutputItem::FunctionCall {
                call_id,
                name,
                arguments,
            } => {
                saw_tool_call = true;
                let input = if arguments.is_empty() {
                    None
                } else {
                    parse_tool_input(&arguments).map_err(|err| {
                        Error::Message(format!("openai: decode tool arguments for {name}: {err}"))
                    })?
                };
                content.push(ContentBlock::tool_use(
                    call_id,
                    name,
                    input.unwrap_or_default(),
                ));
            }
            OutputItem::Reasoning { raw } => content.push(ContentBlock::raw(raw)),
            // neo only understands text and tools, plus opaque reasoning items
            // that must be replayed for stateless conversations on reasoning
            // models.
            OutputItem::Other => {}
        }
    }

    // Normalise the Responses status into neo's stop-reason vocabulary (which
    // mirrors Anthropic's). The agent loop keys off "tool_use".
    let stop_reason = if saw_tool_call {
        "tool_use"
    } else if out.status == "incomplete" && out.incomplete_reason == "max_output_tokens" {
        "max_tokens"
    } else {
        "end_turn"
    };
    Ok(Response {
        content,
        stop_reason: stop_reason.to_string(),
        usage: to_usage(out.usage.as_ref()),
    })
}

fn to_usage(usage: Option<&ResponseUsage>) -> Usage {
    let Some(usage) = usage else {
        return Usage::default();
    };
    let count = |n: i64| u64::try_from(n).unwrap_or(0);
    match &usage.input_tokens_details {
        // The Responses API reports cached tokens as a subset of input_tokens.
        // `Usage` partitions them, so take the cached count back out.
        Some(details) => Usage {
            input_tokens: count(usage.input_tokens.saturating_sub(details.cached_tokens)),
            output_tokens: count(usage.output_tokens),
            cache_creation_tokens: 0,
            cache_read_tokens: count(details.cached_tokens),
        },
        None => Usage {
            input_tokens: count(usage.input_tokens),
            output_tokens: count(usage.output_tokens),
            ..Usage::default()
        },
    }
}
