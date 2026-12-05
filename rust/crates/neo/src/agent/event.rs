//! Events the loop reports to its consumer, and the errors a turn can end with.

use std::sync::Arc;

use neo_base::CtxError;
use neo_llm::Input;

use crate::compact;

/// One tool invocation as announced to event consumers. `tool_use_id` is the
/// provider's id and is opaque; the group fields are empty/1/0 for a call that
/// runs on its own.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolCall {
    pub name: String,
    pub args: Input,
    pub tool_use_id: String,
    pub group_id: String,
    pub group_size: usize,
    pub group_pos: usize,
}

/// The ordered, immutable summary announced before a parallel group starts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolCallRef {
    pub id: String,
    pub name: String,
    pub args: Input,
}

/// What the loop tells its consumer. Events are delivered one at a time, in
/// order, from the task driving the turn.
#[derive(Debug, Clone)]
pub enum Event {
    /// Text from a response that calls no tools.
    AssistantText(String),
    /// Text that accompanies tool calls in the same response.
    AssistantCommentary(String),
    /// A run of parallel-safe calls is about to start together.
    ParallelStart {
        group_id: String,
        calls: Vec<ToolCallRef>,
    },
    ToolCall(ToolCall),
    ToolResult {
        call: ToolCall,
        text: String,
        is_error: bool,
    },
    /// A queued user instruction was added to the transcript.
    SteeringApplied(String),
    /// The turn finished normally.
    Done,
    /// The turn failed.
    Error(Error),
    /// The safety fuse on model/tool cycles blew.
    MaxTurnsReached {
        max_turns: usize,
    },
}

/// Why a turn failed.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error("max turns reached")]
    MaxTurns,
    /// The provider reported a stop reason the loop cannot handle safely.
    /// Failing the turn prevents an unrecognised response from silently
    /// re-calling the provider until the turn limit.
    #[error("unexpected provider stop reason {} from {provider}", quote(.reason))]
    UnexpectedStopReason { reason: String, provider: String },
    /// The model's context window is full. The partial response stays in the
    /// transcript.
    #[error("response truncated: model context window exceeded")]
    ContextWindowExceeded,
    /// The model hit its output-token limit with no tool calls to continue on.
    #[error("response truncated: model hit its max output tokens limit")]
    MaxOutputTokens,
    /// The provider said it stopped to call a tool but sent no tool call, so
    /// there is nothing to run and nothing to reply with.
    #[error("provider stopped for a tool call but sent none (from {provider})")]
    MissingToolCall { provider: String },
    #[error("{0}")]
    Provider(Arc<neo_llm::Error>),
    #[error("{0}")]
    Compaction(compact::Error),
    /// The caller's context ended between steps.
    #[error("{0}")]
    Context(#[from] CtxError),
}

impl Error {
    /// The context error behind this failure, wherever it surfaced.
    pub fn context(&self) -> Option<CtxError> {
        match self {
            Error::Context(err) => Some(*err),
            Error::Provider(err) => match err.as_ref() {
                neo_llm::Error::Context(err) => Some(*err),
                neo_llm::Error::Http(_) | neo_llm::Error::Message(_) => None,
            },
            Error::Compaction(err) => err.context,
            Error::MaxTurns
            | Error::UnexpectedStopReason { .. }
            | Error::ContextWindowExceeded
            | Error::MaxOutputTokens
            | Error::MissingToolCall { .. } => None,
        }
    }

    /// Go: `errors.Is(err, context.Canceled)`.
    pub fn is_canceled(&self) -> bool {
        self.context() == Some(CtxError::Canceled)
    }
}

/// A failed turn: the error, plus whatever assistant text was produced before
/// it (trimmed, possibly empty).
#[derive(Debug, Clone, thiserror::Error)]
#[error("{error}")]
pub struct TurnError {
    pub text: String,
    pub error: Error,
}

/// Go's `%q` for the strings a provider can put in a stop reason.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_match_go() {
        assert_eq!(Error::MaxTurns.to_string(), "max turns reached");
        assert_eq!(
            Error::UnexpectedStopReason {
                reason: "new \"x\"".into(),
                provider: "fake".into()
            }
            .to_string(),
            "unexpected provider stop reason \"new \\\"x\\\"\" from fake"
        );
        assert_eq!(
            Error::MissingToolCall {
                provider: "google".into()
            }
            .to_string(),
            "provider stopped for a tool call but sent none (from google)"
        );
        assert_eq!(
            Error::Context(CtxError::DeadlineExceeded).to_string(),
            "context deadline exceeded"
        );
    }

    #[test]
    fn cancellation_is_recognised_through_wrappers() {
        let provider = Error::Provider(Arc::new(neo_llm::Error::Context(CtxError::Canceled)));
        assert!(provider.is_canceled());
        assert!(Error::Context(CtxError::Canceled).is_canceled());
        assert!(!Error::Context(CtxError::DeadlineExceeded).is_canceled());
        assert!(!Error::MaxTurns.is_canceled());
    }
}
