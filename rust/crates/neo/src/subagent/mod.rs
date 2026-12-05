//! Subagent delegation: the `agent` tool. Port of `internal/subagent`.
//!
//! The coordinator writes a self-contained prompt, the supervisor enforces
//! agent and time budgets, and the UI receives events for live progress.
//!
//! Division of labour: agents decide (planning, sequencing, judgment); code
//! constrains (agent count, time) and observes (events, attribution); code
//! never interprets agent outcomes.

mod runner;
mod supervisor;

use std::time::{Duration, SystemTime};

use neo_tools::CallMetadata;

pub use runner::{AgentRunner, SYSTEM_PROMPT};
pub use supervisor::{
    AgentMode, AgentResult, AgentTool, ResultCode, RunError, Runner, Supervisor,
    DYNAMIC_AGENT_TOOLS, INSPECT_AGENT_TOOLS,
};

/// Immutable capabilities for one child run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOptions {
    /// Tool names the child may use; empty means the full coding set.
    pub tools: Vec<String>,
}

/// Enforced by the runtime regardless of what an agent asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Session-wide cap on subagents.
    pub max_agents: usize,
    /// Wall-clock limit per subagent.
    pub max_wall: Duration,
}

impl Default for Budget {
    /// A short leash suitable for supervised runs.
    fn default() -> Self {
        Budget {
            max_agents: 20,
            max_wall: Duration::from_secs(15 * 60),
        }
    }
}

/// Lifecycle kinds frame each node: `Start` when it registers, then `Done`
/// (completed) or `Fail` (errored, timed out, denied) exactly once at the end.
/// Everything in between is status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentEventKind {
    Start,
    Tool,
    Text,
    Error,
    Usage,
    Done,
    Fail,
}

impl AgentEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentEventKind::Start => "start",
            AgentEventKind::Tool => "tool",
            AgentEventKind::Text => "text",
            AgentEventKind::Error => "error",
            AgentEventKind::Usage => "usage",
            AgentEventKind::Done => "done",
            AgentEventKind::Fail => "fail",
        }
    }
}

/// One observation from a running agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEvent {
    pub kind: AgentEventKind,
    pub body: String,
}

impl AgentEvent {
    pub fn new(kind: AgentEventKind, body: impl Into<String>) -> Self {
        AgentEvent {
            kind,
            body: body.into(),
        }
    }
}

/// An agent event tagged with the execution that produced it.
#[derive(Debug, Clone)]
pub struct Event {
    pub generation: u64,
    pub at: SystemTime,
    pub node: u64,
    /// The clipped prompt, for display.
    pub task: String,
    pub call: CallMetadata,
    pub ev: AgentEvent,
}

/// One subagent execution.
#[derive(Debug, Clone)]
pub struct Node {
    pub id: u64,
    /// Clipped, for the UI.
    pub task: String,
    pub call: CallMetadata,
    pub generation: u64,
}

/// The first line of `s`, truncated to at most `n` characters.
pub(crate) fn clip(s: &str, n: usize) -> String {
    let line = s.split('\n').next().unwrap_or_default();
    if line.chars().count() > n {
        let mut out: String = line.chars().take(n.saturating_sub(1)).collect();
        out.push('…');
        return out;
    }
    line.to_string()
}

#[cfg(test)]
mod tests {
    use super::clip;

    #[test]
    fn clip_keeps_the_first_line_and_bounds_it() {
        assert_eq!(clip("review\nmore", 60), "review");
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(clip("abcd", 4), "abcd");
        assert_eq!(clip("ééééé", 3), "éé…");
    }
}
