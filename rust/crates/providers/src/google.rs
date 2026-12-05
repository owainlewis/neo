//! Google Gemini `generateContent` adapter. Port of `internal/llm/google`.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use neo_base::{logx, BoxFuture, Ctx};
use neo_llm::{
    api_key_from_env, null_as_default, BlockKind, ContentBlock, Error, HttpError, Input, Message,
    Provider, Request as LlmRequest, Response as LlmResponse, Role, ToolSpec, Usage,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{json, Map, Value};

use crate::jsonx::{lossy, normalize_input, system_text};
use crate::retry::{self, AttemptError, AttemptResult};

pub const DEFAULT_ENDPOINT: &str = "https://generativelanguage.googleapis.com/v1beta/models";
pub const DEFAULT_MODEL: &str = "gemini-3.5-flash";
const API_KEY_URL: &str = "https://aistudio.google.com/app/apikey";
const NAME: &str = "google";

/// Talks to Google's Gemini GenerateContent API.
#[derive(Debug, Clone)]
pub struct Client {
    pub api_key: String,
    /// The models collection URL; the model name and `:generateContent` are
    /// appended to it.
    pub endpoint: String,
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
            http: retry::new_http_client()?,
            max_retries: 4,
            base_delay: Duration::from_millis(500),
        })
    }

    /// A client keyed from `GOOGLE_API_KEY`, or the error that explains how to
    /// set one.
    pub fn from_env() -> Result<Self, Error> {
        Client::new(api_key_from_env("GOOGLE_API_KEY", API_KEY_URL)?)
    }

    async fn complete_request(&self, ctx: &Ctx, req: LlmRequest) -> Result<LlmResponse, Error> {
        let model = if req.model.is_empty() {
            DEFAULT_MODEL
        } else {
            req.model.as_str()
        };
        validate_request(&req)?;
        let body =
            serde_json::to_vec(&build_request(&req)).map_err(|e| Error::Message(e.to_string()))?;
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

        let url = self.url(model);
        let mut options = retry::Options::new(NAME, self.max_retries, self.base_delay);
        options.retryable = Some(retryable_status);
        let result = retry::run(ctx, options, || self.do_request(&url, &body)).await?;
        let (raw, status) = (result.body, result.status);
        if status >= 400 {
            return Err(Error::Http(HttpError::new(NAME, status, &raw)));
        }
        let text = lossy(&raw);
        let out = serde_json::from_str::<Option<Response>>(&text)
            .map_err(|err| Error::Message(format!("decode: {err} (body: {text})")))?
            .unwrap_or_default();
        logx::debug(
            "provider response",
            &[
                ("provider", json!(NAME)),
                ("status", json!(status)),
                ("response", logx::payload_value(&text)),
                ("candidates", json!(out.candidates.len())),
            ],
        );
        to_llm_response(out)
    }

    /// The request URL for a model. The key travels in a header, never here.
    fn url(&self, model: &str) -> String {
        format!(
            "{}/{}:generateContent",
            self.endpoint.trim_end_matches('/'),
            path_escape(model)
        )
    }

    async fn do_request(&self, url: &str, body: &[u8]) -> Result<AttemptResult, AttemptError> {
        retry::post_buffered(
            &self.http,
            url,
            &[("x-goog-api-key", &self.api_key)],
            body,
            Some("read response body"),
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
        req: LlmRequest,
    ) -> BoxFuture<'a, Result<LlmResponse, Error>> {
        Box::pin(self.complete_request(ctx, req))
    }
}

/// Gemini also answers 408 when it gives up on a request it could retry.
fn retryable_status(status: u16) -> bool {
    status == 408 || status == 429 || status >= 500
}

/// Escape a string for use as one URL path segment, like Go's
/// `url.PathEscape`: everything but unreserved characters and `$&+=:@`.
fn path_escape(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => out.push(char::from(byte)),
            b'-' | b'_' | b'.' | b'~' | b'$' | b'&' | b'+' | b'=' | b':' | b'@' => {
                out.push(char::from(byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

const SUPPORTED_IMAGES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/heic",
    "image/heif",
];

/// Reject images Gemini cannot take before anything is sent.
fn validate_request(req: &LlmRequest) -> Result<(), Error> {
    for block in req.messages.iter().flat_map(|m| &m.content) {
        let Some(source) = block.source.as_ref().filter(|s| !s.data.is_empty()) else {
            continue;
        };
        if block.kind() != BlockKind::Image {
            continue;
        }
        if !source.kind.is_empty() && source.kind != "base64" {
            return Err(Error::Message(format!(
                "google: unsupported image source type {:?}",
                source.kind
            )));
        }
        if !SUPPORTED_IMAGES.contains(&source.media_type.as_str()) {
            return Err(Error::Message(format!(
                "google: unsupported image media type {:?}",
                source.media_type
            )));
        }
    }
    Ok(())
}

// --- wire types -------------------------------------------------------------

#[derive(Debug, Serialize)]
struct Request {
    #[serde(rename = "systemInstruction", skip_serializing_if = "Option::is_none")]
    system_instruction: Option<Content>,
    contents: Vec<Content>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool>,
    #[serde(rename = "generationConfig", skip_serializing_if = "Option::is_none")]
    generation_config: Option<GenerationConfig>,
}

#[derive(Debug, Serialize)]
struct GenerationConfig {
    #[serde(rename = "maxOutputTokens")]
    max_output_tokens: u32,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Content {
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    role: String,
    #[serde(deserialize_with = "null_as_default")]
    parts: Vec<Part>,
}

/// One part of a Gemini message.
///
/// A part decoded from a response keeps its original JSON in `raw`, and a part
/// with `raw` set is written back exactly as it was received. That is how
/// opaque thought metadata (and fields this build does not know) are replayed
/// byte for byte, which the API requires for thinking-model function-call
/// continuations.
#[derive(Debug, Default)]
struct Part {
    text: String,
    inline_data: Option<InlineData>,
    function_call: Option<FunctionCall>,
    function_response: Option<FunctionResponse>,
    thought: bool,
    thought_signature: String,
    raw: Option<Box<RawValue>>,
}

/// The fields of a part, without the preserved original.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WirePart {
    #[serde(deserialize_with = "null_as_default")]
    text: String,
    #[serde(rename = "inlineData")]
    inline_data: Option<InlineData>,
    #[serde(rename = "functionCall")]
    function_call: Option<FunctionCall>,
    #[serde(rename = "functionResponse")]
    function_response: Option<FunctionResponse>,
    #[serde(deserialize_with = "null_as_default")]
    thought: bool,
    #[serde(rename = "thoughtSignature", deserialize_with = "null_as_default")]
    thought_signature: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_blank(s: &&str) -> bool {
    s.is_empty()
}

fn is_absent<T>(value: &&Option<T>) -> bool {
    value.is_none()
}

impl Part {
    fn text(text: &str) -> Part {
        Part {
            text: text.to_string(),
            ..Part::default()
        }
    }

    /// Decode a part, keeping its original JSON.
    fn decode(raw: &RawValue) -> Result<Part, serde_json::Error> {
        let wire = serde_json::from_str::<Option<WirePart>>(raw.get())?.unwrap_or_default();
        Ok(Part {
            text: wire.text,
            inline_data: wire.inline_data,
            function_call: wire.function_call,
            function_response: wire.function_response,
            thought: wire.thought,
            thought_signature: wire.thought_signature,
            raw: Some(raw.to_owned()),
        })
    }
}

impl<'de> Deserialize<'de> for Part {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(de)?;
        Part::decode(&raw).map_err(serde::de::Error::custom)
    }
}

impl Serialize for Part {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(raw) = &self.raw {
            return raw.serialize(serializer);
        }
        #[derive(Serialize)]
        struct Fields<'a> {
            #[serde(skip_serializing_if = "is_blank")]
            text: &'a str,
            #[serde(rename = "inlineData", skip_serializing_if = "is_absent")]
            inline_data: &'a Option<InlineData>,
            #[serde(rename = "functionCall", skip_serializing_if = "is_absent")]
            function_call: &'a Option<FunctionCall>,
            #[serde(rename = "functionResponse", skip_serializing_if = "is_absent")]
            function_response: &'a Option<FunctionResponse>,
            #[serde(skip_serializing_if = "is_false")]
            thought: bool,
            #[serde(rename = "thoughtSignature", skip_serializing_if = "is_blank")]
            thought_signature: &'a str,
        }
        Fields {
            text: &self.text,
            inline_data: &self.inline_data,
            function_call: &self.function_call,
            function_response: &self.function_response,
            thought: self.thought,
            thought_signature: &self.thought_signature,
        }
        .serialize(serializer)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct InlineData {
    #[serde(rename = "mimeType", deserialize_with = "null_as_default")]
    mime_type: String,
    #[serde(deserialize_with = "null_as_default")]
    data: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct FunctionCall {
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    id: String,
    #[serde(deserialize_with = "null_as_default")]
    name: String,
    /// `None` when Gemini omitted the arguments of a zero-argument call.
    args: Option<Input>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct FunctionResponse {
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    id: String,
    #[serde(deserialize_with = "null_as_default")]
    name: String,
    #[serde(deserialize_with = "null_as_default")]
    response: Map<String, Value>,
}

#[derive(Debug, Serialize)]
struct Tool {
    #[serde(rename = "functionDeclarations")]
    function_declarations: Vec<FunctionDeclaration>,
}

#[derive(Debug, Serialize)]
struct FunctionDeclaration {
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    description: String,
    #[serde(skip_serializing_if = "Map::is_empty")]
    parameters: Map<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Response {
    #[serde(deserialize_with = "null_as_default")]
    candidates: Vec<Candidate>,
    #[serde(rename = "promptFeedback")]
    prompt_feedback: Option<PromptFeedback>,
    #[serde(rename = "usageMetadata")]
    usage: Option<UsageMetadata>,
    error: Option<ResponseError>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PromptFeedback {
    #[serde(rename = "blockReason", deserialize_with = "null_as_default")]
    block_reason: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct UsageMetadata {
    #[serde(rename = "promptTokenCount", deserialize_with = "null_as_default")]
    prompt_tokens: i64,
    #[serde(rename = "candidatesTokenCount", deserialize_with = "null_as_default")]
    candidates_tokens: i64,
    #[serde(rename = "thoughtsTokenCount", deserialize_with = "null_as_default")]
    thoughts_tokens: i64,
    #[serde(
        rename = "cachedContentTokenCount",
        deserialize_with = "null_as_default"
    )]
    cached_tokens: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ResponseError {
    #[serde(deserialize_with = "null_as_default")]
    message: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Candidate {
    #[serde(deserialize_with = "null_as_default")]
    content: Content,
    #[serde(rename = "finishReason", deserialize_with = "null_as_default")]
    finish_reason: String,
    #[serde(rename = "finishMessage", deserialize_with = "null_as_default")]
    finish_message: String,
}

// --- translation: neutral request -> Gemini -----------------------------------

fn build_request(req: &LlmRequest) -> Request {
    let system = system_text(req);
    Request {
        system_instruction: (!system.is_empty()).then(|| Content {
            role: String::new(),
            parts: vec![Part::text(&system)],
        }),
        contents: to_contents(&req.messages),
        tools: to_tools(&req.tools),
        generation_config: (req.max_tokens > 0).then_some(GenerationConfig {
            max_output_tokens: req.max_tokens,
        }),
    }
}

fn to_contents(messages: &[Message]) -> Vec<Content> {
    let mut out = Vec::with_capacity(messages.len());
    let mut tool_refs = HashMap::new();
    for message in messages {
        let parts = to_parts(&message.content, &mut tool_refs);
        if parts.is_empty() {
            continue;
        }
        let role = match message.role {
            Role::Assistant => "model",
            Role::User | Role::Tool => "user",
        };
        out.push(Content {
            role: role.to_string(),
            parts,
        });
    }
    out
}

/// What a tool call was sent as, so its result can be addressed the same way:
/// Gemini may omit call ids, in which case the result must omit them too.
struct ToolRef {
    name: String,
    wire_id: String,
}

fn to_parts(blocks: &[ContentBlock], tool_refs: &mut HashMap<String, ToolRef>) -> Vec<Part> {
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block.kind() {
            BlockKind::Text => {
                if block.text.is_empty() {
                    continue;
                }
                match replay_part(block).filter(|part| part.text == block.text) {
                    Some(part) => parts.push(part),
                    None => parts.push(Part::text(&block.text)),
                }
            }
            BlockKind::Image => {
                if let Some(source) = block.source.as_ref().filter(|s| !s.data.is_empty()) {
                    parts.push(Part {
                        inline_data: Some(InlineData {
                            mime_type: source.media_type.clone(),
                            data: source.data.clone(),
                        }),
                        ..Part::default()
                    });
                }
            }
            BlockKind::ToolUse => {
                let replayed = replay_part(block).filter(|part| {
                    part.function_call
                        .as_ref()
                        .is_some_and(|call| call.name == block.name)
                });
                let wire_id = match replayed {
                    Some(part) => {
                        // Gemini omits args on a zero-argument call; args is
                        // required on replay, so send {} rather than nothing.
                        let part = with_empty_args(part);
                        let wire_id = part
                            .function_call
                            .as_ref()
                            .map(|call| call.id.clone())
                            .unwrap_or_default();
                        parts.push(part);
                        wire_id
                    }
                    None => {
                        parts.push(Part {
                            function_call: Some(FunctionCall {
                                id: block.id.clone(),
                                name: block.name.clone(),
                                args: Some(block.input_or_empty()),
                            }),
                            ..Part::default()
                        });
                        block.id.clone()
                    }
                };
                tool_refs.insert(
                    block.id.clone(),
                    ToolRef {
                        name: block.name.clone(),
                        wire_id,
                    },
                );
            }
            BlockKind::ToolResult => {
                let mut name = block.name.clone();
                let mut wire_id = block.tool_use_id.clone();
                if let Some(tool_ref) = tool_refs.get(&block.tool_use_id) {
                    if name.is_empty() {
                        name.clone_from(&tool_ref.name);
                    }
                    wire_id.clone_from(&tool_ref.wire_id);
                }
                if name.is_empty() {
                    name.clone_from(&block.tool_use_id);
                }
                let key = if block.is_error { "error" } else { "output" };
                let mut response = Map::new();
                response.insert(key.to_string(), Value::String(block.content.clone()));
                parts.push(Part {
                    function_response: Some(FunctionResponse {
                        id: wire_id,
                        name,
                        response,
                    }),
                    ..Part::default()
                });
            }
            BlockKind::Raw => {
                if let Some(part) = replay_part(block) {
                    parts.push(part);
                }
            }
            BlockKind::Other => {}
        }
    }
    parts
}

/// Give a preserved function-call part `args: {}` if it has none. The raw
/// JSON is patched rather than dropped so any opaque fields Gemini attached
/// to the call are still replayed verbatim.
fn with_empty_args(mut part: Part) -> Part {
    let Some(call) = part.function_call.as_mut() else {
        return part;
    };
    if call.args.is_some() {
        return part;
    }
    call.args = Some(Input::new());
    part.raw = part.raw.as_deref().and_then(patch_empty_args);
    part
}

fn patch_empty_args(raw: &RawValue) -> Option<Box<RawValue>> {
    type RawObject = BTreeMap<String, Box<RawValue>>;
    let mut fields: RawObject = serde_json::from_str(raw.get()).ok()?;
    let mut call: RawObject = serde_json::from_str(fields.get("functionCall")?.get()).ok()?;
    call.insert(
        "args".to_string(),
        RawValue::from_string("{}".to_string()).ok()?,
    );
    fields.insert(
        "functionCall".to_string(),
        serde_json::value::to_raw_value(&call).ok()?,
    );
    serde_json::value::to_raw_value(&fields).ok()
}

/// The preserved Gemini part of a block, if it is one that must be replayed:
/// thought metadata, or the raw function call of a `tool_use` block. The
/// latter keeps unsigned calls in a parallel response intact without turning
/// neo's synthetic internal ids into Gemini wire ids.
fn replay_part(block: &ContentBlock) -> Option<Part> {
    let part = Part::decode(block.raw.as_deref()?).ok()?;
    if block.kind() == BlockKind::ToolUse && part.function_call.is_some() {
        return Some(part);
    }
    if !part.thought && part.thought_signature.is_empty() {
        return None;
    }
    Some(part)
}

fn to_tools(specs: &[ToolSpec]) -> Vec<Tool> {
    if specs.is_empty() {
        return Vec::new();
    }
    vec![Tool {
        function_declarations: specs
            .iter()
            .map(|spec| FunctionDeclaration {
                name: spec.name.clone(),
                description: spec.description.clone(),
                parameters: spec.input_schema.clone(),
            })
            .collect(),
    }]
}

// --- translation: Gemini -> neutral response ----------------------------------

fn to_llm_response(out: Response) -> Result<LlmResponse, Error> {
    if let Some(error) = &out.error {
        return Err(Error::Message(format!("google: {}", error.message)));
    }
    let Some(candidate) = out.candidates.into_iter().next() else {
        return Err(match out.prompt_feedback {
            Some(feedback) if !feedback.block_reason.is_empty() => Error::Message(format!(
                "google: prompt blocked with {}",
                feedback.block_reason
            )),
            _ => Error::msg("google: no candidates returned"),
        });
    };
    let finish = candidate.finish_reason.as_str();
    if !finish.is_empty() && finish != "STOP" && finish != "MAX_TOKENS" {
        return Err(Error::Message(if candidate.finish_message.is_empty() {
            format!("google: generation stopped with {finish}")
        } else {
            format!(
                "google: generation stopped with {finish}: {}",
                candidate.finish_message
            )
        }));
    }

    let parts = candidate.content.parts;
    let stop_reason = if parts.iter().any(|part| part.function_call.is_some()) {
        "tool_use"
    } else if finish == "MAX_TOKENS" {
        "max_tokens"
    } else {
        "end_turn"
    };

    let mut blocks = Vec::with_capacity(parts.len());
    let mut missing_ids: HashMap<String, u32> = HashMap::new();
    for part in parts {
        // Only parts that carry something to replay keep their original JSON.
        let preserve =
            part.function_call.is_some() || part.thought || !part.thought_signature.is_empty();
        let raw = if preserve { part.raw } else { None };
        let with_raw = |mut block: ContentBlock| {
            block.raw.clone_from(&raw);
            block
        };
        if part.thought && part.function_call.is_none() {
            blocks.push(with_raw(raw_only()));
            continue;
        }
        let has_text = !part.text.is_empty();
        let has_call = part.function_call.is_some();
        if has_text {
            blocks.push(with_raw(ContentBlock::text(part.text)));
        }
        if let Some(call) = part.function_call {
            // Calls without a wire id get a stable internal one: the tool
            // name, numbered from the second call of the same tool.
            let mut id = call.id;
            if id.is_empty() {
                let seen = missing_ids.entry(call.name.clone()).or_insert(0);
                *seen += 1;
                id = if *seen > 1 {
                    format!("{}_{}", call.name, seen)
                } else {
                    call.name.clone()
                };
            }
            let mut input = call.args.unwrap_or_default();
            normalize_input(&mut input);
            blocks.push(with_raw(ContentBlock::tool_use(id, call.name, input)));
        }
        if !has_text && !has_call && raw.is_some() {
            blocks.push(with_raw(raw_only()));
        }
    }

    let count = |n: i64| u64::try_from(n).unwrap_or(0);
    let usage = out.usage.map_or_else(Usage::default, |u| Usage {
        // promptTokenCount includes cachedContentTokenCount; `Usage`
        // partitions them, so take the cached count back out.
        input_tokens: count(u.prompt_tokens.saturating_sub(u.cached_tokens)),
        output_tokens: count(u.candidates_tokens.saturating_add(u.thoughts_tokens)),
        cache_creation_tokens: 0,
        cache_read_tokens: count(u.cached_tokens),
    });
    Ok(LlmResponse {
        content: blocks,
        stop_reason: stop_reason.to_string(),
        usage,
    })
}

/// A block that exists only to carry replay data.
fn raw_only() -> ContentBlock {
    ContentBlock {
        kind: "raw".to_string(),
        ..ContentBlock::default()
    }
}

#[cfg(test)]
mod tests;
