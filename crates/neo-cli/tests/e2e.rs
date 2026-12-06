//! End-to-end integration test exercising the compiled `neo` binary against
//! a real git repository, isolated daemon socket, and a mock ACP v1 stdio harness.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use neo_protocol::{ThreadStatus, ThreadSummary};

const NEO_BIN: &str = env!("CARGO_BIN_EXE_neo");

const MOCK_ACP_SCRIPT: &str = r#"#!/usr/bin/env python3
import json
import os
import sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

session_cwd = os.getcwd()
pending_prompt_id = None

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)

    # Response to our server->client session/request_permission request (id=99)
    if "id" in msg and "method" not in msg:
        if msg.get("id") == 99 and pending_prompt_id is not None:
            outcome = msg.get("result", {}).get("outcome", {})
            allowed = (
                outcome.get("outcome") == "selected"
                and outcome.get("optionId") == "allow_once"
            )
            if allowed:
                readme_path = os.path.join(session_cwd, "README.md")
                with open(readme_path, "a", encoding="utf-8") as fh:
                    fh.write("edited by mock acp\n")
                send({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "mock-sess-1",
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": "tool-1",
                            "status": "completed",
                            "content": [{"type": "content", "content": {"type": "text", "text": "Updated README.md"}}],
                        },
                    },
                })
                send({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "mock-sess-1",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": "Edit applied successfully."},
                        },
                    },
                })
            else:
                send({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "mock-sess-1",
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": "tool-1",
                            "status": "failed",
                            "content": [{"type": "content", "content": {"type": "text", "text": "Permission denied"}}],
                        },
                    },
                })
            send({
                "jsonrpc": "2.0",
                "id": pending_prompt_id,
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 42, "outputTokens": 18, "totalTokens": 60},
                },
            })
            pending_prompt_id = None
        continue

    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-acp", "version": "0.1.0"},
            },
        })
    elif method == "session/new":
        if "cwd" in params and params["cwd"]:
            session_cwd = params["cwd"]
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": "mock-sess-1",
                "models": {
                    "currentModelId": "mock-model-a",
                    "availableModels": [
                        {"modelId": "mock-model-a", "name": "Mock Model A"},
                        {"modelId": "mock-model-b", "name": "Mock Model B"},
                    ],
                },
            },
        })
    elif method == "session/set_model":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        pending_prompt_id = req_id
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "mock-sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "Preparing change..."},
                },
            },
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "mock-sess-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tool-1",
                    "title": "Edit README.md",
                },
            },
        })
        send({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "session/request_permission",
            "params": {
                "sessionId": "mock-sess-1",
                "toolCall": {
                    "toolCallId": "tool-1",
                    "title": "Apply edit to README.md",
                    "kind": "edit",
                    "rawInput": {"file": "README.md"},
                },
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject_once", "name": "Deny", "kind": "reject_once"},
                ],
            },
        })
    elif method == "session/cancel":
        if pending_prompt_id is not None:
            send({
                "jsonrpc": "2.0",
                "id": pending_prompt_id,
                "result": {"stopReason": "cancelled"},
            })
            pending_prompt_id = None
"#;

struct DaemonGuard {
    socket_path: PathBuf,
    state_dir: PathBuf,
    cwd: PathBuf,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = Command::new(NEO_BIN)
            .current_dir(&self.cwd)
            .env("NEO_STATE_DIR", &self.state_dir)
            .arg("--socket")
            .arg(&self.socket_path)
            .arg("stop-daemon")
            .output();
    }
}

fn run_neo(
    cwd: &Path,
    state_dir: &Path,
    socket_path: &Path,
    args: &[&str],
) -> std::process::Output {
    Command::new(NEO_BIN)
        .current_dir(cwd)
        .env("NEO_STATE_DIR", state_dir)
        .env("NO_COLOR", "1")
        .arg("--socket")
        .arg(socket_path)
        .args(args)
        .output()
        .expect("failed to execute neo binary")
}

fn init_git_repo(dir: &Path) {
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.name", "Neo E2E"][..],
        &["config", "user.email", "neo-e2e@example.com"][..],
        &["config", "commit.gpgsign", "false"][..],
    ] {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("failed to run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fs::write(dir.join("README.md"), "# Demo Repo\ninitial line\n").unwrap();
    let add = Command::new("git")
        .current_dir(dir)
        .args(["add", "-A"])
        .output()
        .unwrap();
    assert!(add.status.success());
    let commit = Command::new("git")
        .current_dir(dir)
        .args(["commit", "-m", "initial commit"])
        .output()
        .unwrap();
    assert!(
        commit.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
}

#[test]
fn neo_binary_end_to_end_with_mock_acp() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    let state_dir = tmp.path().join("state");
    let socket_path = tmp.path().join("d.sock");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    init_git_repo(&repo_dir);

    // Write executable mock ACP python3 script.
    let script_path = state_dir.join("mock-acp.py");
    fs::write(&script_path, MOCK_ACP_SCRIPT).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Configure mock-acp in <state_dir>/workspace.yaml.
    let yaml = format!(
        "default_harness: mock-acp\n\
         default_worktree: true\n\
         harnesses:\n\
         \x20 - id: mock-acp\n\
         \x20   label: Mock ACP Harness\n\
         \x20   protocol: acp\n\
         \x20   command: [\"{}\"]\n",
        script_path.display()
    );
    fs::write(state_dir.join("workspace.yaml"), yaml).unwrap();

    let _guard = DaemonGuard {
        socket_path: socket_path.clone(),
        state_dir: state_dir.clone(),
        cwd: repo_dir.clone(),
    };

    // 1. `neo version` and `neo doctor` pass cleanly.
    let ver = run_neo(&repo_dir, &state_dir, &socket_path, &["version"]);
    assert!(ver.status.success(), "version failed");
    let ver_stdout = String::from_utf8_lossy(&ver.stdout);
    assert!(
        ver_stdout.starts_with("neo "),
        "unexpected version output: {ver_stdout}"
    );

    let doc = run_neo(&repo_dir, &state_dir, &socket_path, &["doctor"]);
    let doc_stdout = String::from_utf8_lossy(&doc.stdout);
    let doc_stderr = String::from_utf8_lossy(&doc.stderr);
    assert!(
        doc.status.success(),
        "doctor failed:\nstdout:\n{doc_stdout}\nstderr:\n{doc_stderr}"
    );
    assert!(
        doc_stdout.contains("mock-acp"),
        "doctor output: {doc_stdout}"
    );
    assert!(
        doc_stdout.contains("installed"),
        "doctor output: {doc_stdout}"
    );

    // 2. `neo new` auto-starts daemon transparently, creates a real worktree thread,
    //    and sends the initial prompt to the mock ACP harness.
    let created = run_neo(
        &repo_dir,
        &state_dir,
        &socket_path,
        &["new", "--title", "E2E Task", "update", "readme"],
    );
    let created_stdout = String::from_utf8_lossy(&created.stdout);
    let created_stderr = String::from_utf8_lossy(&created.stderr);
    assert!(
        created.status.success(),
        "neo new failed:\nstdout:\n{created_stdout}\nstderr:\n{created_stderr}"
    );
    let thread_id = created_stdout.trim().to_string();
    assert!(!thread_id.is_empty(), "expected non-empty thread id");

    // 3. Poll `neo ls --json` until the mock ACP harness reaches WaitingApproval.
    let deadline = Instant::now() + Duration::from_secs(10);
    let waiting_thread = loop {
        let ls = run_neo(&repo_dir, &state_dir, &socket_path, &["ls", "--json"]);
        assert!(
            ls.status.success(),
            "neo ls --json failed: {}",
            String::from_utf8_lossy(&ls.stderr)
        );
        let threads: Vec<ThreadSummary> =
            serde_json::from_slice(&ls.stdout).expect("valid JSON from neo ls --json");
        if let Some(t) = threads.into_iter().find(|t| t.id == thread_id)
            && t.status == ThreadStatus::WaitingApproval
            && !t.pending_permissions.is_empty()
        {
            break t;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for mock ACP permission request"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(waiting_thread.harness_id, "mock-acp");
    assert_eq!(waiting_thread.model.as_deref(), Some("mock-model-a"));
    assert_eq!(waiting_thread.available_models.len(), 2);
    assert!(waiting_thread.worktree_path.is_some());
    assert_eq!(
        waiting_thread.branch.as_deref(),
        Some(format!("neo/{thread_id}").as_str())
    );

    // Also verify human-readable `neo ls` table works cleanly.
    let ls_table = run_neo(&repo_dir, &state_dir, &socket_path, &["ls"]);
    assert!(ls_table.status.success());
    let table_out = String::from_utf8_lossy(&ls_table.stdout);
    assert!(table_out.contains(&thread_id));
    assert!(table_out.contains("mock-acp"));
    assert!(table_out.contains("E2E Task"));

    // 4. `neo approve <id>` unblocks the pending permission and completes the turn!
    let approve = run_neo(
        &repo_dir,
        &state_dir,
        &socket_path,
        &["approve", &thread_id],
    );
    assert!(
        approve.status.success(),
        "neo approve failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&approve.stdout),
        String::from_utf8_lossy(&approve.stderr)
    );

    // Wait until the thread transitions back to Idle with diff stats updated.
    let done_deadline = Instant::now() + Duration::from_secs(10);
    let finished_thread = loop {
        let ls = run_neo(&repo_dir, &state_dir, &socket_path, &["ls", "--json"]);
        assert!(ls.status.success());
        let threads: Vec<ThreadSummary> = serde_json::from_slice(&ls.stdout).unwrap();
        if let Some(t) = threads.into_iter().find(|t| t.id == thread_id)
            && t.status == ThreadStatus::Idle
            && t.pending_permissions.is_empty()
        {
            break t;
        }
        assert!(
            Instant::now() < done_deadline,
            "timed out waiting for mock ACP turn to finish after approval"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(finished_thread.diff_stats.insertions, 1);
    assert_eq!(finished_thread.diff_stats.files_changed, 1);

    // 5. `neo logs <id>` prints the streamed transcript cleanly to stdout.
    let logs = run_neo(&repo_dir, &state_dir, &socket_path, &["logs", &thread_id]);
    assert!(
        logs.status.success(),
        "neo logs failed: {}",
        String::from_utf8_lossy(&logs.stderr)
    );
    let logs_out = String::from_utf8_lossy(&logs.stdout);
    assert!(logs_out.contains("update readme"), "logs:\n{logs_out}");
    assert!(
        logs_out.contains("Preparing change..."),
        "logs:\n{logs_out}"
    );
    assert!(logs_out.contains("▸ Edit README.md"), "logs:\n{logs_out}");
    assert!(
        logs_out.contains("Edit applied successfully."),
        "logs:\n{logs_out}"
    );

    // 6. `neo diff <id>` prints the git worktree diff.
    let diff = run_neo(&repo_dir, &state_dir, &socket_path, &["diff", &thread_id]);
    assert!(
        diff.status.success(),
        "neo diff failed: {}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let diff_out = String::from_utf8_lossy(&diff.stdout);
    assert!(diff_out.contains("README.md"), "diff:\n{diff_out}");
    assert!(
        diff_out.contains("+edited by mock acp"),
        "diff:\n{diff_out}"
    );

    // Ensure the main repo working tree was NOT dirtied (isolated worktree!).
    let main_readme = fs::read_to_string(repo_dir.join("README.md")).unwrap();
    assert!(!main_readme.contains("edited by mock acp"));

    // 7. `neo stop-daemon` shuts the daemon down cleanly.
    let stop = run_neo(&repo_dir, &state_dir, &socket_path, &["stop-daemon"]);
    assert!(
        stop.status.success(),
        "neo stop-daemon failed: {}",
        String::from_utf8_lossy(&stop.stderr)
    );

    // Wait briefly for the daemon to remove its socket file.
    let sock_deadline = Instant::now() + Duration::from_secs(5);
    while socket_path.exists() && Instant::now() < sock_deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !socket_path.exists(),
        "daemon socket should be removed after stop-daemon"
    );
}
