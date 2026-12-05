"""CLI surface: dispatch, flags, usage errors, exit codes, stdin handling."""

import re

from harness import NeoTest, user_texts

RUN_USAGE = "usage: neo run [--json] [--timeout 10m] <prompt> [-]\n"


class Version(NeoTest):
    def test_version_forms(self):
        sb = self.sandbox(provider=None)
        outputs = set()
        for arg in ("version", "--version", "-v"):
            r = sb.neo(arg)
            self.assertEqual(r.code, 0, r)
            self.assertEqual(r.stderr, "")
            self.assertRegex(r.stdout, r"^neo version \S+\n$")
            outputs.add(r.stdout)
        self.assertEqual(len(outputs), 1)


class Help(NeoTest):
    def test_help_forms(self):
        sb = self.sandbox(provider=None)
        outputs = set()
        for arg in ("help", "--help", "-h"):
            r = sb.neo(arg)
            self.assertEqual(r.code, 0, r)
            self.assertEqual(r.stderr, "")
            outputs.add(r.stdout)
        self.assertEqual(len(outputs), 1)
        text = outputs.pop()
        for needle in (
            "USAGE:",
            "  neo run [options] <prompt>",
            "  neo agents         List available agent prompts",
            "  neo sessions       List saved chat sessions",
            "  neo sessions search <query>",
            "  neo doctor         Check local config and environment",
            "  neo resume <id>    Resume a saved chat session",
            "  neo login          Log in to an OpenAI ChatGPT/Codex subscription (device code)",
            "  neo logout         Remove stored subscription credentials",
            "  neo version        Show the Neo version (also -v, --version)",
            "CONFIG:",
            "  Reads neo.yaml (cwd) → ~/.neo/config.yaml → embedded defaults.",
            "  ANTHROPIC_API_KEY    required when provider is \"anthropic\"",
            "  OPENAI_API_KEY       required when provider is \"openai\" with api_key auth",
            "  OPENROUTER_API_KEY   required when provider is \"openrouter\"",
            "  GOOGLE_API_KEY       required when provider is \"google\"",
            "AGENT PROMPTS:",
            "  --agent <name>     Replace the built-in system prompt with a markdown file",
            "HEADLESS RUN:",
            "  Options: --timeout <duration>, --json",
        ):
            self.assertIn(needle, text)

    def test_unknown_command(self):
        sb = self.sandbox(provider=None)
        r = sb.neo("frobnicate")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stderr, "unknown command: frobnicate\n")
        self.assertIn("USAGE:", r.stdout)


class UsageErrors(NeoTest):
    def setUp(self):
        self.sb = self.sandbox()

    def test_missing_prompt(self):
        r = self.sb.neo("run", "--json")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stdout, "")
        self.assertEqual(r.stderr, "neo run: missing prompt\n" + RUN_USAGE)

    def test_blank_prompt(self):
        r = self.sb.neo("run", "   ")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stderr, "neo run: missing prompt\n" + RUN_USAGE)

    def test_empty_stdin_is_missing_prompt(self):
        r = self.sb.neo("run", "--json", stdin="  \n")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stderr, "neo run: missing prompt\n" + RUN_USAGE)

    def test_permission_flag_was_removed(self):
        for args in (("--permission", "trusted", "hi"), ("--permission=read-only", "hi"),
                     ("-permission=approval", "hi"), ("hi", "--permission")):
            r = self.sb.neo("run", *args)
            self.assertEqual(r.code, 2, r)
            self.assertEqual(r.stdout, "")
            self.assertEqual(
                r.stderr,
                "--permission has been removed; run Neo inside a sandbox and use tool_approvals "
                "for optional interactive confirmations\n" + RUN_USAGE)
        self.assertEqual(self.sb.requests, [])

    def test_unknown_flag(self):
        r = self.sb.neo("run", "--bogus", "hi")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stdout, "")
        self.assertTrue(r.stderr.endswith(RUN_USAGE), r.stderr)
        self.assertIn("bogus", r.stderr)

    def test_invalid_timeout(self):
        r = self.sb.neo("run", "--timeout", "soon", "hi")
        self.assertEqual(r.code, 2)
        self.assertTrue(r.stderr.endswith(RUN_USAGE), r.stderr)
        self.assertEqual(self.sb.requests, [])

    def test_agent_flag_needs_a_name(self):
        for args in (("run", "hi", "--agent"), ("--agent=", "run", "hi"), ("--agent", " ", "run", "hi")):
            r = self.sb.neo(*args)
            self.assertEqual(r.code, 2, r)
            self.assertEqual(r.stderr, "--agent needs a name, for example --agent=reviewer\n")

    def test_resume_needs_an_id(self):
        r = self.sb.neo("resume")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stderr, "usage: neo resume <session-id>\n")

    def test_resume_unknown_session(self):
        r = self.sb.neo("resume", "sess_missing")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.stderr, "session not found: sess_missing\n")

    def test_sessions_usage(self):
        r = self.sb.neo("sessions", "prune")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stderr, "unknown sessions command: prune\nusage: neo sessions [search <query>]\n")
        r = self.sb.neo("sessions", "search")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stderr, "usage: neo sessions search <query>\n")


class PromptAssembly(NeoTest):
    def run_prompt(self, *args, stdin=None):
        sb = self.sandbox([{"text": "ok"}])
        r = sb.neo("run", *args, stdin=stdin)
        self.assertEqual(r.code, 0, r)
        self.assertEqual(len(sb.requests), 1)
        return r, user_texts(sb.requests[0])

    def test_arguments_are_joined_with_spaces(self):
        _, texts = self.run_prompt("--json", "review", "this", " repo ")
        self.assertEqual(texts, ["review this  repo"])

    def test_stdin_is_the_prompt_when_no_argument(self):
        _, texts = self.run_prompt("--json", stdin="  from stdin\nline two\n\n")
        self.assertEqual(texts, ["from stdin\nline two"])

    def test_dash_prepends_stdin(self):
        _, texts = self.run_prompt("--json", "Review this diff", "-", stdin="+added\n")
        self.assertEqual(texts, ["+added Review this diff"])

    def test_stdin_ignored_without_dash(self):
        _, texts = self.run_prompt("--json", "only args", stdin="ignored\n")
        self.assertEqual(texts, ["only args"])

    def test_flags_stop_at_first_positional(self):
        # Flag parsing ends at the first non-flag argument, so a trailing
        # --json is prompt text and the output stays plain.
        r, texts = self.run_prompt("hello", "--json")
        self.assertEqual(texts, ["hello --json"])
        self.assertEqual(r.stdout, "ok\n")

    def test_double_dash_ends_flags(self):
        r, texts = self.run_prompt("--json", "--", "--not-a-flag")
        self.assertEqual(texts, ["--not-a-flag"])
        self.assertTrue(r.json["ok"])

    def test_single_dash_and_equals_flag_forms(self):
        r, _ = self.run_prompt("-json", "--timeout=30s", "hi")
        self.assertTrue(r.json["ok"])
        r, _ = self.run_prompt("--json=true", "-timeout", "1m30s", "hi")
        self.assertTrue(r.json["ok"])

    def test_agent_flag_is_global_and_not_part_of_prompt(self):
        sb = self.sandbox([{"text": "ok"}])
        sb.write(".neo/agents/reviewer.md", "You review code.\n")
        r = sb.neo("run", "--json", "check", "--agent", "reviewer", "this")
        self.assertEqual(r.code, 0, r)
        self.assertEqual(user_texts(sb.requests[0]), ["check this"])


class OutputModes(NeoTest):
    def test_json_result_shape(self):
        sb = self.sandbox([{"text": "All done."}])
        r = sb.run_json("hi")
        self.assertEqual(r.code, 0)
        self.assertEqual(r.stderr, "")
        self.assertEqual(list(r.json.keys()),
                         ["ok", "elapsed_ms", "provider", "model", "tool_calls", "tool_errors", "final"])
        self.assertIs(r.json["ok"], True)
        self.assertIsInstance(r.json["elapsed_ms"], int)
        self.assertEqual(r.json["final"], "All done.")
        # Two-space indented JSON followed by a single newline.
        self.assertTrue(r.stdout.startswith('{\n  "ok": true,\n  "elapsed_ms": '), r.stdout)
        self.assertTrue(r.stdout.endswith('\n}\n'))

    def test_json_html_characters_are_escaped(self):
        # The result encoder escapes <, > and & as \\u003c, \\u003e, \\u0026.
        sb = self.sandbox([{"text": "a <b> & c"}])
        r = sb.run_json("hi")
        self.assertIn('"final": "a \\u003cb\\u003e \\u0026 c"', r.stdout)
        self.assertEqual(r.json["final"], "a <b> & c")

    def test_json_error_shape(self):
        sb = self.sandbox([{"status": 400, "body": {"error": {"type": "invalid_request_error", "message": "nope"}}}])
        r = sb.run_json("hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.stderr, "")
        self.assertEqual(list(r.json.keys()),
                         ["ok", "elapsed_ms", "provider", "model", "tool_calls", "tool_errors", "error"])
        self.assertIs(r.json["ok"], False)
        self.assertEqual(r.json["error"], "anthropic 400 invalid_request_error: nope")

    def test_plain_text_success(self):
        sb = self.sandbox([{"text": "  All done.\n"}])
        r = sb.neo("run", "hi")
        self.assertEqual(r.code, 0)
        self.assertEqual(r.stdout, "All done.\n")
        self.assertEqual(r.stderr, "")

    def test_plain_text_error_goes_to_stderr(self):
        sb = self.sandbox([{"status": 400, "body": {"error": {"type": "invalid_request_error", "message": "nope"}}}])
        r = sb.neo("run", "hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.stdout, "")
        self.assertEqual(r.stderr, "anthropic 400 invalid_request_error: nope\n")

    def test_final_concatenates_text_from_every_turn(self):
        sb = self.sandbox([
            {"text": "Checking the file.", "tool_calls": [{"id": "t1", "name": "bash", "input": {"command": "true"}}]},
            {"text": "It is fine."},
        ])
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual(r.json["final"], "Checking the file.\nIt is fine.")

    def test_empty_final_is_omitted(self):
        sb = self.sandbox([{"text": ""}])
        r = sb.run_json("hi")
        self.assertEqual(r.code, 0)
        self.assertNotIn("final", r.json)
        r2 = self.sandbox([{"text": ""}]).neo("run", "hi")
        self.assertEqual((r2.code, r2.stdout, r2.stderr), (0, "", ""))


class Agents(NeoTest):
    def test_no_agents(self):
        sb = self.sandbox(provider=None)
        r = sb.neo("agents")
        self.assertEqual(r.code, 0)
        self.assertEqual(
            r.stdout,
            "No agents defined. Create one at ~/.neo/agents/<name>.md or .neo/agents/<name>.md\n")

    def test_lists_home_and_project_agents_sorted(self):
        sb = self.sandbox(provider=None, git=True)
        sb.write_home(".neo/agents/Zeta.md", "z\n")
        sb.write_home(".neo/agents/shared.md", "home version\n")
        sb.write_home(".neo/agents/empty.md", "  \n")
        sb.write_home(".neo/agents/notes.txt", "not an agent\n")
        sb.write(".neo/agents/shared.md", "project version\n")
        sb.write(".neo/agents/alpha.MD", "a\n")
        r = sb.neo("agents")
        self.assertEqual(r.code, 0, r)
        rows = [re.split(r"\s{2,}", line) for line in r.stdout.splitlines()]
        self.assertEqual(rows, [
            ["alpha", sb.path(".neo/agents/alpha.MD")],
            ["shared", sb.path(".neo/agents/shared.md")],
            ["zeta", sb.home + "/.neo/agents/Zeta.md"],
        ])
        # Columns are aligned with two spaces of padding after the longest name.
        self.assertTrue(r.stdout.startswith("alpha   /"), r.stdout)
