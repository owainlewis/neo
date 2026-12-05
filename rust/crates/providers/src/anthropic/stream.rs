//! Reassembly of a Messages API event stream. Port of `stream.go`.

use std::collections::HashMap;
use std::time::Duration;

use neo_llm::{null_as_default, BlockKind, ContentBlock, Error, Response, Usage};
use serde::Deserialize;
use serde_json::Value;

use crate::jsonx::parse_tool_input;
use crate::retry::{self, AttemptError};

/// Bounds one SSE data line. Deltas are small; a line beyond this means the
/// stream is not what we think it is.
const MAX_STREAM_LINE_BYTES: usize = 1 << 20;

const INCOMPLETE: &str = "anthropic: stream ended before the response was complete";

pub(super) fn incomplete() -> Error {
    Error::Message(INCOMPLETE.to_string())
}

/// The wire shape of Anthropic's usage object. `input_tokens` already excludes
/// the cached counts, which is the partition `Usage` documents, so the fields
/// map across directly.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ApiUsage {
    #[serde(deserialize_with = "null_as_default")]
    input_tokens: i64,
    #[serde(deserialize_with = "null_as_default")]
    output_tokens: i64,
    #[serde(deserialize_with = "null_as_default")]
    cache_creation_input_tokens: i64,
    #[serde(deserialize_with = "null_as_default")]
    cache_read_input_tokens: i64,
}

fn count(tokens: i64) -> u64 {
    u64::try_from(tokens).unwrap_or(0)
}

impl ApiUsage {
    fn to_llm(&self) -> Usage {
        Usage {
            input_tokens: count(self.input_tokens),
            output_tokens: count(self.output_tokens),
            cache_creation_tokens: count(self.cache_creation_input_tokens),
            cache_read_tokens: count(self.cache_read_input_tokens),
        }
    }
}

/// The union of the streaming events as they arrive, decoded far enough to
/// reassemble a response. Every field is optional on the wire; a field of the
/// wrong type fails the decode whatever the event type, as it does in Go.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WireEvent {
    #[serde(rename = "type", deserialize_with = "null_as_default")]
    kind: String,
    #[serde(deserialize_with = "null_as_default")]
    index: i64,
    message: Option<WireMessage>,
    content_block: Option<Value>,
    delta: Option<WireDelta>,
    usage: Option<ApiUsage>,
    error: Option<WireError>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WireMessage {
    usage: Option<ApiUsage>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WireDelta {
    #[serde(rename = "type", deserialize_with = "null_as_default")]
    kind: String,
    #[serde(deserialize_with = "null_as_default")]
    text: String,
    #[serde(deserialize_with = "null_as_default")]
    partial_json: String,
    #[serde(deserialize_with = "null_as_default")]
    stop_reason: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WireError {
    #[serde(rename = "type", deserialize_with = "null_as_default")]
    _kind: String,
    #[serde(deserialize_with = "null_as_default")]
    message: String,
}

/// One streaming event, reduced to what reassembly needs.
#[derive(Debug)]
enum StreamEvent {
    MessageStart {
        usage: Option<Usage>,
    },
    ContentBlockStart {
        index: i64,
        block: Box<ContentBlock>,
    },
    ContentBlockDelta {
        index: i64,
        delta: Delta,
    },
    ContentBlockStop {
        index: i64,
    },
    MessageDelta {
        stop_reason: String,
        output_tokens: u64,
    },
    MessageStop,
    /// The server reported a failure mid-stream.
    Error {
        message: String,
    },
    /// Events that carry nothing we need (ping) or that this build does not
    /// know yet.
    Ignored,
}

#[derive(Debug)]
enum Delta {
    Text(String),
    InputJson(String),
    /// Thinking, signature and citation deltas, and future kinds.
    Other,
}

fn decode_event(payload: &str) -> Result<StreamEvent, serde_json::Error> {
    let wire: WireEvent = serde_json::from_str::<Option<WireEvent>>(payload)?.unwrap_or_default();
    if let Some(error) = wire.error {
        return Ok(StreamEvent::Error {
            message: error.message,
        });
    }
    Ok(match wire.kind.as_str() {
        "message_start" => StreamEvent::MessageStart {
            usage: wire
                .message
                .and_then(|m| m.usage)
                .map(|usage| usage.to_llm()),
        },
        "content_block_start" => match wire.content_block {
            Some(block) => StreamEvent::ContentBlockStart {
                index: wire.index,
                block: Box::new(decode_block(block)?),
            },
            None => StreamEvent::Ignored,
        },
        "content_block_delta" => match wire.delta {
            Some(delta) => StreamEvent::ContentBlockDelta {
                index: wire.index,
                delta: match delta.kind.as_str() {
                    "text_delta" => Delta::Text(delta.text),
                    "input_json_delta" => Delta::InputJson(delta.partial_json),
                    _ => Delta::Other,
                },
            },
            None => StreamEvent::Ignored,
        },
        "content_block_stop" => StreamEvent::ContentBlockStop { index: wire.index },
        "message_delta" => StreamEvent::MessageDelta {
            stop_reason: wire.delta.map(|d| d.stop_reason).unwrap_or_default(),
            output_tokens: wire
                .usage
                .map(|u| count(u.output_tokens))
                .unwrap_or_default(),
        },
        "message_stop" => StreamEvent::MessageStop,
        _ => StreamEvent::Ignored,
    })
}

/// Decode the block a `content_block_start` opens. JSON nulls are dropped
/// first because Go leaves a field untouched on null, while the neutral block
/// type rejects them.
fn decode_block(mut block: Value) -> Result<ContentBlock, serde_json::Error> {
    if let Value::Object(fields) = &mut block {
        fields.retain(|_, value| !value.is_null());
    }
    serde_json::from_value(block)
}

/// Reassembles a streamed response into the value the non-streaming endpoint
/// would have returned. Feed it lines, then call [`StreamParser::finish`].
#[derive(Debug, Default)]
pub(super) struct StreamParser {
    out: Response,
    /// Tool arguments arrive as JSON fragments, keyed by event index.
    tool_json: HashMap<i64, String>,
    /// Event index to position in `out.content`.
    block_at: HashMap<i64, usize>,
    done: bool,
}

impl StreamParser {
    /// Consume one line of the stream (without its newline).
    pub(super) fn line(&mut self, line: &[u8]) -> Result<(), AttemptError> {
        let line = String::from_utf8_lossy(line);
        // `event:` lines and blank separators carry nothing we need.
        let Some(payload) = line.strip_prefix("data:") else {
            return Ok(());
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return Ok(());
        }
        let event = decode_event(payload).map_err(|err| {
            AttemptError::permanent(format!("decode stream event: {err} (data: {payload})"))
        })?;
        self.event(event)
    }

    fn event(&mut self, event: StreamEvent) -> Result<(), AttemptError> {
        match event {
            StreamEvent::Error { message } => {
                return Err(AttemptError::transient(format!("anthropic: {message}")));
            }
            StreamEvent::MessageStart { usage } => {
                if let Some(usage) = usage {
                    self.out.usage = usage;
                }
            }
            StreamEvent::ContentBlockStart { index, block } => {
                self.block_at.insert(index, self.out.content.len());
                if block.kind() == BlockKind::ToolUse {
                    self.tool_json.insert(index, String::new());
                }
                self.out.content.push(*block);
            }
            StreamEvent::ContentBlockDelta { index, delta } => {
                let Some(block) = self
                    .block_at
                    .get(&index)
                    .and_then(|at| self.out.content.get_mut(*at))
                else {
                    return Ok(());
                };
                match delta {
                    Delta::Text(text) => block.text.push_str(&text),
                    Delta::InputJson(fragment) => {
                        if let Some(buffer) = self.tool_json.get_mut(&index) {
                            buffer.push_str(&fragment);
                        }
                    }
                    Delta::Other => {}
                }
            }
            StreamEvent::ContentBlockStop { index } => {
                let (Some(at), Some(raw)) = (self.block_at.get(&index), self.tool_json.get(&index))
                else {
                    return Ok(());
                };
                let Some(block) = self.out.content.get_mut(*at) else {
                    return Ok(());
                };
                // An empty buffer means a tool with no arguments, which is valid.
                if !raw.is_empty() {
                    let decoded = parse_tool_input(raw).map_err(|err| {
                        AttemptError::permanent(format!(
                            "decode tool input for {}: {err}",
                            block.name
                        ))
                    })?;
                    if let Some(decoded) = decoded {
                        block
                            .input
                            .get_or_insert_with(Default::default)
                            .extend(decoded);
                    }
                }
            }
            StreamEvent::MessageDelta {
                stop_reason,
                output_tokens,
            } => {
                if !stop_reason.is_empty() {
                    self.out.stop_reason = stop_reason;
                }
                // The final output count only appears here; the input counts
                // from message_start are already correct and must not be
                // overwritten.
                if output_tokens > 0 {
                    self.out.usage.output_tokens = output_tokens;
                }
            }
            StreamEvent::MessageStop => self.done = true,
            StreamEvent::Ignored => {}
        }
        Ok(())
    }

    /// The assembled response, once the stream has ended.
    ///
    /// A connection dropped part-way through ends in a clean EOF, so the
    /// absence of the terminal event is the only signal that the response is
    /// partial. Without this check a truncated stream arrives with no stop
    /// reason, which the agent loop reads as a normal end of turn; silent
    /// truncation is the one failure mode worth being loud about.
    pub(super) fn finish(self) -> Result<Response, AttemptError> {
        if !self.done {
            return Err(AttemptError::transient(INCOMPLETE));
        }
        Ok(self.out)
    }
}

/// Splits a byte stream into lines, like Go's `bufio.Scanner`: `\n` ends a
/// line, one trailing `\r` is dropped, and a final unterminated line counts.
#[derive(Debug, Default)]
struct LineBuffer {
    pending: Vec<u8>,
    scanned: usize,
}

impl LineBuffer {
    fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    /// The next complete line, if one has arrived.
    fn next_line(&mut self) -> Result<Option<Vec<u8>>, AttemptError> {
        let newline = self
            .pending
            .get(self.scanned..)
            .and_then(|rest| rest.iter().position(|b| *b == b'\n'))
            .map(|at| at + self.scanned);
        let Some(newline) = newline else {
            self.scanned = self.pending.len();
            if self.pending.len() >= MAX_STREAM_LINE_BYTES {
                return Err(too_long());
            }
            return Ok(None);
        };
        if newline >= MAX_STREAM_LINE_BYTES {
            return Err(too_long());
        }
        let mut line: Vec<u8> = self.pending.drain(..=newline).collect();
        self.scanned = 0;
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Ok(Some(line))
    }

    /// Whatever is left when the stream ends without a final newline.
    fn rest(&mut self) -> Option<Vec<u8>> {
        self.scanned = 0;
        let mut line = std::mem::take(&mut self.pending);
        if line.is_empty() {
            return None;
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Some(line)
    }
}

fn too_long() -> AttemptError {
    AttemptError::transient("read stream: bufio.Scanner: token too long")
}

/// Consume a live event stream. Events are handled as they arrive, so a
/// reported error or an undecodable event ends the attempt at once rather
/// than when the server closes the connection.
pub(super) async fn read_stream(
    response: &mut reqwest::Response,
    idle: Duration,
) -> Result<Response, AttemptError> {
    let mut parser = StreamParser::default();
    let mut lines = LineBuffer::default();
    loop {
        match retry::read_chunk_idle(response, idle).await {
            Ok(Some(chunk)) => {
                lines.push(&chunk);
                while let Some(line) = lines.next_line()? {
                    parser.line(&line)?;
                }
            }
            Ok(None) => break,
            Err(err) => {
                // Like Go's scanner, a read failure still delivers the
                // unterminated tail as a last line before the error surfaces.
                if let Some(line) = lines.rest() {
                    parser.line(&line)?;
                }
                return Err(err.context("read stream"));
            }
        }
    }
    if let Some(line) = lines.rest() {
        parser.line(&line)?;
    }
    parser.finish()
}

/// Parse a complete stream held in memory.
#[cfg(test)]
pub(super) fn parse_stream(stream: &str) -> Result<Response, AttemptError> {
    let mut parser = StreamParser::default();
    let mut lines = LineBuffer::default();
    // Feed it in awkward pieces so line reassembly is exercised too.
    for piece in stream.as_bytes().chunks(7) {
        lines.push(piece);
        while let Some(line) = lines.next_line()? {
            parser.line(&line)?;
        }
    }
    if let Some(line) = lines.rest() {
        parser.line(&line)?;
    }
    parser.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Go: TestParseStream_AssemblesTextAndToolInput
    #[test]
    fn assembles_text_and_tool_input() {
        let stream = [
            r#"event: message_start"#,
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":11,"cache_read_input_tokens":22}}}"#,
            r#""#,
            r#"event: ping"#,
            r#"data: {"type":"ping"}"#,
            r#""#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#""#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Let me "}}"#,
            r#""#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"look."}}"#,
            r#""#,
            r#"data: {"type":"content_block_stop","index":0}"#,
            r#""#,
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"read_file"}}"#,
            r#""#,
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
            r#""#,
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"a.go\"}"}}"#,
            r#""#,
            r#"data: {"type":"content_block_stop","index":1}"#,
            r#""#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":33}}"#,
            r#""#,
            r#"data: {"type":"message_stop"}"#,
            r#""#,
        ]
        .join("\n");

        let resp = parse_stream(&stream).unwrap();
        assert_eq!(resp.content.len(), 2, "{:?}", resp.content);
        assert_eq!(resp.content[0].text, "Let me look.");
        let tool = &resp.content[1];
        assert_eq!(
            (tool.kind.as_str(), tool.id.as_str(), tool.name.as_str()),
            ("tool_use", "t1", "read_file")
        );
        assert_eq!(tool.input_or_empty()["path"], json!("a.go"));
        assert_eq!(resp.stop_reason, "tool_use");
        assert_eq!(
            resp.usage,
            Usage {
                input_tokens: 11,
                cache_read_tokens: 22,
                output_tokens: 33,
                cache_creation_tokens: 0
            }
        );
    }

    // Go: TestParseStream_ToolWithNoArguments
    #[test]
    fn tool_with_no_arguments() {
        let stream = [
            r#"data: {"type":"message_start","message":{}}"#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"branch"}}"#,
            r#"data: {"type":"content_block_stop","index":0}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"data: {"type":"message_stop"}"#,
            r#""#,
        ]
        .join("\n\n");
        let resp = parse_stream(&stream).unwrap();
        assert_eq!(resp.content.len(), 1);
        assert_eq!(resp.content[0].name, "branch");
        assert!(resp.content[0].input_or_empty().is_empty());
    }

    // Go: TestParseStream_Errors (five cases)
    #[test]
    fn stream_errors() {
        let cases = [
            (
                "mid-stream error event",
                "data: {\"type\":\"message_start\",\"message\":{}}\n\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"overloaded\"}}\n\n",
                AttemptError::transient("anthropic: overloaded"),
            ),
            (
                "truncated before any event",
                "",
                AttemptError::transient("anthropic: stream ended before the response was complete"),
            ),
            (
                "truncated mid-response",
                "data: {\"type\":\"message_start\",\"message\":{}}\n\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"half a th\"}}\n\n",
                AttemptError::transient("anthropic: stream ended before the response was complete"),
            ),
        ];
        for (name, stream, want) in cases {
            assert_eq!(parse_stream(stream).unwrap_err(), want, "{name}");
        }

        // Decode failures are permanent: neo's prefix and suffix are exact,
        // the decoder's own words sit between them.
        let err = parse_stream("data: {not json}\n\n").unwrap_err();
        assert!(!err.is_retryable(), "{err:?}");
        let text = err.to_string();
        assert!(text.starts_with("decode stream event: "), "{text}");
        assert!(text.ends_with(" (data: {not json})"), "{text}");

        let err = parse_stream(
            "data: {\"type\":\"message_start\",\"message\":{}}\n\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"bash\"}}\n\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{oops\"}}\n\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        )
        .unwrap_err();
        assert!(!err.is_retryable(), "{err:?}");
        assert!(
            err.to_string().starts_with("decode tool input for bash: "),
            "{err}"
        );
    }

    // conformance: Anthropic.test_unknown_blocks_and_events_are_tolerated
    #[test]
    fn unknown_blocks_and_events_are_tolerated() {
        let stream = concat!(
            ": keep-alive comment\n\n",
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: future_event\ndata: {\"type\":\"future_event\",\"x\":1}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"Hel\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            "data: [DONE]\n\n",
        );
        let resp = parse_stream(stream).unwrap();
        // The unknown block is kept in the response, as in Go, where the agent
        // loop ignores it; adapters drop it from the next request.
        let kinds: Vec<&str> = resp.content.iter().map(|b| b.kind.as_str()).collect();
        assert_eq!(kinds, ["thinking", "text"]);
        assert_eq!(resp.content[0].kind(), BlockKind::Other);
        assert_eq!(resp.content[1].text, "Hello");
        assert_eq!(resp.stop_reason, "end_turn");
        assert_eq!((resp.usage.input_tokens, resp.usage.output_tokens), (3, 2));
    }

    #[test]
    fn real_api_shapes_decode() {
        // Nulls where the API sends them, CRLF line endings, `data:` without
        // a space, and a tool block that opens with `"input": {}`.
        let stream = concat!(
            "data:{\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"stop_reason\":null,\"usage\":{\"input_tokens\":4,\"output_tokens\":1,\"cache_creation_input_tokens\":null}}}\r\n\r\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"bash\",\"input\":{},\"text\":null}}\r\n\r\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\"}}\r\n\r\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"timeout\\\": 5.0, \\\"command\\\": \\\"ls\\\"}\"}}\r\n\r\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\r\n\r\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":9}}\r\n\r\n",
            "data: {\"type\":\"message_stop\"}",
        );
        let resp = parse_stream(stream).unwrap();
        assert_eq!(resp.stop_reason, "tool_use");
        assert_eq!((resp.usage.input_tokens, resp.usage.output_tokens), (4, 9));
        // Sorted keys, and the integral float re-serialises as Go would.
        assert_eq!(
            serde_json::to_string(&resp.content[0]).unwrap(),
            r#"{"type":"tool_use","id":"t1","name":"bash","input":{"command":"ls","timeout":5}}"#
        );
    }

    #[test]
    fn output_tokens_from_message_start_survive_a_delta_without_usage() {
        let stream = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":4,\"output_tokens\":1}}}\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":0}}\n",
            "data: {\"type\":\"message_stop\"}\n",
        );
        let resp = parse_stream(stream).unwrap();
        assert_eq!(resp.usage.output_tokens, 1);
        assert!(resp.content.is_empty());
    }

    #[test]
    fn wrongly_typed_fields_and_non_object_tool_input_are_permanent_errors() {
        let err = parse_stream("data: {\"type\":\"ping\",\"index\":\"zero\"}\n").unwrap_err();
        assert!(
            matches!(&err, AttemptError::Permanent(m) if m.starts_with("decode stream event: "))
        );
        // A server-tool result block has structured content the neutral block
        // cannot hold; Go fails the same way.
        let err = parse_stream(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"web_search_tool_result\",\"content\":[]}}\n",
        )
        .unwrap_err();
        assert!(
            matches!(&err, AttemptError::Permanent(m) if m.starts_with("decode stream event: "))
        );
        let err = parse_stream(concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"bash\"}}\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"[1]\"}}\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n",
        ))
        .unwrap_err();
        assert!(
            matches!(&err, AttemptError::Permanent(m) if m.starts_with("decode tool input for bash: "))
        );
    }

    #[test]
    fn deltas_for_unknown_indexes_are_ignored() {
        let stream = concat!(
            "data: {\"type\":\"content_block_delta\",\"index\":5,\"delta\":{\"type\":\"text_delta\",\"text\":\"lost\"}}\n",
            "data: {\"type\":\"content_block_stop\",\"index\":5}\n",
            "data: {\"type\":\"content_block_start\",\"index\":0}\n",
            "data: {\"type\":\"message_stop\"}\n",
        );
        assert!(parse_stream(stream).unwrap().content.is_empty());
    }

    #[test]
    fn line_buffer_splits_like_a_scanner() {
        let mut lines = LineBuffer::default();
        lines.push(b"one\r\ntw");
        assert_eq!(lines.next_line().unwrap(), Some(b"one".to_vec()));
        assert_eq!(lines.next_line().unwrap(), None);
        lines.push(b"o\n\nthree");
        assert_eq!(lines.next_line().unwrap(), Some(b"two".to_vec()));
        assert_eq!(lines.next_line().unwrap(), Some(Vec::new()));
        assert_eq!(lines.next_line().unwrap(), None);
        assert_eq!(lines.rest(), Some(b"three".to_vec()));
        assert_eq!(lines.rest(), None);
    }

    #[test]
    fn oversized_lines_are_rejected() {
        let mut lines = LineBuffer::default();
        lines.push(&vec![b'x'; MAX_STREAM_LINE_BYTES - 1]);
        assert_eq!(lines.next_line().unwrap(), None);
        lines.push(b"x");
        let err = lines.next_line().unwrap_err();
        assert_eq!(
            err.to_string(),
            "read stream: bufio.Scanner: token too long"
        );

        let mut lines = LineBuffer::default();
        let mut big = vec![b'x'; MAX_STREAM_LINE_BYTES - 1];
        big.push(b'\n');
        lines.push(&big);
        assert_eq!(
            lines.next_line().unwrap().map(|l| l.len()),
            Some(MAX_STREAM_LINE_BYTES - 1)
        );
    }
}
