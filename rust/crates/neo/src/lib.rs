//! neo: the agent loop, compaction, subagents, the workflow tool and the
//! command line. The binary in `main.rs` only starts the runtime and calls
//! [`cli::execute`].
#![forbid(unsafe_code)]

pub mod agent;
pub mod cli;
pub mod compact;
pub mod subagent;
pub mod tui;
pub mod workflow;

#[cfg(test)]
pub(crate) mod testutil;
