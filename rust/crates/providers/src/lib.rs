//! LLM provider adapters and the retry/backoff transport they share.
//!
//! Port of the Go packages under `internal/llm`:
//!
//! - [`retry`]: attempt loop, backoff, `Retry-After`, transport deadlines.
//! - [`anthropic`]: Messages API over SSE.
//! - [`openai`]: Responses API (API key) and the ChatGPT/Codex subscription backend.
//! - [`chatcompletions`] and [`openrouter`]: OpenAI-compatible Chat Completions.
//! - [`google`]: Gemini `generateContent`.
//!
//! Every client implements [`neo_llm::Provider`]. Adapters own HTTP transport,
//! wire conversion and retry; they never execute tools or keep a transcript.
#![forbid(unsafe_code)]

pub mod anthropic;
pub mod chatcompletions;
pub mod google;
mod jsonx;
pub mod openai;
pub mod openrouter;
pub mod retry;

#[cfg(test)]
mod testserver;
