"""Interactive chat: sessions, resume, skills, subagents, approvals, workflow.

These capabilities exist only in the interactive chat, so this tier types into
the terminal UI through a pty. Assertions are on provider requests, files on
disk and exit codes -- never on how the screen is drawn.
"""

import json
import os
import re
import stat
import time

from neoconf.cases import Case, ToolCall, each_provider, reply, tool
from neoconf.terminal import Terminal

CHAT_TOOLS = ["agent", "bash", "edit_file", "glob", "grep", "read_file", "workflow", "write_file"]

SUBAGENT_SYSTEM = (
    "You are a focused subagent spawned by Neo's chat coordinator.\n\n"
    "You have no memory of the parent conversation except the prompt you receive. Follow that prompt exactly, "
    "use tools as needed, and return a concise report with evidence. Do not commit changes unless explicitly asked.")


class Chat(Case):
    def chat(self, *args, **kw):
        term = Terminal(self.sb, *args, **kw)
        self.addCleanup(term.close)
        return term.ready()

    def session_files(self):
        d = self.sb.home_path(".neo", "sessions")
        if not os.path.isdir(d):
            return []
        return sorted(n for n in os.listdir(d) if n.startswith("sess_"))

    def load_session(self, name=None):
        name = name or self.session_files()[0]
        with open(self.sb.home_path(".neo", "sessions", name)) as f:
            return json.load(f)

    def wait_saved(self, term, messages, timeout=20):
        """Wait until the (only) session file holds `messages` messages."""
        def saved():
            files = self.session_files()
            if len(files) != 1:
                return False
            try:
                return len(self.load_session().get("messages") or []) >= messages
            except (ValueError, OSError):
                return False
        term.wait_for(saved, timeout, "session with %d messages" % messages)
        return self.load_session()


@each_provider
class Turn(Chat):
    def test_chat_turn_and_session_file(self):
        self.fake.script(reply("Hello, human."))
        term = self.chat()
        term.submit("first question")
        term.wait_requests(1)
        req = self.fake.requests[0]
        self.assertEqual(req.provider, self.provider)
        self.assertEqual(req.model, self.default_model)
        self.assertEqual(req.events, [{"kind": "user_text", "text": "first question"}])
        self.assertEqual(req.tools, CHAT_TOOLS)
        self.assertTrue(req.system.startswith("You are neo, a coding agent"))
        for heading in ("\n\n# Workflow checklist\n\n", "\n\n# Delegation\n\n", "\n\n# Available skills\n\n",
                        "\n\n# Environment\n\n"):
            self.assertIn(heading, req.system)

        sess = self.wait_saved(term, 2)
        meta = sess["metadata"]
        self.assertRegex(meta["id"], r"\Asess_[0-9a-f]{16}\Z")
        self.assertEqual(self.session_files(), [meta["id"] + ".json"])
        self.assertEqual(meta["title"], "first question")
        self.assertEqual(meta["cwd"], self.sb.work)
        self.assertEqual(meta["model"], self.default_model)
        self.assertEqual(meta["provider"], self.provider)
        if self.provider == "openai":
            self.assertEqual(meta["openai_auth"], "api_key")
        else:
            self.assertNotIn("openai_auth", meta)
        self.assertNotIn("agent", meta)
        for field in ("created_at", "updated_at"):
            self.assertRegex(meta[field], r"\A\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z\Z")
        self.assertEqual(sess["messages"][0], {"role": "user", "content": [{"type": "text", "text": "first question"}]})
        self.assertEqual(sess["messages"][1]["role"], "assistant")
        self.assertEqual(sess["messages"][1]["content"][0]["type"], "text")
        self.assertEqual(sess["messages"][1]["content"][0]["text"], "Hello, human.")
        self.assertEqual(sess["usage"], {"input_tokens": 10, "output_tokens": 5,
                                         "cache_creation_tokens": 0, "cache_read_tokens": 0})
        path = self.sb.home_path(".neo", "sessions", meta["id"] + ".json")
        self.assertEqual(stat.S_IMODE(os.stat(path).st_mode), 0o600)
        with open(self.sb.home_path(".neo", "sessions", "index.json")) as f:
            index = json.load(f)
        self.assertEqual([m["id"] for m in index["sessions"]], [meta["id"]])
        self.assertEqual(index["sessions"][0]["title"], "first question")

        self.assertEqual(term.quit(), 0)
        listing = self.sb.neo("sessions")
        self.assertEqual(listing.code, 0)
        self.assertIn(meta["id"], listing.stdout)
        self.assertTrue(listing.stdout.rstrip("\n").endswith("first question"))

    def test_resume_replays_the_transcript(self):
        self.sb.write("notes.txt", "alpha\n")
        self.fake.script(reply("Reading.", tool("c1", "read_file", path="notes.txt")), reply("It says alpha."),
                         reply("Second answer."))
        term = self.chat()
        term.submit("what is in notes.txt")
        first = self.wait_saved(term, 4)
        self.assertEqual(term.quit(), 0)
        sid = first["metadata"]["id"]

        # Resume from somewhere else: the session's working directory is restored.
        elsewhere = os.path.join(self.sb.base, "elsewhere")
        os.mkdir(elsewhere)
        term = self.chat("resume", sid, cwd=elsewhere)
        term.submit("and again?")
        term.wait_requests(3)
        req = self.fake.requests[2]
        self.assertEqual([e["kind"] for e in req.events],
                         ["user_text", "assistant_text", "tool_call", "tool_result", "assistant_text", "user_text"])
        self.assertEqual(req.events[0]["text"], "what is in notes.txt")
        self.assertEqual(req.events[3]["content"], "     1\talpha\n")
        self.assertEqual(req.events[4]["text"], "It says alpha.")
        self.assertEqual(req.events[5]["text"], "and again?")
        self.assertIn("Working directory: %s\n" % self.sb.work, req.system)
        self.assertEqual(req.model, self.default_model)

        second = self.wait_saved(term, 6)
        self.assertEqual(second["metadata"]["id"], sid)
        self.assertEqual(second["metadata"]["created_at"], first["metadata"]["created_at"])
        self.assertEqual(second["metadata"]["title"], "what is in notes.txt")
        self.assertEqual(second["usage"]["input_tokens"], 30, "usage accumulates across resume")
        self.assertEqual(term.quit(), 0)


class Skills(Chat):
    BODY = "Ship carefully.\nStep 1: run the tests."

    def setUp(self):
        super().setUp()
        self.sb.write(".neo/skills/shipit/SKILL.md",
                      "---\nname: ShipIt\ndescription:  Ship the thing to production \n---\n\n%s\n" % self.BODY)
        self.sb.write_home(".neo/skills/personal/SKILL.md", "No frontmatter, just a body.\n")
        self.sb.write(".neo/skills/empty/SKILL.md", "---\nname: empty\n---\n")

    def test_catalog_is_advertised(self):
        self.fake.script(reply("ok"))
        term = self.chat()
        term.submit("hello")
        term.wait_requests(1)
        system = self.fake.requests[0].system
        start = system.index("\n\n# Available skills\n\n")
        end = system.index("\n\n# Environment\n\n")
        catalog = system[start:end]
        self.assertTrue(catalog.startswith(
            "\n\n# Available skills\n\nSkills are focused instructions for one turn. The user invokes one by "
            "mentioning `$name` in a message or by running `/name args`; its instructions are then expanded into "
            "that turn. You may also suggest a relevant skill by name.\n"))
        entries = re.findall(r"^- `\$([a-z0-9_-]+)`( — .*)?$", catalog, re.M)
        self.assertEqual([name for name, _ in entries], ["design", "plan", "build", "review", "personal", "shipit"])
        self.assertIn("\n- `$shipit` — Ship the thing to production", catalog)
        self.assertIn("\n- `$personal`\n", catalog)
        self.assertNotIn(self.BODY, system, "skill bodies are expanded on use, not advertised")
        self.assertEqual(term.quit(), 0)

    def test_slash_invocation_expands_the_skill(self):
        self.fake.script(reply("ok"))
        term = self.chat()
        term.submit("/shipit to staging")
        term.wait_requests(1)
        self.assertEqual(self.fake.requests[0].events, [{
            "kind": "user_text", "text": "[skill: shipit]\n%s\n\nArguments:\nto staging" % self.BODY}])
        sess = self.wait_saved(term, 2)
        self.assertEqual(sess["messages"][0]["display_text"], "/shipit to staging")
        self.assertEqual(sess["metadata"]["title"], "/shipit to staging")
        self.assertEqual(term.quit(), 0)

    def test_dollar_reference_expands_the_skill(self):
        self.fake.script(reply("ok"))
        term = self.chat()
        term.submit("please use $shipit now")
        term.wait_requests(1)
        self.assertEqual(self.fake.requests[0].events, [{
            "kind": "user_text", "text": "[skill: shipit]\n%s\n\nplease use $shipit now" % self.BODY}])
        self.assertEqual(term.quit(), 0)

    def test_feature_flag_limits_skills_to_the_builtins(self):
        self.sb.use_provider(extra="features:\n  skills: false\n")
        self.fake.script(reply("ok"))
        term = self.chat()
        term.submit("hello")
        term.wait_requests(1)
        system = self.fake.requests[0].system
        self.assertIn("- `$design`", system)
        self.assertNotIn("$shipit", system)
        self.assertEqual(term.quit(), 0)


class Subagents(Chat):
    def test_inspect_subagent(self):
        self.fake.script(
            reply("Delegating.", tool("a1", "agent", prompt="Count the files in the repo.", mode="inspect")),
            reply("There are 3 files."),          # the subagent's own turn
            reply("The subagent counted 3 files."))
        term = self.chat()
        term.submit("how many files?")
        term.wait_requests(3)
        coordinator, worker, after = self.fake.requests
        self.assertEqual(worker.system, SUBAGENT_SYSTEM)
        self.assertEqual(worker.events, [{"kind": "user_text", "text": "Count the files in the repo."}])
        self.assertEqual(worker.tools, ["glob", "grep", "read_file"], "inspect mode is read-only")
        self.assertEqual(worker.model, coordinator.model)
        result = after.last_tool_result()
        self.assertEqual(result["id"], "a1")
        self.assertFalse(result["is_error"])
        self.assertRegex(result["content"],
                         r'\A\{"ok":true,"kind":"agent","took":"\d+s","code":""\}\nThere are 3 files\.\Z')
        self.wait_saved(term, 4)
        self.assertEqual(term.quit(), 0)

    def test_work_subagent_can_write(self):
        self.fake.script(
            reply("", tool("a1", "agent", prompt="Create made.txt containing hi.")),
            reply("", tool("w1", "write_file", path="made.txt", content="hi\n")),
            reply("Created made.txt."),
            reply("Done."))
        term = self.chat()
        term.submit("delegate it")
        term.wait_requests(4)
        worker = self.fake.requests[1]
        self.assertEqual(worker.tools, ["bash", "edit_file", "glob", "grep", "read_file", "write_file"])
        self.assertNotIn("agent", worker.tools, "subagents cannot spawn subagents")
        self.assertEqual(self.sb.read("made.txt"), "hi\n")
        self.assertRegex(self.fake.requests[3].last_tool_result()["content"],
                         r'\A\{"ok":true,"kind":"agent","took":"\d+s","code":""\}\nCreated made\.txt\.\Z')
        self.assertEqual(term.quit(), 0)

    def test_failed_subagent_is_reported_not_fatal(self):
        self.fake.script(
            reply("", tool("a1", "agent", prompt="Do the thing.", mode="inspect")),
            reply("   "),                         # an empty report
            reply("The subagent failed."))
        term = self.chat()
        term.submit("delegate it")
        term.wait_requests(3)
        self.assertRegex(self.fake.requests[2].last_tool_result()["content"],
                         r'\A\{"ok":false,"kind":"agent","took":"\d+s","code":"empty_result"\}\n'
                         r'subagent error: subagent returned an empty result\Z')
        self.assertEqual(term.quit(), 0)

    def test_invalid_agent_input(self):
        self.fake.script(reply("", tool("a1", "agent", prompt="  "), tool("a2", "agent", prompt="x", mode="rogue")),
                         reply("ok"))
        term = self.chat()
        term.submit("delegate badly")
        term.wait_requests(2)
        results = self.fake.requests[1].tool_results()
        self.assertEqual(results[0]["content"], "error: agent: missing required input: prompt\n")
        self.assertEqual(results[1]["content"], 'error: agent: invalid mode "rogue"\n')
        self.assertEqual(term.quit(), 0)

    def test_subagents_can_be_pinned_to_another_backend(self):
        self.sb.use_provider(extra="subagents:\n  provider: google\n  model: gemini-worker\n")
        self.fake.script(reply("", tool("a1", "agent", prompt="Inspect.", mode="inspect")),
                         reply("Inspected."), reply("Done."))
        term = self.chat()
        term.submit("delegate it")
        term.wait_requests(3)
        self.assertEqual([q.provider for q in self.fake.requests], ["anthropic", "google", "anthropic"])
        self.assertEqual(self.fake.requests[1].model, "gemini-worker")
        self.assertEqual(self.fake.requests[1].system, SUBAGENT_SYSTEM)
        self.assertEqual(term.quit(), 0)


class Approvals(Chat):
    def setUp(self):
        super().setUp()
        self.sb.use_provider(extra="tool_approvals:\n  - write_file\n  - rm -rf\n")

    def ask(self, *calls):
        self.fake.script(reply("", *calls), reply("done"))
        term = self.chat()
        term.submit("go")
        term.wait_requests(1)
        return term

    def test_approve(self):
        term = self.ask(tool("w1", "write_file", path="out.txt", content="approved\n"))
        term.wait_text("approve?")
        self.assertFalse(self.sb.exists("out.txt"), "nothing runs before the answer")
        term.send("y")
        time.sleep(0.2)
        self.assertFalse(self.sb.exists("out.txt"), "a selection needs enter to confirm")
        term.key("enter")
        term.wait_requests(2)
        self.assertEqual(self.sb.read("out.txt"), "approved\n")
        self.assertEqual(self.fake.requests[1].last_tool_result()["content"], "wrote 9 bytes to out.txt")
        self.assertEqual(term.quit(), 0)

    def test_deny(self):
        term = self.ask(tool("w1", "write_file", path="out.txt", content="denied\n"))
        term.wait_text("approve?")
        term.send("n")
        time.sleep(0.2)
        term.key("enter")
        term.wait_requests(2)
        result = self.fake.requests[1].last_tool_result()
        self.assertEqual(result["content"], "user denied this tool call")
        self.assertTrue(result["is_error"])
        self.assertFalse(self.sb.exists("out.txt"))
        self.assertEqual(term.quit(), 0)

    def test_escape_denies(self):
        term = self.ask(tool("b1", "bash", command="  rm -rf victim"))
        os.mkdir(self.sb.path("victim"))
        term.wait_text("approve?")
        term.key("esc")
        term.wait_requests(2)
        self.assertEqual(self.fake.requests[1].last_tool_result()["content"], "user denied this tool call")
        self.assertTrue(self.sb.exists("victim"))
        self.assertEqual(term.quit(), 0)

    def test_unlisted_tools_and_commands_run_without_asking(self):
        self.sb.write("a.txt", "x\n")
        term = self.ask(tool("r1", "read_file", path="a.txt"), tool("b1", "bash", command="echo rm -rf is only text"),
                        tool("b2", "bash", command="rm -rfv nothing-here"))
        term.wait_requests(2)
        results = [e["content"] for e in self.fake.requests[1].tool_results()]
        self.assertEqual(results[0], "     1\tx\n")
        self.assertEqual(results[1], "rm -rf is only text\n")
        self.assertEqual(results[2], "", "a rule matches whole command words, not prefixes of a word")
        self.assertNotIn("approve?", term.text())
        self.assertEqual(term.quit(), 0)


class Workflow(Chat):
    def test_workflow_tool(self):
        self.fake.script(
            reply("", tool("w1", "workflow", action="create", title="Plan",
                           items=[{"id": "a", "text": "First"}, {"id": "b", "text": "Second"}])),
            reply("", ToolCall("w2", "workflow", {"action": "start", "id": "a"}), tool("w3", "workflow", action="explode"),
                  tool("w4", "workflow", action="complete"), tool("w5", "workflow", action="create", items=[])),
            reply("done"))
        term = self.chat()
        term.submit("plan it")
        term.wait_requests(3)
        self.assertEqual(self.fake.requests[1].last_tool_result()["content"], '{"action":"create","ok":true}')
        results = [e["content"] for e in self.fake.requests[2].tool_results()[1:]]
        self.assertEqual(results, [
            '{"action":"start","ok":true}',
            'error: workflow: unknown action "explode"\n',
            "error: workflow complete: missing id\n",
            "error: workflow create: provide at least one item\n"])
        self.assertEqual(term.quit(), 0)


class Profile(Chat):
    def test_agent_profile_is_recorded_and_restored(self):
        self.sb.write(".neo/agents/reviewer.md", "You are a strict reviewer.\n")
        self.fake.script(reply("Reviewed."), reply("Again."))
        term = self.chat("--agent", "reviewer")
        term.submit("review")
        sess = self.wait_saved(term, 2)
        self.assertEqual(sess["metadata"]["agent"], "reviewer")
        self.assertTrue(self.fake.requests[0].system.startswith("You are a strict reviewer.\n\n# Workflow checklist"))
        self.assertEqual(term.quit(), 0)
        term = self.chat("resume", sess["metadata"]["id"])
        term.submit("again")
        term.wait_requests(2)
        self.assertTrue(self.fake.requests[1].system.startswith("You are a strict reviewer."))
        self.assertEqual(term.quit(), 0)
