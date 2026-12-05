//! Provider-neutral LLM types: requests, responses, messages, content blocks,
//! usage, the [`Provider`] trait and the provider error type.
//!
//! Port of the Go `internal/llm` root package. Like it, this crate has no
//! network transport: the adapters live in `neo-providers`.
#![forbid(unsafe_code)]

mod types;

pub use types::*;
