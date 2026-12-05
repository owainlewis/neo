"""Interactive tier: behaviour that only exists in the terminal UI.

Session persistence and resume, skills, subagent delegation, the workflow
tool and tool approvals are not reachable through `neo run`. These tests drive
the UI through a pseudo-terminal (see tui.py) and assert on provider requests
and files on disk, never on how the screen is painted.

The tier is opt-in: `conformance/run.sh <binary> --interactive`.
"""

import json
import os
import time
import unittest

from harness import NeoTest, call, system_text, tool_names, tool_results, user_texts
from test_sessions import session, text
from tui import Tui

ENABLED = os.environ.get("NEO_CONFORMANCE_INTERACTIVE") == "1"
ALL_TOOLS = ["agent", "bash", "edit_file", "glob", "grep", "read_file", "workflow", "write_file"]
CHILD_SYSTEM = (
    "You are a focused subagent spawned by Neo's chat coordinator.\n\n"
    "You have no memory of the parent conversation except the prompt you receive. Follow that prompt exactly, "
    "use tools as needed, and return a concise report with evidence. Do not commit changes unless explicitly asked.")


@unittest.skipUnless(ENABLED, "interactive tier not requested (run.sh --interactive)")
class Interactive(NeoTest):
    def tui(self, sb, *args, **kw) -> Tui:
        t = Tui(sb, *args, **kw)
        self.addCleanup(t.close)
        t.wait_ready()
        return t

    def sessions_dir(self, sb):
        return os.path.join(sb.home, ".neo", "sessions")

    def only_session(self, sb):
        names = [n for n in os.listdir(self.sessions_dir(sb)) if n != "index.json"]
        self.assertEqual(len(names), 1, names)
        with open(os.path.join(self.sessions_dir(sb), names[0])) as f:
            return json.load(f)

    def wait_saved(self, sb, messages, timeout=10):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                if len(self.only_session(sb)["messages"] or []) >= messages:
                    return self.only_session(sb)
            except (ValueError, AssertionError, FileNotFoundError):
                pass
            time.sleep(0.1)
        self.fail("session was not saved with %d messages" % messages)

    # -- sessions -------------------------------------------------------------

    def test_session_is_created_and_saved_after_each_turn(self):
        sb = self.sandbox([{"text": "Hello.", "usage": {"input": 11, "output": 7, "cache_read": 3, "cache_write": 2}},
                           {"text": "Again.", "usage": {"input": 1, "output": 1}}])
        t = self.tui(sb)
        sess = self.only_session(sb)
        self.assertRegex(sess["metadata"]["id"], r"^sess_[0-9a-f]{16}$")
        self.assertIsNone(sess["messages"])
        t.submit("first   question with  spacing")
        sess = self.wait_saved(sb, 2)
        meta = sess["metadata"]
        self.assertEqual(list(meta), ["id", "title", "cwd", "model", "provider", "created_at", "updated_at"])
        self.assertEqual((meta["title"], meta["cwd"], meta["model"], meta["provider"]),
                         ("first question with spacing", sb.cwd, "claude-opus-5", "anthropic"))
        self.assertRegex(meta["created_at"], r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z$")
        self.assertGreater(meta["updated_at"], meta["created_at"])
        self.assertEqual(sess["messages"], [
            {"role": "user", "content": [{"type": "text", "text": "first   question with  spacing"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "Hello."}]}])
        self.assertEqual(sess["usage"], {"input_tokens": 11, "output_tokens": 7,
                                         "cache_creation_tokens": 2, "cache_read_tokens": 3})
        t.submit("second question")
        sess = self.wait_saved(sb, 4)
        self.assertEqual(sess["metadata"]["title"], "first question with spacing")
        self.assertEqual(sess["usage"]["input_tokens"], 12)
        with open(os.path.join(self.sessions_dir(sb), "index.json")) as f:
            self.assertEqual(json.load(f), {"sessions": [sess["metadata"]]})
        for name in os.listdir(self.sessions_dir(sb)):
            self.assertEqual(os.stat(os.path.join(self.sessions_dir(sb), name)).st_mode & 0o777, 0o600)
        r = sb.neo("sessions")
        self.assertIn(sess["metadata"]["id"], r.stdout)
        self.assertIn("first question with spacing", r.stdout)

    def test_resume_replays_the_saved_transcript(self):
        sb = self.sandbox([{"text": "Continuing."}])
        saved = session("sess_resume01", "Earlier work", "2026-03-01T10:00:00Z", cwd=sb.cwd, messages=[
            text("user", "remember the number 42"), text("assistant", "I will remember 42.")])
        saved["usage"]["input_tokens"] = 100
        d = self.sessions_dir(sb)
        os.makedirs(d)
        with open(os.path.join(d, "sess_resume01.json"), "w") as f:
            json.dump(saved, f)
        with open(os.path.join(d, "index.json"), "w") as f:
            json.dump({"sessions": [saved["metadata"]]}, f)
        t = self.tui(sb, "resume", "sess_resume01")
        t.submit("what was the number?")
        t.wait_requests(1)
        body = sb.requests[0]["body"]
        self.assertEqual([m["role"] for m in body["messages"]], ["user", "assistant", "user"])
        self.assertEqual(user_texts(sb.requests[0]), ["remember the number 42", "what was the number?"])
        sess = self.wait_saved(sb, 4)
        self.assertEqual(sess["metadata"]["id"], "sess_resume01")
        self.assertEqual(sess["metadata"]["title"], "Earlier work")
        self.assertEqual(sess["metadata"]["created_at"], "2026-01-01T00:00:00Z")
        self.assertEqual(sess["usage"]["input_tokens"], 110)

    def test_resume_restores_the_session_working_directory(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "bash", command="pwd")]}, {"text": "ok"}])
        other = os.path.join(sb.base, "elsewhere")
        os.makedirs(other)
        saved = session("sess_cwd01", "Elsewhere", "2026-03-01T10:00:00Z", cwd=other,
                        messages=[text("user", "hi"), text("assistant", "hello")])
        d = self.sessions_dir(sb)
        os.makedirs(d)
        with open(os.path.join(d, "sess_cwd01.json"), "w") as f:
            json.dump(saved, f)
        with open(os.path.join(d, "index.json"), "w") as f:
            json.dump({"sessions": [saved["metadata"]]}, f)
        t = self.tui(sb, "resume", "sess_cwd01", cwd=sb.home)
        t.submit("where are you?")
        t.wait_requests(2)
        self.assertEqual(tool_results(sb.requests[1])[-1][1], other + "\n")
        self.assertIn("Working directory: %s\n" % other, system_text(sb.requests[0]))

    # -- prompt composition -----------------------------------------------------

    def test_interactive_tools_and_capability_sections(self):
        sb = self.sandbox([{"text": "ok"}])
        sb.write(".neo/skills/zebra/SKILL.md", "---\nname: zebra\ndescription: Ship it\n---\nZebra steps.\n")
        sb.write("AGENTS.md", "Project rule.")
        t = self.tui(sb)
        t.submit("hello")
        t.wait_requests(1)
        req = sb.requests[0]
        self.assertEqual(tool_names(req), ALL_TOOLS)
        blocks = [b["text"] for b in req["body"]["system"]]
        self.assertEqual(len(blocks), 3)
        base = blocks[0]
        order = [base.index(h) for h in ("You are neo, a coding agent", "\n\n# Workflow checklist\n\n",
                                         "\n\n# Delegation\n\n", "\n\n# Available skills\n\n")]
        self.assertEqual(order, sorted(order))
        self.assertTrue(base.endswith(
            "\n\n# Available skills\n\nSkills are focused instructions for one turn. The user invokes one by "
            "mentioning `$name` in a message or by running `/name args`; its instructions are then expanded into "
            "that turn. You may also suggest a relevant skill by name.\n\n"
            "- `$design` — Design a product change, feature, or bug fix\n"
            "- `$plan` — Break accepted work into small, verifiable tasks\n"
            "- `$build` — Implement, test, and self-review a complete change\n"
            "- `$review` — Review code, PR feedback, or CI results and report findings\n"
            "- `$zebra` — Ship it"), base[-600:])
        self.assertTrue(blocks[1].startswith("\n\n# Environment\n\n"))
        self.assertIn("Project rule.", blocks[2])

    def test_skill_invocation_expands_into_the_turn(self):
        sb = self.sandbox([{"text": "one"}, {"text": "two"}])
        sb.write(".neo/skills/zebra/SKILL.md", "---\nname: zebra\ndescription: Ship it\n---\n\nZebra steps.\n\n")
        t = self.tui(sb)
        t.submit("/zebra do it now")
        t.wait_requests(1)
        self.assertEqual(user_texts(sb.requests[0]), ["[skill: zebra]\nZebra steps.\n\nArguments:\ndo it now"])
        sess = self.wait_saved(sb, 2)
        self.assertEqual(sess["messages"][0]["display_text"], "/zebra do it now")
        self.assertEqual(sess["metadata"]["title"], "/zebra do it now")
        t.submit("please use $zebra here")
        t.wait_requests(2)
        self.assertEqual(user_texts(sb.requests[1])[-1], "[skill: zebra]\nZebra steps.\n\nplease use $zebra here")

    def test_skills_can_be_disabled(self):
        sb = self.sandbox([{"text": "ok"}], config="provider: anthropic\nfeatures:\n  skills: false\n")
        sb.write(".neo/skills/zebra/SKILL.md", "---\nname: zebra\ndescription: Ship it\n---\nZebra steps.\n")
        t = self.tui(sb)
        t.submit("hello")
        t.wait_requests(1)
        base = sb.requests[0]["body"]["system"][0]["text"]
        self.assertIn("- `$design`", base)
        self.assertNotIn("zebra", base)

    # -- tools that only exist interactively ------------------------------------

    def test_subagent_delegation(self):
        sb = self.sandbox([
            {"tool_calls": [call("a1", "agent", prompt="Count the files", mode="inspect")], "usage": {"input": 10, "output": 5}},
            {"tool_calls": [call("k1", "glob", pattern="*")], "usage": {"input": 1000, "output": 500}},
            {"text": "There is one file.", "usage": {"input": 1000, "output": 500}},
            {"text": "The subagent found one file.", "usage": {"input": 10, "output": 5}}])
        t = self.tui(sb)
        t.submit("delegate please")
        t.wait_requests(4)
        child_first, child_second, parent = sb.requests[1], sb.requests[2], sb.requests[3]
        # The child starts from nothing but the prompt, with its own system
        # prompt and (in inspect mode) read-only tools.
        self.assertEqual(system_text(child_first), CHILD_SYSTEM)
        self.assertEqual(tool_names(child_first), ["glob", "grep", "read_file"])
        self.assertEqual(user_texts(child_first), ["Count the files"])
        self.assertEqual(child_first["body"]["model"], "claude-opus-5")
        self.assertEqual(tool_results(child_second), [("k1", "neo.yaml", False)])
        # The coordinator receives a JSON status line followed by the child's report.
        id_, content, is_error = tool_results(parent)[-1]
        self.assertEqual((id_, is_error), ("a1", False))
        status, _, report = content.partition("\n")
        status = json.loads(status)
        self.assertEqual(list(status), ["ok", "kind", "took", "code"])
        self.assertEqual((status["ok"], status["kind"], status["code"]), (True, "agent", ""))
        self.assertEqual(report, "There is one file.")
        self.assertEqual(tool_names(parent), ALL_TOOLS)
        # Only the coordinator's own usage is recorded on the session.
        sess = self.wait_saved(sb, 4)
        self.assertEqual(sess["usage"]["input_tokens"], 20)

    def test_work_mode_subagent_can_write(self):
        sb = self.sandbox([
            {"tool_calls": [call("a1", "agent", prompt="Create out.txt")]},
            {"tool_calls": [call("k1", "write_file", path="out.txt", content="made by child\n")]},
            {"text": "Created."},
            {"text": "Done."}])
        t = self.tui(sb)
        t.submit("delegate a change")
        t.wait_requests(4)
        self.assertEqual(tool_names(sb.requests[1]), ["bash", "edit_file", "glob", "grep", "read_file", "write_file"])
        self.assertEqual(sb.read("out.txt"), "made by child\n")

    def test_subagent_failure_is_reported_not_raised(self):
        sb = self.sandbox([
            {"tool_calls": [call("a1", "agent", prompt="Do something")]},
            {"status": 400, "body": {"error": {"type": "invalid_request_error", "message": "child broke"}}},
            {"text": "The subagent failed."}])
        t = self.tui(sb)
        t.submit("delegate please")
        t.wait_requests(3)
        _, content, _ = tool_results(sb.requests[2])[-1]
        status = json.loads(content.partition("\n")[0])
        self.assertIs(status["ok"], False)
        self.assertIn("anthropic 400 invalid_request_error: child broke", content)

    def test_subagent_backend_can_be_pinned(self):
        sb = self.sandbox([
            {"tool_calls": [call("a1", "agent", prompt="Look around", mode="inspect")]},
            {"text": "Looked."},
            {"text": "Done."}],
            config="provider: anthropic\nsubagents:\n  provider: openrouter\n  model: vendor/worker\n")
        sb.env["OPENROUTER_API_KEY"] = "test-key-openrouter"
        t = self.tui(sb)
        t.submit("delegate please")
        t.wait_requests(3)
        self.assertEqual([r["provider"] for r in sb.requests], ["anthropic", "openrouter", "anthropic"])
        self.assertEqual(sb.requests[1]["body"]["model"], "vendor/worker")

    def test_workflow_tool(self):
        sb = self.sandbox([
            {"tool_calls": [call("w1", "workflow", action="create", title="Plan",
                                 items=[{"id": "a", "text": "First"}, {"id": "b", "text": "Second"}])]},
            {"tool_calls": [call("w2", "workflow", action="start", id="a")]},
            {"tool_calls": [call("w3", "workflow", action="complete", id="a", detail="done it")]},
            {"tool_calls": [call("w4", "workflow", action="start", id="missing")]},
            {"tool_calls": [call("w5", "workflow", items=[])]},
            {"text": "Finished."}])
        t = self.tui(sb)
        t.submit("plan it")
        t.wait_requests(6)
        results = tool_results(sb.requests[5])
        self.assertEqual([i for i, _, _ in results], ["w1", "w2", "w3", "w4", "w5"])
        self.assertEqual([e for _, _, e in results][:3], [False, False, False])
        self.assertEqual(results[4], ("w5", "error: workflow: missing action\n", True))

    # -- approvals ---------------------------------------------------------------

    APPROVALS = "provider: anthropic\ntool_approvals:\n  - write_file\n  - git push\n"

    def approval_run(self, keys):
        sb = self.sandbox([{"tool_calls": [call("x1", "write_file", path="a.txt", content="x")]}, {"text": "ok"}],
                          config=self.APPROVALS)
        t = self.tui(sb)
        t.submit("write it")
        t.wait_requests(1)
        t.wait_text("approve?")
        self.assertFalse(sb.exists("a.txt"))
        for key in keys:
            time.sleep(0.3)
            t.send(key)
        t.wait_requests(2)
        return sb, tool_results(sb.requests[1])[-1]

    def test_approval_granted(self):
        sb, result = self.approval_run(["y", "\r"])
        self.assertEqual(result, ("x1", "wrote 1 bytes to a.txt", False))
        self.assertEqual(sb.read("a.txt"), "x")

    def test_approval_denied(self):
        sb, result = self.approval_run(["n", "\r"])
        self.assertEqual(result, ("x1", "user denied this tool call", True))
        self.assertFalse(sb.exists("a.txt"))

    def test_escape_denies(self):
        sb, result = self.approval_run(["\x1b"])
        self.assertEqual(result, ("x1", "user denied this tool call", True))
        self.assertFalse(sb.exists("a.txt"))

    def test_bash_prefix_approvals_and_unlisted_tools(self):
        sb = self.sandbox([
            {"tool_calls": [call("b1", "bash", command="echo unlisted > free.txt")]},
            {"tool_calls": [call("b2", "bash", command="git push origin main")]},
            {"text": "ok"}], config=self.APPROVALS)
        t = self.tui(sb)
        t.submit("go")
        t.wait_requests(2)
        self.assertEqual(sb.read("free.txt"), "unlisted\n")
        t.wait_text("approve?")
        time.sleep(0.3)
        t.send("\x1b")
        t.wait_requests(3)
        self.assertEqual(tool_results(sb.requests[2])[-1], ("b2", "user denied this tool call", True))
