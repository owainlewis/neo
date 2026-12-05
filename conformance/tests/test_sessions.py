"""`neo sessions`, `neo sessions search` and `neo doctor` against files on disk.

Sessions are written by the interactive chat; these tests check that the
on-disk format existing users have keeps being read the same way.
"""

import json
import os
import shutil
import subprocess

from neoconf.cases import Case


def table(rows):
    """Format rows the way the binary does: columns padded to width + 2."""
    widths = [max(len(r[i]) for r in rows) for i in range(len(rows[0]) - 1)]
    out = []
    for r in rows:
        out.append("".join(c.ljust(w + 2) for c, w in zip(r, widths)) + r[-1] + "\n")
    return "".join(out)


class Sessions(Case):
    configure = False

    def setUp(self):
        super().setUp()
        self.meta = [
            {"id": "sess_a", "title": "First session", "cwd": self.sb.work, "model": "claude-opus-5",
             "provider": "anthropic", "created_at": "2026-01-02T03:04:05Z",
             "updated_at": "2026-01-02T03:04:05.123456789Z"},
            {"id": "sess_b", "cwd": self.sb.home + "/proj", "model": "gpt-6.1-sol", "provider": "openai",
             "openai_auth": "api_key", "agent": "reviewer",
             "created_at": "2026-02-02T03:04:05Z", "updated_at": "2026-02-03T23:59:59+02:00"},
            {"id": "sess_c", "title": "No file on disk", "cwd": "", "model": "m",
             "created_at": "2025-02-02T03:04:05Z", "updated_at": "2025-02-03T23:59:59Z"},
        ]
        self.sb.write_home(".neo/sessions/index.json", json.dumps({"sessions": self.meta}, indent=2))
        self.sb.write_home(".neo/sessions/sess_a.json", json.dumps({
            "metadata": self.meta[0],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text":
                    "Please find the Needle   in\nthe haystack of a rather long transcript that goes on and on "
                    "and on for a while"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Looking."},
                    {"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "secret-command-text"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1",
                                              "content": "the tool said zebra"}]},
            ],
            "usage": {"input_tokens": 10, "output_tokens": 2, "cache_creation_tokens": 0, "cache_read_tokens": 0}}))
        self.sb.write_home(".neo/sessions/sess_b.json", json.dumps({
            "metadata": self.meta[1],
            "messages": [{"role": "user", "display_text": "/plan the migration",
                          "content": [{"type": "text", "text": "EXPANDED skill body with hidden-marker"}]},
                         {"role": "assistant", "content": [{"type": "text", "text": "Ünïcödé reply ✓ end"}]}],
            "usage": {}}))

    def test_list(self):
        r = self.sb.neo("sessions")
        self.assertEqual((r.code, r.stderr), (0, ""))
        self.assertEqual(r.stdout, table([
            ["ID", "UPDATED", "MODEL", "CWD", "TITLE"],
            ["sess_b", "2026-02-03 21:59", "gpt-6.1-sol", "~/proj", "(untitled)"],
            ["sess_a", "2026-01-02 03:04", "claude-opus-5", self.sb.work, "First session"],
            ["sess_c", "2025-02-03 23:59", "m", "-", "No file on disk"],
        ]))

    def test_list_uses_local_time(self):
        if not os.path.exists("/usr/share/zoneinfo/Asia/Tokyo"):
            self.skipTest("no system time zone database")
        r = self.sb.neo("sessions", env={"TZ": "Asia/Tokyo"})
        self.assertEqual(r.code, 0)
        self.assertIn("sess_a  2026-01-02 12:04  ", r.stdout)
        self.assertIn("sess_b  2026-02-04 06:59  ", r.stdout)

    def test_list_when_empty(self):
        shutil.rmtree(self.sb.home_path(".neo"))
        r = self.sb.neo("sessions")
        self.assertEqual((r.code, r.stdout, r.stderr), (0, "no saved sessions\n", ""))
        self.assertFalse(os.path.exists(self.sb.home_path(".neo")), "listing must not create the store")

    def test_list_with_corrupt_index(self):
        self.sb.write_home(".neo/sessions/index.json", "{nope")
        r = self.sb.neo("sessions")
        self.assertEqual((r.code, r.stdout), (1, ""))
        self.assertTrue(r.stderr.startswith("list sessions: parse session index: "), r.stderr)

    def test_unknown_subcommand(self):
        r = self.sb.neo("sessions", "prune")
        self.assertEqual((r.code, r.stdout), (2, ""))
        self.assertEqual(r.stderr, "unknown sessions command: prune\nusage: neo sessions [search <query>]\n")

    def test_search_usage(self):
        r = self.sb.neo("sessions", "search")
        self.assertEqual((r.code, r.stdout, r.stderr), (2, "", "usage: neo sessions search <query>\n"))

    def test_search_blank_query(self):
        r = self.sb.neo("sessions", "search", "  ")
        self.assertEqual((r.code, r.stdout, r.stderr), (1, "", "search sessions: search query is empty\n"))

    def test_search_is_case_insensitive_and_excerpts(self):
        r = self.sb.neo("sessions", "search", "NEEDLE")
        self.assertEqual(r.code, 0)
        self.assertEqual(r.stdout, table([
            ["ID", "UPDATED", "MODEL", "CWD", "TITLE", "MATCH"],
            ["sess_a", "2026-01-02 03:04", "claude-opus-5", self.sb.work, "First session",
             "Please find the Needle in the haystack of a rather long transcript t..."],
        ]))
        self.assertEqual(r.stderr, "warning: skipped session sess_c: session not found\n")

    def test_search_joins_arguments_and_reads_tool_results(self):
        r = self.sb.neo("sessions", "search", "said", "zebra")
        self.assertEqual(r.code, 0)
        self.assertTrue(r.stdout.endswith("  ...on and on and on for a while Looking. the tool said zebra\n"),
                        r.stdout)

    def test_search_does_not_read_tool_inputs(self):
        r = self.sb.neo("sessions", "search", "secret-command-text")
        self.assertEqual((r.code, r.stdout), (0, "no matching sessions\n"))

    def test_search_uses_display_text_not_expanded_prompt(self):
        r = self.sb.neo("sessions", "search", "/plan")
        self.assertEqual(r.code, 0)
        self.assertEqual(r.stdout, table([
            ["ID", "UPDATED", "MODEL", "CWD", "TITLE", "MATCH"],
            ["sess_b", "2026-02-03 21:59", "gpt-6.1-sol", "~/proj", "(untitled)",
             "/plan the migration Ünïcödé reply ✓ end"],
        ]))
        r = self.sb.neo("sessions", "search", "hidden-marker")
        self.assertEqual(r.stdout, "no matching sessions\n")

    def test_search_non_ascii(self):
        r = self.sb.neo("sessions", "search", "ünïcödé")
        self.assertEqual(r.code, 0)
        self.assertIn("sess_b", r.stdout)

    def test_search_skips_unreadable_sessions_with_a_warning(self):
        self.sb.write_home(".neo/sessions/sess_c.json", "{broken")
        r = self.sb.neo("sessions", "search", "zebra")
        self.assertEqual(r.code, 0)
        self.assertIn("sess_a", r.stdout)
        self.assertTrue(r.stderr.startswith("warning: skipped session sess_c: parse session sess_c: "), r.stderr)

    def test_listing_does_not_modify_the_store(self):
        before = {n: open(self.sb.home_path(".neo/sessions", n)).read()
                  for n in os.listdir(self.sb.home_path(".neo/sessions"))}
        self.sb.neo("sessions")
        self.sb.neo("sessions", "search", "needle")
        after = {n: open(self.sb.home_path(".neo/sessions", n)).read()
                 for n in os.listdir(self.sb.home_path(".neo/sessions"))}
        self.assertEqual(before, after)


class Doctor(Case):
    configure = False

    def doctor(self, **kw):
        r = self.sb.neo("doctor", **kw)
        self.assertEqual(r.stderr, "")
        rows = [line.split(None, 2) for line in r.stdout.splitlines()]
        self.assertEqual(rows[0], ["STATUS", "CHECK", "DETAIL"])
        self.assertEqual([row[1] for row in rows[1:]],
                         ["config", "provider", "credentials", "model", "sessions", "ripgrep", "git", "workspace"])
        self.assertEqual(r.stdout, table(rows))
        return r.code, {row[1]: (row[0], row[2]) for row in rows[1:]}

    def test_healthy_defaults(self):
        code, checks = self.doctor()
        self.assertEqual(code, 0)
        self.assertEqual(checks["config"], ("pass", "loaded embedded"))
        self.assertEqual(checks["provider"], ("pass", "anthropic"))
        self.assertEqual(checks["credentials"], ("pass", "ANTHROPIC_API_KEY is set"))
        self.assertEqual(checks["model"], ("pass", "claude-opus-5"))
        self.assertEqual(checks["sessions"], ("warn", "store will be created at ~/.neo/sessions"))
        self.assertEqual(checks["ripgrep"], ("pass", shutil.which("rg")))
        self.assertEqual(checks["git"], ("pass", "git executable found"))
        self.assertEqual(checks["workspace"], ("warn", "current directory is not a git workspace"))
        self.assert_no_requests()

    def test_config_source_and_git_root(self):
        os.rmdir(self.sb.path(".git"))
        subprocess.run(["git", "init", "-q", "."], cwd=self.sb.work, check=True, env=self.sb.env())
        self.sb.config("provider: google\n")
        code, checks = self.doctor()
        self.assertEqual(code, 0)
        self.assertEqual(checks["config"], ("pass", "loaded neo.yaml"))
        self.assertEqual(checks["credentials"], ("pass", "GOOGLE_API_KEY is set"))
        self.assertEqual(checks["model"], ("pass", "gemini-3.5-flash"))
        self.assertEqual(checks["workspace"], ("pass", "git root " + self.sb.work))

    def test_home_config_source(self):
        path = self.sb.config("provider: openrouter\n", where="home")
        code, checks = self.doctor()
        self.assertEqual(checks["config"], ("pass", "loaded " + path))
        self.assertEqual(checks["sessions"], ("warn", "store does not exist yet at ~/.neo/sessions"))

    def test_sessions_store_present(self):
        os.makedirs(self.sb.home_path(".neo", "sessions"))
        _, checks = self.doctor()
        self.assertEqual(checks["sessions"], ("pass", "store is available at ~/.neo/sessions"))

    def test_sessions_path_is_a_file(self):
        self.sb.write_home(".neo/sessions", "not a directory")
        code, checks = self.doctor()
        self.assertEqual(code, 1)
        self.assertEqual(checks["sessions"], ("fail", self.sb.home_path(".neo", "sessions") + " is not a directory"))

    def test_missing_credentials_fail(self):
        self.sb.keys["ANTHROPIC_API_KEY"] = None
        code, checks = self.doctor()
        self.assertEqual(code, 1)
        self.assertEqual(checks["credentials"], ("fail", "set ANTHROPIC_API_KEY"))

    def test_unknown_provider_and_blank_model(self):
        self.sb.config("provider: zed\nmodel: ' '\n")
        code, checks = self.doctor()
        self.assertEqual(code, 1)
        self.assertEqual(checks["provider"], ("fail", 'unknown provider "zed"'))
        self.assertEqual(checks["credentials"], ("fail", "provider is invalid"))
        self.assertEqual(checks["model"], ("fail", "model is empty"))

    def test_broken_config_still_runs_other_checks(self):
        self.sb.config("permissions: 1\n")
        code, checks = self.doctor()
        self.assertEqual(code, 1)
        self.assertEqual(checks["config"], ("fail", "neo.yaml: permissions has been removed; use tool_approvals "
                                                    "for optional interactive confirmations"))
        for name in ("provider", "credentials", "model"):
            self.assertEqual(checks[name], ("warn", "skipped: config failed to load"))
        self.assertEqual(checks["git"][0], "pass")

    def test_subscription_without_login(self):
        self.sb.config("provider: openai\nopenai_auth: subscription\n")
        code, checks = self.doctor()
        self.assertEqual(code, 1)
        self.assertEqual(checks["credentials"], ("fail", "run `neo login` for OpenAI subscription auth"))

    def test_missing_ripgrep_is_a_warning(self):
        bindir = os.path.join(self.sb.base, "bin")
        os.mkdir(bindir)
        for name in ("git", "bash", "sh"):
            os.symlink(shutil.which(name), os.path.join(bindir, name))
        code, checks = self.doctor(env={"PATH": bindir})
        self.assertEqual(code, 0)
        self.assertEqual(checks["ripgrep"], (
            "warn", "not found: the grep and glob tools are unavailable; the agent will fall back to bash"))

    def test_missing_git_is_a_failure(self):
        bindir = os.path.join(self.sb.base, "bin")
        os.mkdir(bindir)
        code, checks = self.doctor(env={"PATH": bindir})
        self.assertEqual(code, 1)
        self.assertEqual(checks["git"], ("fail", "git executable not found in PATH"))
        self.assertEqual(checks["workspace"], ("warn", "git workspace check skipped"))
