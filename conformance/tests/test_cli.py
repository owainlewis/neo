"""Command dispatch, flags, exit codes and the headless output contract."""

import json
import re

from neoconf.cases import Case, reply, serial

USAGE_RUN = "usage: neo run [--json] [--timeout 10m] <prompt> [-]\n"


class Dispatch(Case):
    configure = False

    def test_version_forms(self):
        outputs = set()
        for arg in ("version", "--version", "-v"):
            r = self.sb.neo(arg)
            self.assertEqual(r.code, 0)
            self.assertEqual(r.stderr, "")
            self.assertRegex(r.stdout, r"\Aneo version \S+\n\Z")
            outputs.add(r.stdout)
        self.assertEqual(len(outputs), 1, "all three spellings must print the same version")
        self.assert_no_requests()

    def test_help_forms(self):
        outputs = set()
        for arg in ("help", "--help", "-h"):
            r = self.sb.neo(arg)
            self.assertEqual(r.code, 0)
            self.assertEqual(r.stderr, "")
            outputs.add(r.stdout)
        self.assertEqual(len(outputs), 1)
        text = outputs.pop()
        self.assertTrue(text.startswith("neo — a "), text[:40])
        for needle in ("USAGE:", "  neo run [options] <prompt>", "  neo agents ", "  neo sessions ",
                       "  neo sessions search <query>", "  neo doctor ", "  neo resume <id>", "  neo login ",
                       "  neo logout ", "  neo version ", "CONFIG:", "ANTHROPIC_API_KEY", "OPENAI_API_KEY",
                       "OPENROUTER_API_KEY", "GOOGLE_API_KEY", "AGENT PROMPTS:", "--agent <name>",
                       "HEADLESS RUN:", "Options: --timeout <duration>, --json"):
            self.assertIn(needle, text)
        self.assertTrue(text.endswith("stdin to a prompt argument.\n"))

    def test_unknown_command(self):
        r = self.sb.neo("frobnicate")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stderr, "unknown command: frobnicate\n")
        self.assertEqual(r.stdout, self.sb.neo("help").stdout, "usage goes to stdout")

    def test_run_without_prompt(self):
        r = self.sb.neo("run")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stdout, "")
        self.assertEqual(r.stderr, "neo run: missing prompt\n" + USAGE_RUN)

    def test_run_blank_prompt(self):
        r = self.sb.neo("run", "--json", "   ")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stderr, "neo run: missing prompt\n" + USAGE_RUN)

    def test_run_blank_stdin(self):
        r = self.sb.neo("run", stdin=" \n\t\n")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stderr, "neo run: missing prompt\n" + USAGE_RUN)

    def test_permission_flag_removed(self):
        for args in (["--permission", "trusted", "hi"], ["--permission=read-only", "hi"],
                     ["-permission=approval", "hi"], ["hi", "--permission"]):
            r = self.sb.neo("run", *args)
            self.assertEqual(r.code, 2, args)
            self.assertEqual(r.stdout, "")
            self.assertEqual(
                r.stderr,
                "--permission has been removed; run Neo inside a sandbox and use tool_approvals "
                "for optional interactive confirmations\n" + USAGE_RUN)
        self.assert_no_requests()

    def test_unknown_run_flag(self):
        r = self.sb.neo("run", "--bogus", "hi")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stdout, "")
        self.assertIn("bogus", r.stderr)
        self.assertTrue(r.stderr.endswith(USAGE_RUN))
        self.assert_no_requests()

    def test_invalid_timeout(self):
        r = self.sb.neo("run", "--timeout", "bogus", "hi")
        self.assertEqual(r.code, 2)
        self.assertEqual(r.stdout, "")
        self.assertIn("timeout", r.stderr)
        self.assertTrue(r.stderr.endswith(USAGE_RUN))

    def test_agent_flag_needs_name(self):
        for args in (["run", "--agent"], ["--agent=", "run", "hi"], ["run", "hi", "--agent", "  "]):
            r = self.sb.neo(*args)
            self.assertEqual(r.code, 2, args)
            self.assertEqual(r.stderr, "--agent needs a name, for example --agent=reviewer\n")

    def test_resume_usage(self):
        r = self.sb.neo("resume")
        self.assertEqual((r.code, r.stdout, r.stderr), (2, "", "usage: neo resume <session-id>\n"))

    def test_resume_unknown_session(self):
        r = self.sb.neo("resume", "sess_missing")
        self.assertEqual((r.code, r.stdout, r.stderr), (1, "", "session not found: sess_missing\n"))

    def test_logout_without_credentials(self):
        r = self.sb.neo("logout")
        self.assertEqual((r.code, r.stdout, r.stderr), (0, "Logged out of OpenAI subscription.\n", ""))


class HeadlessOutput(Case):
    def test_json_result_is_exact(self):
        self.fake.script(reply("All good."))
        r = self.sb.run("say hi")
        self.assertEqual(r.code, 0)
        self.assertEqual(r.stderr, "")
        text = re.sub(r'"elapsed_ms": \d+', '"elapsed_ms": 0', r.stdout)
        self.assertEqual(text, (
            '{\n'
            '  "ok": true,\n'
            '  "elapsed_ms": 0,\n'
            '  "provider": "anthropic",\n'
            '  "model": "claude-opus-5",\n'
            '  "tool_calls": 0,\n'
            '  "tool_errors": 0,\n'
            '  "final": "All good."\n'
            '}\n'))

    def test_json_error_result_is_exact(self):
        self.sb.keys["ANTHROPIC_API_KEY"] = None
        r = self.sb.run("say hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.stderr, "")
        pairs = json.loads(r.stdout, object_pairs_hook=list)
        self.assertEqual([k for k, _ in pairs],
                         ["ok", "elapsed_ms", "provider", "model", "tool_calls", "tool_errors", "error"])
        self.assertIsInstance(r.json["elapsed_ms"], int)
        self.assertTrue(r.stdout.startswith('{\n  "ok": false,\n  "elapsed_ms": '))
        self.assertTrue(r.stdout.endswith('"\n}\n'))

    def test_json_preserves_unicode_and_newlines(self):
        final = "line one\nline two — “quoted” ✓ \\ tab\there"
        self.fake.script(reply(final))
        r = self.run_ok("hi")
        self.assertEqual(r.json["final"], final)

    def test_plain_output(self):
        self.fake.script(reply("Plain answer."))
        r = self.sb.neo("run", "say hi")
        self.assertEqual((r.code, r.stdout, r.stderr), (0, "Plain answer.\n", ""))

    def test_plain_output_on_failure(self):
        self.sb.keys["ANTHROPIC_API_KEY"] = None
        r = self.sb.neo("run", "say hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.stdout, "")
        self.assertTrue(r.stderr.startswith("ANTHROPIC_API_KEY is not set. "), r.stderr)
        self.assertTrue(r.stderr.endswith("\n"))

    def test_plain_output_partial_text_and_error(self):
        self.fake.script(reply("partial", stop="max_tokens"))
        r = self.sb.neo("run", "say hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.stdout, "partial\n")
        self.assertEqual(r.stderr, "response truncated: model hit its max output tokens limit\n")

    def test_final_is_trimmed_and_omitted_when_empty(self):
        self.fake.script(reply("  \n spaced \n\n"))
        self.assertEqual(self.run_ok("hi").json["final"], "spaced")
        self.fake.script(reply(""))
        r = self.run_ok("hi")
        self.assertNotIn("final", r.json)
        self.assertNotIn("error", r.json)


class PromptAssembly(Case):
    def sent_prompt(self, *args, **kw):
        self.fake.script(reply("ok"))
        r = self.sb.neo("run", *args, **kw)
        self.assertEqual(r.code, 0, self.describe(r))
        events = self.fake.requests[-1].events
        self.assertEqual([e["kind"] for e in events], ["user_text"])
        return events[0]["text"], r

    def test_arguments_are_joined_with_spaces(self):
        text, _ = self.sent_prompt("--json", "review", "this", "repo")
        self.assertEqual(text, "review this repo")

    def test_prompt_is_trimmed(self):
        text, _ = self.sent_prompt("--json", "  padded prompt \n")
        self.assertEqual(text, "padded prompt")

    def test_flags_after_the_prompt_are_prompt_text(self):
        # Flag parsing stops at the first positional argument.
        text, r = self.sent_prompt("hello", "--json")
        self.assertEqual(text, "hello --json")
        self.assertEqual(r.stdout, "ok\n", "output is plain because --json was not parsed as a flag")

    def test_single_dash_and_equals_flag_forms(self):
        text, r = self.sent_prompt("-json", "--timeout=30s", "hello")
        self.assertEqual(text, "hello")
        self.assertTrue(r.json["ok"])
        text, r = self.sent_prompt("--json=true", "-timeout", "1m", "hello again")
        self.assertEqual(text, "hello again")
        self.assertTrue(r.json["ok"])

    def test_double_dash_ends_flags(self):
        text, _ = self.sent_prompt("--json", "--", "--not-a-flag", "x")
        self.assertEqual(text, "--not-a-flag x")

    def test_stdin_is_the_prompt_when_no_argument(self):
        text, _ = self.sent_prompt("--json", stdin="  prompt from stdin\nsecond line\n\n")
        self.assertEqual(text, "prompt from stdin\nsecond line")

    def test_dash_prepends_stdin(self):
        text, _ = self.sent_prompt("--json", "Review this diff", "-", stdin="+added line\n")
        self.assertEqual(text, "+added line Review this diff")

    def test_dash_position_does_not_matter(self):
        text, _ = self.sent_prompt("--json", "-", "Review", "this", stdin="DIFF")
        self.assertEqual(text, "DIFF Review this")

    def test_dash_with_empty_stdin(self):
        text, _ = self.sent_prompt("--json", "only args", "-", stdin="")
        self.assertEqual(text, "only args")

    def test_stdin_is_ignored_when_a_prompt_is_given(self):
        text, _ = self.sent_prompt("--json", "the argument", stdin="ignored stdin")
        self.assertEqual(text, "the argument")

    def test_agent_flag_is_global(self):
        self.sb.write(".neo/agents/reviewer.md", "You are a strict reviewer.\n")
        for args in (["--agent=reviewer", "run", "--json", "hi"], ["run", "--json", "hi", "--agent", "reviewer"],
                     ["run", "-agent=reviewer", "--json", "hi"]):
            self.fake.script(reply("ok"))
            r = self.sb.neo(*args)
            self.assertEqual(r.code, 0, self.describe(r))
            req = self.fake.requests[-1]
            self.assertEqual(req.events[0]["text"], "hi", args)
            self.assertTrue(req.system.startswith("You are a strict reviewer."), args)


class Timeout(Case):
    @serial
    def test_timeout_flag_bounds_the_run(self):
        from neoconf.cases import Delay
        self.fake.script(Delay(8))
        r = self.sb.run("hi", "--timeout", "1s")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["error"], "context deadline exceeded")
        self.assertFalse(r.json["ok"])
        self.assertGreaterEqual(r.json["elapsed_ms"], 900)
        self.assertLess(r.elapsed, 6)
        self.assertEqual(len(self.fake.requests), 1, "a timed-out request is not retried")

    def test_timeout_reaches_a_running_tool(self):
        from neoconf.cases import tool
        self.fake.script(reply("", tool("c1", "bash", command="sleep 20")))
        r = self.sb.run("hi", "--timeout", "1s")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["error"], "context deadline exceeded")
        self.assertEqual(r.json["tool_calls"], 1)
        self.assertEqual(r.json["tool_errors"], 1)
        self.assertLess(r.elapsed, 8)
