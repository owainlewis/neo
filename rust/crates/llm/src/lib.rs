//! Provider-neutral LLM types, provider adapters and retry.
//!
//! Port of the Go `internal/llm` tree. The root module has no network
//! transport; each provider lives in its own module and never executes tools
//! or owns a transcript.
#![forbid(unsafe_code)]

mod types;

pub use types::*;
