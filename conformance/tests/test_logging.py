"""NEO_LOG debug logging: opt-in, JSON lines, secrets redacted."""

import json
import os
import stat

from neoconf.cases import Case, reply, tool


class Logging(Case):
    def run_logged(self, **env):
        self.log = os.path.join(self.sb.base, "logs", "nested", "neo.log")
        self.sb.keys["ANTHROPIC_API_KEY"] = "sk-ant-conformance-secret-123"
        self.fake.script(reply("", tool("c1", "bash", command="echo logged-marker")), reply("done"))
        r = self.sb.run("prompt-marker", env=dict(NEO_LOG=self.log, **env))
        self.assertEqual(r.code, 0, self.describe(r))
        with open(self.log) as f:
            text = f.read()
        return text, [json.loads(line) for line in text.splitlines()]

    def test_no_log_by_default(self):
        self.fake.script(reply("ok"))
        self.run_ok()
        self.assertEqual(sorted(os.listdir(self.sb.base)), ["home", "work"])
        self.assertEqual(os.listdir(self.sb.home), [])

    def test_log_is_json_lines(self):
        text, records = self.run_logged()
        self.assertEqual(stat.S_IMODE(os.stat(self.log).st_mode), 0o600)
        for rec in records:
            self.assertEqual(rec["level"], "DEBUG")
            self.assertIn("time", rec)
            self.assertIsInstance(rec["msg"], str)
        messages = [rec["msg"] for rec in records]
        for want in ("neo start", "agent turn start", "provider request", "provider attempt",
                     "provider response", "tool call", "tool result", "agent turn complete"):
            self.assertIn(want, messages)
        self.assertEqual(messages[0], "neo start")

    def test_secrets_are_redacted_and_payloads_hashed(self):
        text, records = self.run_logged()
        self.assertNotIn("sk-ant-conformance-secret-123", text)
        self.assertNotIn("conformance-secret", text)
        request = [r for r in records if r["msg"] == "provider request"][0]
        self.assertEqual(set(request["payload"]), {"bytes", "sha256"})
        self.assertRegex(request["payload"]["sha256"], r"\A[0-9a-f]{64}\Z")
        self.assertNotIn("logged-marker\\n", text, "tool output is hashed unless verbose logging is on")

    def test_verbose_logs_payloads_but_still_redacts(self):
        text, records = self.run_logged(NEO_LOG_VERBOSE="1")
        self.assertNotIn("conformance-secret", text)
        request = [r for r in records if r["msg"] == "provider request"][0]
        self.assertIsInstance(request["payload"], str)
        self.assertIn("prompt-marker", request["payload"])
        result = [r for r in records if r["msg"] == "tool result"][0]
        self.assertEqual(result["output"], "logged-marker\n")

    def test_log_appends(self):
        self.run_logged()
        first = open(self.log).read()
        self.fake.script(reply("again"))
        self.sb.run("second", env={"NEO_LOG": self.log})
        second = open(self.log).read()
        self.assertTrue(second.startswith(first))
        self.assertGreater(len(second), len(first))

    def test_unwritable_log_path_is_a_warning(self):
        blocker = self.sb.write("blocker", "a file, not a directory")
        self.fake.script(reply("still works"))
        r = self.sb.run("hi", env={"NEO_LOG": os.path.join(blocker, "neo.log")})
        self.assertEqual(r.code, 0)
        self.assertEqual(r.json["final"], "still works")
        self.assertTrue(r.stderr.startswith("warning: NEO_LOG: "), r.stderr)
