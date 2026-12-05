//! Summarising compactor. Port of `internal/compact/summarize.go`.

use std::sync::Arc;

use neo_base::{BoxFuture, Ctx};
use neo_llm::{BlockKind, ContentBlock, Message, Provider, Request, Usage};

use super::{has_tool_result, safe_split_point, Compaction, Compactor, Error};

/// The context window default is intentionally conservative for modern coding
/// models; users on larger-context models override it in config.
pub const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 200_000;
pub const DEFAULT_KEEP_RECENT: usize = 20;

/// Compaction runs once the transcript reaches 70% of the context window.
const TRIGGER_PERCENT: u64 = 70;

pub const SUMMARY_SYSTEM: &str = include_str!("summary_system.txt");

pub const SUMMARY_INSTRUCTION: &str =
    "Summarize the conversation above following your instructions. Reply with only the summary.";

pub const SUMMARY_PREAMBLE: &str =
    "[Earlier conversation was compacted to fit the context window. Summary of what happened so far:]\n\n";

/// Compacts long transcripts by asking the provider to summarize the oldest
/// turns, replacing them with a single user message that carries the summary.
/// The most recent messages are kept verbatim, cut at a safe split point so no
/// `tool_result` loses its `tool_use`.
#[derive(Clone)]
pub struct Summarizer {
    pub provider: Arc<dyn Provider>,
    pub model: String,
    /// Transcript size at which compaction runs; 0 means the default
    /// (`trigger_tokens_for_context_window(DEFAULT_CONTEXT_WINDOW_TOKENS)`).
    pub trigger_tokens: u64,
    /// Trailing messages preserved verbatim; 0 means [`DEFAULT_KEEP_RECENT`].
    pub keep_recent: usize,
}

impl Summarizer {
    /// A summarizer with default thresholds.
    pub fn new(provider: Arc<dyn Provider>, model: impl Into<String>) -> Self {
        Summarizer {
            provider,
            model: model.into(),
            trigger_tokens: 0,
            keep_recent: 0,
        }
    }

    /// A summarizer whose trigger is derived from an optional context-window
    /// override. A non-positive override keeps [`Summarizer::new`]'s defaults.
    pub fn for_context_window(
        provider: Arc<dyn Provider>,
        model: impl Into<String>,
        context_window_tokens: i64,
    ) -> Self {
        let mut s = Summarizer::new(provider, model);
        if let Ok(tokens @ 1..) = u64::try_from(context_window_tokens) {
            s.trigger_tokens = trigger_tokens_for_context_window(tokens);
        }
        s
    }

    /// Ask the provider for a summary of `head`. A head ending before a fresh
    /// user turn gets a user instruction. A head ending in a completed tool
    /// exchange gets the instruction through the system prompt so its role
    /// sequence remains provider-valid.
    async fn summarize(&self, ctx: &Ctx, head: &[Message]) -> Result<(String, Usage), Error> {
        let mut messages = head.to_vec();
        let mut system = SUMMARY_SYSTEM.to_string();
        if head.last().is_some_and(has_tool_result) {
            system.push_str("\n\n");
            system.push_str(SUMMARY_INSTRUCTION);
        } else {
            messages.push(Message::user_text(SUMMARY_INSTRUCTION));
        }
        let request = Request {
            model: self.model.clone(),
            system,
            messages,
            ..Default::default()
        };
        let response = self
            .provider
            .complete(ctx, request)
            .await
            .map_err(|err| Error {
                message: format!("compact transcript: {err}"),
                usage: Usage::default(),
                context: match err {
                    neo_llm::Error::Context(ctx_err) => Some(ctx_err),
                    neo_llm::Error::Http(_) | neo_llm::Error::Message(_) => None,
                },
            })?;
        let text: String = response
            .content
            .iter()
            .filter(|block| block.kind() == BlockKind::Text)
            .map(|block| block.text.as_str())
            .collect();
        let text = text.trim();
        if text.is_empty() {
            return Err(Error {
                message: "compact transcript: summarization returned no text".to_string(),
                usage: response.usage,
                context: None,
            });
        }
        Ok((text.to_string(), response.usage))
    }
}

impl Compactor for Summarizer {
    fn compact<'a>(
        &'a self,
        ctx: &'a Ctx,
        messages: &'a [Message],
        prompt_tokens: u64,
    ) -> BoxFuture<'a, Result<Compaction, Error>> {
        Box::pin(async move {
            let trigger = if self.trigger_tokens == 0 {
                trigger_tokens_for_context_window(DEFAULT_CONTEXT_WINDOW_TOKENS)
            } else {
                self.trigger_tokens
            };
            let keep = if self.keep_recent == 0 {
                DEFAULT_KEEP_RECENT
            } else {
                self.keep_recent
            };
            // Nothing observed yet: fall back to the estimate for the first turn.
            let size = if prompt_tokens == 0 {
                estimate_tokens(messages)
            } else {
                prompt_tokens
            };
            if messages.len() <= keep || size < trigger {
                return Ok(Compaction::Unchanged);
            }
            let split = safe_split_point(messages, messages.len() - keep);
            if split == 0 {
                // No safe boundary to cut at; leave the transcript alone rather
                // than risk orphaning a tool_result.
                return Ok(Compaction::Unchanged);
            }
            let (summary, usage) = self.summarize(ctx, &messages[..split]).await?;
            let mut out = Vec::with_capacity(messages.len() - split + 1);
            out.push(Message::user_text(format!("{SUMMARY_PREAMBLE}{summary}")));
            out.extend_from_slice(&messages[split..]);
            Ok(Compaction::Replaced {
                messages: out,
                usage,
            })
        })
    }
}

/// The transcript size at which compaction should run for a context window.
/// Zero means the default window.
pub fn trigger_tokens_for_context_window(context_window_tokens: u64) -> u64 {
    let window = if context_window_tokens == 0 {
        DEFAULT_CONTEXT_WINDOW_TOKENS
    } else {
        context_window_tokens
    };
    // Go computes int(float64(window) * 0.70); the float form is kept so odd
    // window sizes truncate identically.
    go_trigger(window)
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn go_trigger(window: u64) -> u64 {
    (window as f64 * (TRIGGER_PERCENT as f64 / 100.0)) as u64
}

/// Approximate the token count of a transcript at ~4 characters per token.
/// Only used before the first provider response; it undercounts because it
/// cannot see the system prompt or the tool definitions sent alongside.
pub fn estimate_tokens(messages: &[Message]) -> u64 {
    let mut chars = 0usize;
    for message in messages {
        for block in &message.content {
            chars += block_chars(block);
        }
    }
    (chars / 4) as u64
}

fn block_chars(block: &ContentBlock) -> usize {
    let mut chars = block.text.len() + block.content.len();
    if let Some(raw) = &block.raw {
        chars += raw.get().len();
    }
    if let Some(input) = block.input.as_ref().filter(|input| !input.is_empty()) {
        if let Ok(json) = serde_json::to_string(input) {
            chars += json.len();
        }
    }
    if let Some(source) = &block.source {
        chars += source.data.len();
    }
    chars
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compact::tests::{assistant_text, assistant_tool, user_text, user_tool_result};
    use crate::testutil::{text, FakeProvider};
    use neo_llm::Role;

    /// n alternating user/assistant messages, each ~400 chars (~100 estimated tokens).
    fn turns(n: usize) -> Vec<Message> {
        let filler = "x".repeat(400);
        (0..n)
            .map(|i| {
                if i % 2 == 0 {
                    user_text(&filler)
                } else {
                    assistant_text(&filler)
                }
            })
            .collect()
    }

    fn summarizer(prov: &Arc<FakeProvider>, trigger: u64, keep: usize) -> Summarizer {
        Summarizer {
            provider: prov.clone(),
            model: "m".into(),
            trigger_tokens: trigger,
            keep_recent: keep,
        }
    }

    fn replaced(result: Compaction) -> (Vec<Message>, Usage) {
        match result {
            Compaction::Replaced { messages, usage } => (messages, usage),
            Compaction::Unchanged => panic!("transcript was not compacted"),
        }
    }

    // Go: TestSummarizer_BelowTriggerIsNoOp
    #[tokio::test]
    async fn below_trigger_is_no_op() {
        let prov = FakeProvider::new(vec![]);
        let s = summarizer(&prov, 1_000_000, 2);
        let result = s
            .compact(&Ctx::background(), &turns(10), 0)
            .await
            .unwrap();
        assert_eq!(result, Compaction::Unchanged);
        assert_eq!(result.usage(), Usage::default());
        assert_eq!(prov.calls().len(), 0);
    }

    // Go: TestTriggerTokensForContextWindow
    #[test]
    fn trigger_tokens() {
        assert_eq!(trigger_tokens_for_context_window(200_000), 140_000);
        assert_eq!(trigger_tokens_for_context_window(0), 140_000);
        assert_eq!(trigger_tokens_for_context_window(100), 70);
        assert_eq!(trigger_tokens_for_context_window(1_000_000), 700_000);
    }

    // Go: TestNewSummarizerForContextWindow
    #[test]
    fn new_summarizer_for_context_window() {
        let prov = FakeProvider::new(vec![]);
        let overridden = Summarizer::for_context_window(prov.clone(), "configured", 1_000_000);
        assert_eq!(overridden.model, "configured");
        assert_eq!(overridden.trigger_tokens, 700_000);
        let defaulted = Summarizer::for_context_window(prov.clone(), "default", 0);
        assert_eq!(defaulted.model, "default");
        assert_eq!(defaulted.trigger_tokens, 0);
        assert_eq!(
            Summarizer::for_context_window(prov, "negative", -5).trigger_tokens,
            0
        );
    }

    // Go: TestSummarizer_CompactsOldTurnsIntoSummary
    #[tokio::test]
    async fn compacts_old_turns_into_summary() {
        let mut summary = text("the summary");
        summary.usage = Usage {
            input_tokens: 11,
            output_tokens: 12,
            cache_creation_tokens: 13,
            cache_read_tokens: 14,
        };
        let want_usage = summary.usage;
        let prov = FakeProvider::new(vec![summary]);
        let s = summarizer(&prov, 1, 4);
        let msgs = turns(12);
        let (out, usage) = replaced(s.compact(&Ctx::background(), &msgs, 0).await.unwrap());
        assert_eq!(usage, want_usage);

        // The split lands on the user turn at index 8: one summary message plus
        // the kept tail.
        assert_eq!(out.len(), 5);
        assert_eq!(out[0].role, Role::User);
        assert_eq!(
            out[0].content[0].text,
            format!("{SUMMARY_PREAMBLE}the summary")
        );
        assert_eq!(&out[1..], &msgs[8..]);

        // The summary request carries the head plus a final user instruction.
        let calls = prov.calls();
        assert_eq!(calls.len(), 1);
        let req = &calls[0];
        assert_eq!(req.messages.len(), 9);
        let last = &req.messages[8];
        assert_eq!(last.role, Role::User);
        assert_eq!(last.content[0].text, SUMMARY_INSTRUCTION);
        assert_eq!(req.system, SUMMARY_SYSTEM);
        assert!(req.tools.is_empty() && req.system_blocks.is_empty());
    }

    // Go: TestSummarizer_CompactsCompletedToolExchange
    #[tokio::test]
    async fn compacts_completed_tool_exchange() {
        let prov = FakeProvider::new(vec![text("tool summary")]);
        let s = summarizer(&prov, 1, 2);
        let msgs = vec![
            user_text(&"x".repeat(400)),
            assistant_tool("t1"),
            user_tool_result("t1"),
            assistant_text(&"y".repeat(400)),
            user_text("continue"),
        ];
        let (out, _) = replaced(s.compact(&Ctx::background(), &msgs, 0).await.unwrap());
        assert_eq!(out.len(), 3);
        assert!(out[0].content[0].text.contains("tool summary"));
        let calls = prov.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].messages.len(), 3);
        assert_eq!(calls[0].messages[2].content[0].kind, "tool_result");
        assert_eq!(
            calls[0].system,
            format!("{SUMMARY_SYSTEM}\n\n{SUMMARY_INSTRUCTION}")
        );
    }

    // Go: TestSummarizer_ProviderErrorPropagates
    #[tokio::test]
    async fn provider_error_propagates() {
        let prov = FakeProvider::new(vec![]);
        let s = summarizer(&prov, 1, 2);
        let err = s
            .compact(&Ctx::background(), &turns(10), 0)
            .await
            .unwrap_err();
        assert_eq!(err.usage, Usage::default());
        assert_eq!(
            err.to_string(),
            "compact transcript: fake: no scripted response for call 1"
        );
    }

    // Go: TestSummarizer_NoSafeSplitLeavesTranscriptAlone
    #[tokio::test]
    async fn no_safe_split_leaves_transcript_alone() {
        let prov = FakeProvider::new(vec![]);
        let s = summarizer(&prov, 1, 1);
        let filler = "x".repeat(400);
        let msgs = vec![
            Message::new(
                Role::User,
                vec![ContentBlock::tool_result("t1", filler.clone(), false)],
            ),
            assistant_text(&filler),
        ];
        let result = s.compact(&Ctx::background(), &msgs, 0).await.unwrap();
        assert_eq!(result, Compaction::Unchanged);
        assert_eq!(prov.calls().len(), 0);
    }

    // Go: TestSummarizer_EmptySummaryIsAnError
    #[tokio::test]
    async fn empty_summary_is_an_error() {
        let mut response = text("");
        response.usage = Usage {
            input_tokens: 21,
            output_tokens: 1,
            ..Default::default()
        };
        let want = response.usage;
        let prov = FakeProvider::new(vec![response]);
        let s = summarizer(&prov, 1, 2);
        let err = s
            .compact(&Ctx::background(), &turns(10), 0)
            .await
            .unwrap_err();
        assert_eq!(err.usage, want);
        assert_eq!(
            err.to_string(),
            "compact transcript: summarization returned no text"
        );
    }

    // Go: TestSummarizer_UsesReportedPromptSizeOverEstimate
    #[tokio::test]
    async fn uses_reported_prompt_size_over_estimate() {
        let messages: Vec<Message> = (0..DEFAULT_KEEP_RECENT + 2)
            .map(|i| {
                if i % 2 == 1 {
                    assistant_text("short")
                } else {
                    user_text("short")
                }
            })
            .collect();
        let prov = FakeProvider::new(vec![text("a summary")]);
        let s = Summarizer {
            provider: prov,
            model: String::new(),
            trigger_tokens: 1000,
            keep_recent: 0,
        };
        // The estimate for this transcript is tiny, so nothing happens without
        // a reported size.
        let got = s.compact(&Ctx::background(), &messages, 0).await.unwrap();
        assert_eq!(got, Compaction::Unchanged);
        // The provider reporting a prompt over the trigger does compact it.
        let (out, _) = replaced(
            s.compact(&Ctx::background(), &messages, 2000)
                .await
                .unwrap(),
        );
        assert!(out.len() < messages.len());
        assert!(out[0].content[0].text.contains("a summary"));
    }

    #[test]
    fn estimate_counts_text_content_input_raw_and_image_data() {
        let mut input = neo_llm::Input::new();
        input.insert("k".into(), serde_json::Value::String("v".into()));
        let block = ContentBlock {
            kind: "tool_use".into(),
            text: "abcd".into(),
            content: "efgh".into(),
            input: Some(input), // {"k":"v"} = 9 bytes
            source: Some(neo_llm::ImageSource {
                kind: "base64".into(),
                media_type: "image/png".into(),
                data: "123".into(),
            }),
            ..Default::default()
        };
        let msgs = vec![Message::new(Role::User, vec![block])];
        assert_eq!(estimate_tokens(&msgs), (4 + 4 + 9 + 3) / 4);
    }
}
