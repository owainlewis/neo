"""`neo doctor` diagnostics and `neo logout`, plus NEO_LOG debug logging."""

import json
import os
import re

from harness import NeoTest


class Doctor(NeoTest):
    def checks(self, sb, **kw):
        r = sb.neo("doctor", **kw)
        lines = r.stdout.splitlines()
        self.assertEqual(re.split(r"\s{2,}", lines[0]), ["STATUS", "CHECK", "DETAIL"])
        rows = [re.split(r"\s{2,}", line, maxsplit=2) for line in lines[1:]]
        self.assertEqual([row[1] for row in rows],
                         ["config", "provider", "credentials", "model", "sessions", "ripgrep", "git", "workspace"])
        self.assertEqual(r.stderr, "")
        return r, {row[1]: (row[0], row[2]) for row in rows}

    def test_healthy_setup(self):
        sb = self.sandbox(git=True)
        os.makedirs(os.path.join(sb.home, ".neo", "sessions"))
        r, checks = self.checks(sb)
        self.assertEqual(checks["config"], ("pass", "loaded neo.yaml"))
        self.assertEqual(checks["provider"], ("pass", "anthropic"))
        self.assertEqual(checks["credentials"], ("pass", "ANTHROPIC_API_KEY is set"))
        self.assertEqual(checks["model"], ("pass", "claude-opus-5"))
        self.assertEqual(checks["sessions"], ("pass", "store is available at ~/.neo/sessions"))
        self.assertEqual(checks["ripgrep"][0], "pass")
        self.assertTrue(checks["ripgrep"][1].endswith("/rg"))
        self.assertEqual(checks["git"], ("pass", "git executable found"))
        self.assertEqual(r.code, 0)
        self.assertTrue(r.stdout.startswith("STATUS  CHECK        DETAIL\npass    config       loaded neo.yaml\n"), r.stdout)

    def test_git_workspace_detection(self):
        sb = self.sandbox()
        _, checks = self.checks(sb)
        self.assertEqual(checks["workspace"], ("warn", "current directory is not a git workspace"))
        import subprocess
        subprocess.run(["git", "init", "-q", sb.cwd], check=True, env=sb.env)
        _, checks = self.checks(sb)
        self.assertEqual(checks["workspace"], ("pass", "git root " + sb.cwd))

    def test_config_sources(self):
        sb = self.sandbox(provider=None)
        r, checks = self.checks(sb, env={"ANTHROPIC_API_KEY": "k"})
        self.assertEqual(checks["config"], ("pass", "loaded embedded"))
        self.assertEqual(checks["sessions"], ("warn", "store will be created at ~/.neo/sessions"))
        self.assertEqual(r.code, 0)
        sb.write_home(".neo/config.yaml", "provider: google\n")
        r, checks = self.checks(sb)
        self.assertEqual(checks["config"], ("pass", "loaded %s/.neo/config.yaml" % sb.home))
        self.assertEqual(checks["sessions"], ("warn", "store does not exist yet at ~/.neo/sessions"))
        self.assertEqual(checks["credentials"], ("fail", "set GOOGLE_API_KEY"))
        self.assertEqual(checks["model"], ("pass", "gemini-3.5-flash"))
        self.assertEqual(r.code, 1)

    def test_missing_credentials_fail(self):
        for provider, var in (("anthropic", "ANTHROPIC_API_KEY"), ("openai", "OPENAI_API_KEY"),
                              ("openrouter", "OPENROUTER_API_KEY"), ("google", "GOOGLE_API_KEY")):
            sb = self.sandbox(provider=provider)
            r, checks = self.checks(sb, env={var: " "})
            self.assertEqual(checks["credentials"], ("fail", "set " + var))
            self.assertEqual(r.code, 1)

    def test_subscription_credentials(self):
        sb = self.sandbox(provider=None, config="provider: openai\nopenai_auth: subscription\n")
        r, checks = self.checks(sb)
        self.assertEqual(checks["credentials"], ("fail", "run `neo login` for OpenAI subscription auth"))
        self.assertEqual(r.code, 1)
        sb.write_home(".neo/auth.json", json.dumps({"openai-codex": {"access_token": "a", "refresh_token": "r",
                                                                     "expires_at": "2020-01-01T00:00:00Z", "account_id": "x"}}))
        r, checks = self.checks(sb)
        self.assertEqual(checks["credentials"], ("pass", "OpenAI subscription credentials are present"))
        self.assertEqual(r.code, 0)
        sb.write_home(".neo/auth.json", "{broken")
        r, checks = self.checks(sb)
        self.assertEqual(checks["credentials"], ("fail", "could not read OpenAI subscription credentials"))

    def test_unknown_provider(self):
        sb = self.sandbox(provider=None, config="provider: mistral\n")
        r, checks = self.checks(sb)
        self.assertEqual(checks["provider"], ("fail", 'unknown provider "mistral"'))
        self.assertEqual(checks["credentials"], ("fail", "provider is invalid"))
        self.assertEqual(r.code, 1)

    def test_broken_config(self):
        sb = self.sandbox(config="permissions: {}\n")
        r, checks = self.checks(sb)
        self.assertEqual(checks["config"], ("fail", "neo.yaml: permissions has been removed; use tool_approvals for "
                                                    "optional interactive confirmations"))
        for name in ("provider", "credentials", "model"):
            self.assertEqual(checks[name], ("warn", "skipped: config failed to load"))
        self.assertEqual(r.code, 1)

    def test_sessions_path_is_a_file(self):
        sb = self.sandbox()
        sb.write_home(".neo/sessions", "not a directory")
        r, checks = self.checks(sb)
        self.assertEqual(checks["sessions"], ("fail", "%s/.neo/sessions is not a directory" % sb.home))
        self.assertEqual(r.code, 1)

    def test_missing_ripgrep_and_git(self):
        sb = self.sandbox()
        bindir = os.path.join(sb.base, "bin")
        os.makedirs(bindir)
        r, checks = self.checks(sb, env={"PATH": bindir})
        self.assertEqual(checks["ripgrep"], ("warn", "not found: the grep and glob tools are unavailable; the agent "
                                                     "will fall back to bash"))
        self.assertEqual(checks["git"], ("fail", "git executable not found in PATH"))
        self.assertEqual(checks["workspace"], ("warn", "git workspace check skipped"))
        self.assertEqual(r.code, 1)


class Logout(NeoTest):
    def test_logout_removes_only_the_subscription_entry(self):
        sb = self.sandbox(provider=None)
        path = sb.write_home(".neo/auth.json", json.dumps({
            "openai-codex": {"access_token": "a", "refresh_token": "r", "expires_at": "2099-01-01T00:00:00Z", "account_id": "x"},
            "other": {"access_token": "keep", "refresh_token": "", "expires_at": "2099-01-01T00:00:00Z", "account_id": ""}}))
        r = sb.neo("logout")
        self.assertEqual((r.code, r.stdout, r.stderr), (0, "Logged out of OpenAI subscription.\n", ""))
        with open(path) as f:
            self.assertEqual(list(json.load(f)), ["other"])
        self.assertEqual(os.stat(path).st_mode & 0o777, 0o600)

    def test_logout_without_credentials(self):
        sb = self.sandbox(provider=None)
        r = sb.neo("logout")
        self.assertEqual((r.code, r.stdout), (0, "Logged out of OpenAI subscription.\n"))
        self.assertFalse(os.path.exists(os.path.join(sb.home, ".neo")))

    def test_logout_with_corrupt_store(self):
        sb = self.sandbox(provider=None)
        path = sb.write_home(".neo/auth.json", "{broken")
        r = sb.neo("logout")
        self.assertEqual(r.code, 1)
        self.assertTrue(r.stderr.startswith("logout: parse %s: " % path), r.stderr)


class DebugLog(NeoTest):
    def test_log_file_is_created_with_private_mode(self):
        sb = self.sandbox([{"text": "ok"}])
        log = os.path.join(sb.base, "logs", "nested", "neo.log")
        r = sb.run_json("hi", env={"NEO_LOG": log})
        self.assertOK(r)
        self.assertEqual(r.stderr, "")
        self.assertEqual(os.stat(log).st_mode & 0o777, 0o600)
        with open(log) as f:
            content = f.read()
        self.assertGreater(len(content.splitlines()), 3)
        self.assertNotIn("test-key-anthropic", content)

    def test_unwritable_log_path_is_a_warning(self):
        sb = self.sandbox([{"text": "ok"}])
        blocker = sb.write_home("blocker", "file")
        r = sb.run_json("hi", env={"NEO_LOG": blocker + "/neo.log"})
        self.assertOK(r)
        self.assertTrue(r.stderr.startswith("warning: NEO_LOG: "), r.stderr)
        self.assertEqual(len(r.stderr.splitlines()), 1)

    def test_no_log_by_default(self):
        sb = self.sandbox([{"text": "ok"}])
        self.assertOK(sb.run_json("hi"))
        self.assertEqual(sorted(os.listdir(sb.base)), ["home", "work"])
