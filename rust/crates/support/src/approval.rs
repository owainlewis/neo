//! The literal matcher behind `tool_approvals`. Port of `internal/approval`.
//!
//! Rules are user preferences for interactive friction, not a security policy.

use serde_json::{Map, Value};

/// Reports whether an interactive tool call needs user confirmation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Matcher {
    rules: Vec<String>,
}

impl Matcher {
    /// Build a matcher from rules (the caller's list is copied).
    pub fn new<I, S>(rules: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Matcher {
            rules: rules.into_iter().map(Into::into).collect(),
        }
    }

    /// True when a rule equals the tool name, or when the tool is `bash` and
    /// its `command` argument (leading whitespace ignored) starts with a rule
    /// followed by whitespace or the end of the command.
    pub fn requires(&self, tool: &str, args: &Map<String, Value>) -> bool {
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim_start();
        self.rules
            .iter()
            .any(|rule| rule == tool || (tool == "bash" && has_command_prefix(command, rule)))
    }
}

fn has_command_prefix(command: &str, prefix: &str) -> bool {
    match command.strip_prefix(prefix) {
        Some("") => true,
        Some(rest) => rest.chars().next().is_some_and(char::is_whitespace),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(v: Value) -> Map<String, Value> {
        match v {
            Value::Object(m) => m,
            _ => Map::new(),
        }
    }

    // Go: TestMatcherRequiresToolOrBashPrefix
    #[test]
    fn requires_tool_or_bash_prefix() {
        let matcher = Matcher::new(["write_file", "git", "rm -rf"]);
        let cases = [
            ("exact tool", "write_file", json!({}), true),
            ("other tool", "read_file", json!({}), false),
            (
                "bash prefix",
                "bash",
                json!({"command": "git status"}),
                true,
            ),
            (
                "leading whitespace",
                "bash",
                json!({"command": "\t rm -rf build"}),
                true,
            ),
            ("exact command", "bash", json!({"command": "git"}), true),
            (
                "token boundary",
                "bash",
                json!({"command": "github status"}),
                false,
            ),
            (
                "case sensitive",
                "bash",
                json!({"command": "Git status"}),
                false,
            ),
            (
                "not at command start",
                "bash",
                json!({"command": "cd repo && git status"}),
                false,
            ),
            ("non-string command", "bash", json!({"command": 7}), false),
            (
                "command on another tool",
                "read_file",
                json!({"command": "git status"}),
                false,
            ),
        ];
        for (name, tool, input, want) in cases {
            assert_eq!(matcher.requires(tool, &args(input)), want, "{name}");
        }
    }

    // Go: TestMatcherCopiesRules
    #[test]
    fn copies_rules() {
        let mut rules = ["git".to_string()];
        let matcher = Matcher::new(rules.iter().cloned());
        rules[0] = "rm".to_string();
        assert!(matcher.requires("bash", &args(json!({"command": "git status"}))));
    }

    #[test]
    fn empty_matcher_requires_nothing() {
        let matcher = Matcher::default();
        assert!(!matcher.requires("bash", &args(json!({"command": "git push"}))));
        assert!(!matcher.requires("write_file", &Map::new()));
    }
}
