//! Transcript compaction. Port of `internal/compact`.
//!
//! A [`Compactor`] is consulted before every provider call. It either leaves
//! the transcript alone or replaces its oldest part with a summary, cutting
//! only where no `tool_result` is separated from its `tool_use`.

mod summarize;

use std::collections::BTreeMap;

use neo_base::{BoxFuture, Ctx, CtxError};
use neo_llm::{BlockKind, Message, Role, Usage};

pub use summarize::{
    estimate_tokens, trigger_tokens_for_context_window, Summarizer, DEFAULT_CONTEXT_WINDOW_TOKENS,
    DEFAULT_KEEP_RECENT, SUMMARY_INSTRUCTION, SUMMARY_PREAMBLE, SUMMARY_SYSTEM,
};

/// What a compaction attempt decided.
#[derive(Debug, Clone, PartialEq)]
pub enum Compaction {
    /// The transcript still fits (or has no safe place to cut); keep it as is.
    Unchanged,
    /// The transcript was rewritten. `usage` is what the summary request cost.
    Replaced {
        messages: Vec<Message>,
        usage: Usage,
    },
}

impl Compaction {
    /// Provider usage spent producing this result.
    pub fn usage(&self) -> Usage {
        match self {
            Compaction::Unchanged => Usage::default(),
            Compaction::Replaced { usage, .. } => *usage,
        }
    }
}

/// A failed compaction. `usage` can be non-zero: a provider response is
/// billable even when its summary is unusable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    pub message: String,
    pub usage: Usage,
    /// Set when the failure is the caller's context ending.
    pub context: Option<CtxError>,
}

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Error {
            message: message.into(),
            usage: Usage::default(),
            context: None,
        }
    }
}

pub trait Compactor: Send + Sync {
    /// Trim `messages` when the transcript no longer fits. `prompt_tokens` is
    /// what the provider reported for the previous request, or 0 before any
    /// response has landed.
    fn compact<'a>(
        &'a self,
        ctx: &'a Ctx,
        messages: &'a [Message],
        prompt_tokens: u64,
    ) -> BoxFuture<'a, Result<Compaction, Error>>;
}

/// A compactor that never changes the transcript.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoCompaction;

impl Compactor for NoCompaction {
    fn compact<'a>(
        &'a self,
        _ctx: &'a Ctx,
        _messages: &'a [Message],
        _prompt_tokens: u64,
    ) -> BoxFuture<'a, Result<Compaction, Error>> {
        Box::pin(async { Ok(Compaction::Unchanged) })
    }
}

/// Walk backward from `desired` to either a fresh user turn or the end of a
/// completed tool-use exchange. Splitting at either boundary keeps every
/// retained `tool_result` paired with its preceding `tool_use`.
pub fn safe_split_point(messages: &[Message], desired: usize) -> usize {
    if desired == 0 {
        return 0;
    }
    if desired >= messages.len() {
        return messages.len();
    }
    for i in (1..=desired).rev() {
        if messages[i].role == Role::User && !has_tool_result(&messages[i]) {
            return i;
        }
        if completed_tool_exchange_before(messages, i) {
            return i;
        }
    }
    0
}

fn completed_tool_exchange_before(messages: &[Message], split: usize) -> bool {
    if split < 2 {
        return false;
    }
    let uses = &messages[split - 2];
    let results = &messages[split - 1];
    if uses.role != Role::Assistant || results.role != Role::User {
        return false;
    }
    let mut pending: BTreeMap<&str, usize> = BTreeMap::new();
    for block in &uses.content {
        if block.kind() == BlockKind::ToolUse {
            *pending.entry(block.id.as_str()).or_default() += 1;
        }
    }
    if pending.is_empty() {
        return false;
    }
    let mut matched = 0usize;
    for block in &results.content {
        if block.kind() != BlockKind::ToolResult {
            continue;
        }
        match pending.get_mut(block.tool_use_id.as_str()) {
            Some(count) if *count > 0 => {
                *count -= 1;
                matched += 1;
            }
            _ => return false,
        }
    }
    matched > 0 && pending.values().all(|count| *count == 0)
}

pub(crate) fn has_tool_result(message: &Message) -> bool {
    message
        .content
        .iter()
        .any(|block| block.kind() == BlockKind::ToolResult)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use neo_llm::ContentBlock;

    pub(crate) fn user_text(s: &str) -> Message {
        Message::user_text(s)
    }

    pub(crate) fn assistant_text(s: &str) -> Message {
        Message::new(Role::Assistant, vec![ContentBlock::text(s)])
    }

    pub(crate) fn assistant_tool(id: &str) -> Message {
        Message::new(
            Role::Assistant,
            vec![ContentBlock {
                kind: "tool_use".into(),
                id: id.into(),
                ..Default::default()
            }],
        )
    }

    pub(crate) fn user_tool_result(id: &str) -> Message {
        Message::new(Role::User, vec![ContentBlock::tool_result(id, "", false)])
    }

    // Go: TestNoCompactionPreservesMessages
    #[tokio::test]
    async fn no_compaction_preserves_messages() {
        let msgs = vec![user_text("hi")];
        let result = NoCompaction
            .compact(&Ctx::background(), &msgs, 0)
            .await
            .unwrap();
        assert_eq!(result, Compaction::Unchanged);
        assert_eq!(result.usage(), Usage::default());
    }

    // Go: TestSafeSplitPointAvoidsToolResults
    #[test]
    fn safe_split_point_avoids_tool_results() {
        let msgs = vec![
            user_text("first"),
            assistant_tool("t1"),
            user_tool_result("t1"),
            user_text("second"),
            assistant_text("done"),
        ];
        assert_eq!(safe_split_point(&msgs, 2), 0);
        assert_eq!(safe_split_point(&msgs, 3), 3);
        assert_eq!(safe_split_point(&msgs, 4), 3);
    }

    // Go: TestSafeSplitPointRequiresCompleteToolExchange
    #[test]
    fn safe_split_point_requires_complete_tool_exchange() {
        let two_uses = Message::new(
            Role::Assistant,
            vec![
                ContentBlock {
                    kind: "tool_use".into(),
                    id: "t1".into(),
                    ..Default::default()
                },
                ContentBlock {
                    kind: "tool_use".into(),
                    id: "t2".into(),
                    ..Default::default()
                },
            ],
        );
        let msgs = vec![
            user_text("first"),
            two_uses,
            user_tool_result("t1"),
            assistant_text("next"),
        ];
        assert_eq!(safe_split_point(&msgs, 3), 0);
    }

    #[test]
    fn safe_split_point_clamps_to_the_ends() {
        let msgs = vec![user_text("a"), assistant_text("b")];
        assert_eq!(safe_split_point(&msgs, 0), 0);
        assert_eq!(safe_split_point(&msgs, 9), 2);
    }
}
