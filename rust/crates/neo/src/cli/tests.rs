//! Port of `cmd/neo/cli_test.go`: the dispatcher driven through injected
//! streams.

use std::path::Path;
use std::sync::{Arc, Mutex};

use super::io::testing::{buffered, piped};
use super::*;
use crate::testutil::ENV_LOCK;

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

/// A temporary HOME and working directory, restored when dropped.
struct Sandbox {
    _guard: std::sync::MutexGuard<'static, ()>,
    previous: std::path::PathBuf,
    root: tempfile::TempDir,
    _home: tempfile::TempDir,
}

impl Sandbox {
    fn new(neo_yaml: Option<&str>) -> Self {
        let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        if let Some(yaml) = neo_yaml {
            std::fs::write(root.path().join("neo.yaml"), yaml).unwrap();
        }
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(root.path()).unwrap();
        std::env::set_var("HOME", home.path());
        std::env::remove_var("PWD");
        for key in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "OPENROUTER_API_KEY",
            "GOOGLE_API_KEY",
        ] {
            std::env::remove_var(key);
        }
        Sandbox {
            _guard: guard,
            previous,
            root,
            _home: home,
        }
    }

    fn broken_config() -> Self {
        Sandbox::new(Some("permissions: [invalid\n"))
    }

    fn root(&self) -> &Path {
        self.root.path()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.previous);
    }
}

// Go: TestRunDispatchesHelpAndVersionToInjectedOutput, TestPrintVersion
#[tokio::test]
async fn dispatches_help_and_version_to_injected_output() {
    for form in ["help", "--help", "-h"] {
        let (streams, out, err) = buffered();
        assert_eq!(run(args(&[form]), streams).await, 0);
        assert_eq!(out.text(), format!("{USAGE_TEXT}\n"));
        assert_eq!(err.text(), "");
    }
    for form in ["version", "--version", "-v"] {
        let (streams, out, err) = buffered();
        assert_eq!(run(args(&[form]), streams).await, 0);
        assert_eq!(out.text(), format!("neo version {VERSION}\n"));
        assert_eq!(err.text(), "");
    }
}

// Go: TestUsageDocumentsGoogleProvider, TestUsageDocumentsVersionAliases
#[test]
fn usage_documents_providers_and_version_aliases() {
    for want in [
        "\"google\"",
        "GOOGLE_API_KEY",
        "  neo version        Show the Neo version (also -v, --version)",
        "USAGE:\n  neo                Interactive chat mode (default)",
        "  Reads neo.yaml (cwd) → ~/.neo/config.yaml → embedded defaults.",
        "  Options: --timeout <duration>, --json",
    ] {
        assert!(USAGE_TEXT.contains(want), "usage is missing {want:?}");
    }
    assert!(USAGE_TEXT.ends_with("stdin to a prompt argument."));
    assert!(!VERSION.is_empty() && !VERSION.contains(char::is_whitespace));
}

// Go: TestRunUnknownCommandReturnsUsageError
#[tokio::test]
async fn unknown_command_returns_usage_error() {
    let (streams, out, err) = buffered();
    assert_eq!(run(args(&["wat"]), streams).await, 2);
    assert_eq!(err.text(), "unknown command: wat\n");
    assert!(out.text().contains("USAGE:"));
}

// Go: TestRunReportsConfigurationFailure
#[tokio::test]
async fn reports_configuration_failure() {
    let _sandbox = Sandbox::broken_config();
    for command in [&["chat"][..], &[], &["run", "hi"]] {
        let (streams, out, err) = buffered();
        assert_eq!(run(args(command), streams).await, 1, "{command:?}");
        assert!(
            err.text().starts_with("config: neo.yaml: "),
            "{}",
            err.text()
        );
        assert_eq!(out.text(), "");
    }
}

// Go: TestRunHeadlessReportsArgumentAndProviderFailures
#[tokio::test]
async fn headless_reports_argument_and_provider_failures() {
    let (streams, out, err) = buffered();
    assert_eq!(run(args(&["run", "--json"]), streams).await, 2);
    assert_eq!(
        err.text(),
        "neo run: missing prompt\nusage: neo run [--json] [--timeout 10m] <prompt> [-]\n"
    );
    assert_eq!(out.text(), "");

    let _sandbox = Sandbox::new(Some("provider: invalid\nmodel: test\n"));
    let (mut streams, out, err) = buffered();
    streams.stdin = piped("hello");
    assert_eq!(run(args(&["run"]), streams).await, 1);
    assert_eq!(
        err.text(),
        "unknown provider \"invalid\" (expected \"anthropic\", \"openai\", \"openrouter\", or \"google\")\n"
    );
    assert_eq!(out.text(), "");

    // The same failure as JSON keeps the configured provider and model.
    let (streams, out, err) = buffered();
    assert_eq!(run(args(&["run", "--json", "hello"]), streams).await, 1);
    assert_eq!(err.text(), "");
    let result: serde_json::Value = serde_json::from_str(&out.text()).unwrap();
    assert_eq!(result["ok"], false);
    assert_eq!(result["provider"], "invalid");
    assert_eq!(result["model"], "test");
    assert_eq!(result["tool_calls"], 0);
    assert!(result.get("final").is_none());
}

#[tokio::test]
async fn missing_credentials_and_unknown_agents_fail_before_any_request() {
    let sandbox = Sandbox::new(Some("provider: anthropic\n"));
    let (streams, _, err) = buffered();
    assert_eq!(run(args(&["run", "hi"]), streams).await, 1);
    assert!(err.text().starts_with("ANTHROPIC_API_KEY is not set. "));

    std::env::set_var("ANTHROPIC_API_KEY", "test-key");
    let (streams, out, err) = buffered();
    let code = run(args(&["run", "--json", "--agent", "ghost", "hi"]), streams).await;
    assert_eq!(code, 1);
    assert!(
        err.text().starts_with("agent \"ghost\" not found"),
        "{}",
        err.text()
    );
    assert_eq!(out.text(), "");

    // Interactive commands validate the same things, then stop: this build has
    // no UI. Nothing is written to the session store.
    for command in [&["chat"][..], &[], &["--agent", "ghost"]] {
        let (streams, out, err) = buffered();
        assert_eq!(run(args(command), streams).await, 1);
        assert_eq!(out.text(), "");
        assert_eq!(err.text().lines().count(), 1);
        if command.contains(&"ghost") {
            assert!(err.text().starts_with("agent \"ghost\" not found"));
        } else {
            assert!(err.text().contains("interactive UI is not available"));
        }
    }
    std::env::remove_var("ANTHROPIC_API_KEY");
    assert!(!sandbox.root().join(".neo").exists());
    assert!(!std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap()
        .join(".neo")
        .exists());
}

// Go: TestRunDoctorReturnsFailureStatusThroughDispatcher
#[tokio::test]
async fn doctor_returns_failure_status_through_dispatcher() {
    let _sandbox = Sandbox::broken_config();
    let (streams, out, err) = buffered();
    assert_eq!(run(args(&["doctor"]), streams).await, 1);
    let text = out.text();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("STATUS  CHECK        DETAIL"));
    assert!(lines
        .next()
        .unwrap()
        .starts_with("fail    config       neo.yaml: "));
    assert_eq!(
        lines.next(),
        Some("warn    provider     skipped: config failed to load")
    );
    assert_eq!(err.text(), "");
}

// Go: TestRunRejectsInvalidSessionInput
#[tokio::test]
async fn rejects_invalid_session_input() {
    let _sandbox = Sandbox::new(None);
    for (command, code, want) in [
        (&["resume"][..], 2, "usage: neo resume <session-id>\n"),
        (
            &["resume", "sess_missing"],
            1,
            "session not found: sess_missing\n",
        ),
        (
            &["sessions", "search"],
            2,
            "usage: neo sessions search <query>\n",
        ),
        (
            &["sessions", "prune"],
            2,
            "unknown sessions command: prune\nusage: neo sessions [search <query>]\n",
        ),
    ] {
        let (streams, _, err) = buffered();
        assert_eq!(run(args(command), streams).await, code, "{command:?}");
        assert_eq!(err.text(), want, "{command:?}");
    }
    let (streams, _, err) = buffered();
    assert_eq!(run(args(&["resume", "../bad"]), streams).await, 1);
    assert!(
        err.text().starts_with("load session: invalid session id"),
        "{}",
        err.text()
    );

    let (streams, out, _) = buffered();
    assert_eq!(run(args(&["sessions"]), streams).await, 0);
    assert_eq!(out.text(), "no saved sessions\n");
    let (streams, out, _) = buffered();
    assert_eq!(run(args(&["agents"]), streams).await, 0);
    assert!(out.text().starts_with("No agents defined. "));
    let (streams, out, _) = buffered();
    assert_eq!(run(args(&["logout"]), streams).await, 0);
    assert_eq!(out.text(), "Logged out of OpenAI subscription.\n");
}

#[tokio::test]
async fn agent_flag_errors_come_before_dispatch() {
    for command in [&["run", "hi", "--agent"][..], &["--agent=", "run", "hi"]] {
        let (streams, out, err) = buffered();
        assert_eq!(run(args(command), streams).await, 2);
        assert_eq!(
            err.text(),
            "--agent needs a name, for example --agent=reviewer\n"
        );
        assert_eq!(out.text(), "");
    }
}

// Go: TestExecuteRunsCleanupBeforeReturningFailure
#[tokio::test]
async fn execute_runs_cleanup_before_returning_failure() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let (on_init, on_close) = (events.clone(), events.clone());
    let (streams, _, err) = buffered();
    let code = execute(
        args(&["wat"]),
        streams,
        Lifecycle {
            init: Box::new(move || {
                on_init.lock().unwrap().push("init");
                Err("cannot open".to_string())
            }),
            close: Box::new(move || on_close.lock().unwrap().push("close")),
        },
    )
    .await;
    assert_eq!(code, 2);
    assert_eq!(*events.lock().unwrap(), ["init", "close"]);
    assert_eq!(
        err.text(),
        "warning: NEO_LOG: cannot open\nunknown command: wat\n"
    );
}
