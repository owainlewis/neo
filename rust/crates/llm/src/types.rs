//! Shared request, response, message, content and usage types.
//! Port of `internal/llm/provider.go`.
//!
//! FROZEN INTERFACE: other crates are written against these definitions.
//! Add new items in other modules rather than changing signatures here.

use neo_base::{BoxFuture, Ctx};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Tool arguments: a JSON object. `serde_json::Map` is sorted by key (the
/// `preserve_order` feature must stay off), which matches how Go serialises
/// `map[string]any` and keeps request bodies byte-stable across retries.
pub type Input = Map<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    Tool,
}

/// What a [`ContentBlock`] is. Use this for exhaustive matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Text,
    ToolUse,
    ToolResult,
    Image,
    /// Opaque provider data replayed verbatim (reasoning items, thought parts).
    Raw,
    /// A block type this build does not know (kept in the transcript, never
    /// sent to a provider that would reject it).
    Other,
}

/// One block of message content.
///
/// This mirrors the Go struct field for field, as a flat record rather than an
/// enum, because it is the on-disk session format: field names, order and
/// omit-when-empty rules must stay byte-compatible so existing users' session
/// files keep loading. Call [`ContentBlock::kind`] to match exhaustively.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Tool arguments. `None` and an empty object both serialise as absent,
    /// like Go's `omitempty` on a map; adapters that must send `{}` add it.
    #[serde(default, skip_serializing_if = "input_is_empty")]
    pub input: Option<Input>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool_use_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    /// Provider-specific JSON to replay unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Box<serde_json::value::RawValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ImageSource>,
}

impl PartialEq for ContentBlock {
    fn eq(&self, other: &Self) -> bool {
        let raw = |b: &ContentBlock| b.raw.as_ref().map(|r| r.get().to_string());
        self.kind == other.kind
            && self.text == other.text
            && self.id == other.id
            && self.name == other.name
            && self.input == other.input
            && self.tool_use_id == other.tool_use_id
            && self.content == other.content
            && self.is_error == other.is_error
            && raw(self) == raw(other)
            && self.source == other.source
    }
}

fn input_is_empty(input: &Option<Input>) -> bool {
    input.as_ref().is_none_or(Map::is_empty)
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl ContentBlock {
    pub fn kind(&self) -> BlockKind {
        match self.kind.as_str() {
            "text" => BlockKind::Text,
            "tool_use" => BlockKind::ToolUse,
            "tool_result" => BlockKind::ToolResult,
            "image" => BlockKind::Image,
            "raw" => BlockKind::Raw,
            _ => BlockKind::Other,
        }
    }

    pub fn text(text: impl Into<String>) -> Self {
        ContentBlock {
            kind: "text".into(),
            text: text.into(),
            ..Default::default()
        }
    }

    pub fn tool_use(id: impl Into<String>, name: impl Into<String>, input: Input) -> Self {
        ContentBlock {
            kind: "tool_use".into(),
            id: id.into(),
            name: name.into(),
            input: Some(input),
            ..Default::default()
        }
    }

    pub fn tool_result(
        tool_use_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        ContentBlock {
            kind: "tool_result".into(),
            tool_use_id: tool_use_id.into(),
            content: content.into(),
            is_error,
            ..Default::default()
        }
    }

    pub fn raw(raw: Box<serde_json::value::RawValue>) -> Self {
        ContentBlock {
            kind: "raw".into(),
            raw: Some(raw),
            ..Default::default()
        }
    }

    /// The tool arguments, or an empty object when absent.
    pub fn input_or_empty(&self) -> Input {
        self.input.clone().unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageSource {
    /// Always "base64".
    #[serde(rename = "type")]
    pub kind: String,
    pub media_type: String,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    /// `null` in a session file (a Go nil slice) reads as empty.
    #[serde(default, deserialize_with = "null_as_default")]
    pub content: Vec<ContentBlock>,
    /// What the user typed when it differs from the text sent to the model
    /// (for example `/plan fix it` before skill expansion).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_text: String,
}

impl Message {
    pub fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Message {
            role,
            content,
            display_text: String::new(),
        }
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        Message::new(Role::User, vec![ContentBlock::text(text)])
    }
}

/// Deserialize JSON `null` as `T::default()`.
pub fn null_as_default<'de, D, T>(de: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(de)?.unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// A JSON Schema object.
    pub input_schema: Input,
}

/// One block of the system prompt; `cache` marks a prompt-cache breakpoint
/// (cache this block and everything before it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemBlock {
    pub text: String,
    pub cache: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    /// When non-empty, takes precedence over `system`.
    pub system_blocks: Vec<SystemBlock>,
    /// 0 means the provider adapter's default.
    pub max_tokens: u32,
}

/// Token accounting. `input_tokens` excludes cached tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
}

impl Usage {
    /// Total prompt size as the provider saw it.
    pub fn prompt_tokens(&self) -> u64 {
        self.input_tokens + self.cache_creation_tokens + self.cache_read_tokens
    }

    pub fn plus(self, other: Usage) -> Usage {
        Usage {
            input_tokens: self.input_tokens + other.input_tokens,
            output_tokens: self.output_tokens + other.output_tokens,
            cache_creation_tokens: self.cache_creation_tokens + other.cache_creation_tokens,
            cache_read_tokens: self.cache_read_tokens + other.cache_read_tokens,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Response {
    pub content: Vec<ContentBlock>,
    /// Provider-neutral stop reason: "", "end_turn", "stop_sequence",
    /// "tool_use", "max_tokens", "refusal", "pause_turn",
    /// "model_context_window_exceeded", or anything else a provider invents.
    pub stop_reason: String,
    pub usage: Usage,
}

/// An error from a provider call. `Display` is the user-facing message and
/// must match the Go wording exactly (see `internal/llm/errors.go`).
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The provider answered with an HTTP error status.
    #[error("{0}")]
    Http(#[from] HttpError),
    /// The caller's context ended ("context deadline exceeded" / "context canceled").
    #[error("{0}")]
    Context(#[from] neo_base::CtxError),
    /// Anything else, already formatted for the user.
    #[error("{0}")]
    Message(String),
}

impl Error {
    pub fn msg(message: impl Into<String>) -> Self {
        Error::Message(message.into())
    }
}

/// An HTTP error response from a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpError {
    pub provider: String,
    pub status: u16,
    pub kind: String,
    pub message: String,
    pub body: Vec<u8>,
}

impl std::error::Error for HttpError {}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.provider, self.status)?;
        if !self.kind.is_empty() {
            write!(f, " {}", self.kind)?;
        }
        if !self.message.is_empty() {
            write!(f, ": {}", self.message)?;
        }
        let hint = self.hint();
        if !hint.is_empty() {
            write!(f, " ({hint})")?;
        }
        Ok(())
    }
}

impl HttpError {
    /// Build an error from a response body, extracting `error.message` and a
    /// type from `error.type`, then `error.status`, then a string `error.code`.
    /// A body without a JSON error message is excerpted (whitespace collapsed,
    /// 200 characters, then an ellipsis).
    pub fn new(provider: impl Into<String>, status: u16, body: &[u8]) -> Self {
        let mut e = HttpError {
            provider: provider.into(),
            status,
            kind: String::new(),
            message: String::new(),
            body: body.to_vec(),
        };
        if let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(body) {
            if let Some(Value::Object(err)) = root.get("error") {
                let text = |key: &str| {
                    err.get(key)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                let message = text("message");
                if !message.is_empty() {
                    e.message = message;
                    e.kind = [text("type"), text("status"), text("code")]
                        .into_iter()
                        .find(|s| !s.is_empty())
                        .unwrap_or_default();
                    return e;
                }
            }
        }
        e.message = excerpt(&String::from_utf8_lossy(body), 200);
        e
    }

    fn hint(&self) -> &'static str {
        if self.status != 401 && self.status != 403 {
            return "";
        }
        match self.provider.as_str() {
            "anthropic" => "check ANTHROPIC_API_KEY",
            "openai" => "check OPENAI_API_KEY",
            "openai-codex" => "run `neo login`",
            "openrouter" => "check OPENROUTER_API_KEY",
            "google" => "check GOOGLE_API_KEY",
            _ => "",
        }
    }
}

fn excerpt(s: &str, n: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= n {
        return collapsed;
    }
    collapsed.chars().take(n).collect::<String>() + "…"
}

/// A model backend. Implementations own HTTP transport, wire conversion and
/// retry; they never execute tools or keep a transcript.
pub trait Provider: Send + Sync {
    /// The adapter name: "anthropic", "openai", "openai-codex", "openrouter", "google".
    fn name(&self) -> String;

    /// Send one request and return the complete response.
    fn complete<'a>(&'a self, ctx: &'a Ctx, req: Request)
        -> BoxFuture<'a, Result<Response, Error>>;
}

/// Serialise tool arguments for the wire; absent or empty arguments are `{}`.
pub fn marshal_tool_input(input: Option<&Input>) -> String {
    match input {
        Some(map) if !map.is_empty() => {
            serde_json::to_string(map).unwrap_or_else(|_| "{}".to_string())
        }
        _ => "{}".to_string(),
    }
}

/// Read an API key from the environment, or explain how to set one.
pub fn api_key_from_env(environment_variable: &str, key_url: &str) -> Result<String, Error> {
    let key = std::env::var(environment_variable)
        .unwrap_or_default()
        .trim()
        .to_string();
    if !key.is_empty() {
        return Ok(key);
    }
    Err(Error::Message(format!(
        "{environment_variable} is not set. Create an API key at {key_url}, then export it with `export {environment_variable}=\"your-api-key\"`. Run `neo doctor` to check your setup"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> Input {
        match v {
            Value::Object(m) => m,
            _ => Input::new(),
        }
    }

    #[test]
    fn content_block_matches_the_go_session_format() {
        let block = ContentBlock::tool_use("t1", "bash", obj(json!({"command": "ls", "a": 1})));
        assert_eq!(
            serde_json::to_string(&block).unwrap(),
            r#"{"type":"tool_use","id":"t1","name":"bash","input":{"a":1,"command":"ls"}}"#
        );
        let result = ContentBlock::tool_result("t1", "boom", true);
        assert_eq!(
            serde_json::to_string(&result).unwrap(),
            r#"{"type":"tool_result","tool_use_id":"t1","content":"boom","is_error":true}"#
        );
        assert_eq!(
            serde_json::to_string(&ContentBlock::text("hi")).unwrap(),
            r#"{"type":"text","text":"hi"}"#
        );
        // Empty arguments are omitted, like Go's omitempty.
        let empty = ContentBlock::tool_use("t2", "bash", Input::new());
        assert_eq!(
            serde_json::to_string(&empty).unwrap(),
            r#"{"type":"tool_use","id":"t2","name":"bash"}"#
        );
    }

    #[test]
    fn raw_blocks_round_trip_verbatim() {
        let text = r#"{"type":"raw","raw":{"type":"reasoning","id":"rs_1","z":[1, 2],"a":null}}"#;
        let block: ContentBlock = serde_json::from_str(text).unwrap();
        assert_eq!(block.kind(), BlockKind::Raw);
        assert_eq!(serde_json::to_string(&block).unwrap(), text);
    }

    #[test]
    fn message_reads_null_content_and_keeps_display_text() {
        let m: Message = serde_json::from_str(r#"{"role":"user","content":null}"#).unwrap();
        assert!(m.content.is_empty());
        let m: Message = serde_json::from_str(
            r#"{"role":"user","content":[{"type":"text","text":"x"}],"display_text":"/plan"}"#,
        )
        .unwrap();
        assert_eq!(m.display_text, "/plan");
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"role":"user","content":[{"type":"text","text":"x"}],"display_text":"/plan"}"#
        );
    }

    #[test]
    fn unknown_block_types_are_preserved() {
        let block: ContentBlock =
            serde_json::from_str(r#"{"type":"thinking","text":"hmm"}"#).unwrap();
        assert_eq!(block.kind(), BlockKind::Other);
    }

    #[test]
    fn usage_prompt_tokens_include_cache() {
        let u = Usage {
            input_tokens: 1,
            output_tokens: 2,
            cache_creation_tokens: 3,
            cache_read_tokens: 4,
        };
        assert_eq!(u.prompt_tokens(), 8);
        assert_eq!(u.plus(u).output_tokens, 4);
    }

    #[test]
    fn http_error_formats_like_go() {
        let e = HttpError::new(
            "anthropic",
            400,
            br#"{"error":{"type":"invalid_request_error","message":"bad"}}"#,
        );
        assert_eq!(e.to_string(), "anthropic 400 invalid_request_error: bad");
        let e = HttpError::new(
            "google",
            400,
            br#"{"error":{"status":"INVALID_ARGUMENT","code":400,"message":"m"}}"#,
        );
        assert_eq!(e.to_string(), "google 400 INVALID_ARGUMENT: m");
        let e = HttpError::new(
            "openai",
            404,
            br#"{"error":{"code":"model_not_found","message":"m"}}"#,
        );
        assert_eq!(e.to_string(), "openai 404 model_not_found: m");
        let e = HttpError::new("openai", 401, br#"{"error":{"message":"invalid key"}}"#);
        assert_eq!(
            e.to_string(),
            "openai 401: invalid key (check OPENAI_API_KEY)"
        );
        let e = HttpError::new("openai-codex", 403, br#"{"error":{"message":"no"}}"#);
        assert_eq!(e.to_string(), "openai-codex 403: no (run `neo login`)");
        let e = HttpError::new("anthropic", 404, b"<html>\n  not   found\n</html>");
        assert_eq!(e.to_string(), "anthropic 404: <html> not found </html>");
        let e = HttpError::new("anthropic", 400, "x".repeat(300).as_bytes());
        assert_eq!(
            e.to_string(),
            format!("anthropic 400: {}…", "x".repeat(200))
        );
        assert_eq!(
            HttpError::new("anthropic", 400, b"").to_string(),
            "anthropic 400"
        );
    }

    #[test]
    fn tool_input_marshals_empty_as_object() {
        assert_eq!(marshal_tool_input(None), "{}");
        assert_eq!(marshal_tool_input(Some(&Input::new())), "{}");
        assert_eq!(
            marshal_tool_input(Some(&obj(json!({"b": 1, "a": "x"})))),
            r#"{"a":"x","b":1}"#
        );
    }
}
