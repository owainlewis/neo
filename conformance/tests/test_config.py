"""Config discovery, validation and the errors bad config produces."""

from neoconf import wire
from neoconf.cases import Case, reply, tool


class Discovery(Case):
    configure = False

    def backend(self):
        self.fake.script(reply("ok"))
        r = self.run_ok()
        return r.json["provider"], r.json["model"], self.fake.requests[-1].provider

    def test_embedded_defaults(self):
        self.assertEqual(self.backend(), ("anthropic", "claude-opus-5", "anthropic"))

    def test_home_config(self):
        self.sb.config("provider: google\nmodel: gemini-custom\n", where="home")
        self.assertEqual(self.backend(), ("google", "gemini-custom", "google"))

    def test_project_config_wins_over_home(self):
        self.sb.config("provider: google\nmodel: gemini-custom\n", where="home")
        self.sb.config("provider: openrouter\n", where="project")
        # Files are not merged: the home model does not leak into the project config.
        self.assertEqual(self.backend(), ("openrouter", "anthropic/claude-sonnet-5", "openrouter"))

    def test_project_config_is_read_from_cwd_only(self):
        self.sb.config("provider: openrouter\n", where="project")
        self.sb.config("provider: google\n", where="home")
        self.sb.write("sub/keep", "")
        self.fake.script(reply("ok"))
        r = self.sb.run("go", cwd=self.sb.path("sub"))
        self.assertEqual(r.code, 0, self.describe(r))
        self.assertEqual(r.json["provider"], "google", "neo.yaml in a parent directory is not discovered")

    def test_empty_config_file_uses_defaults(self):
        self.sb.config("# nothing here\n")
        self.assertEqual(self.backend(), ("anthropic", "claude-opus-5", "anthropic"))

    def test_unknown_keys_are_ignored(self):
        self.sb.config("provider: openai\nfuture_setting: true\nfeatures:\n  not_yet: 1\n")
        self.assertEqual(self.backend(), ("openai", "gpt-6.1-sol", "openai"))

    def test_default_model_per_provider(self):
        for provider in wire.PROVIDERS:
            self.sb.config("provider: %s\n" % provider)
            self.assertEqual(self.backend(), (provider, wire.DEFAULT_MODELS[provider], provider))

    def test_explicit_api_key_auth_for_openai(self):
        self.sb.config("provider: openai\nopenai_auth: api_key\n")
        self.assertEqual(self.backend(), ("openai", "gpt-6.1-sol", "openai"))

    def test_model_without_provider(self):
        self.sb.config("model: claude-sonnet-5\n")
        self.assertEqual(self.backend(), ("anthropic", "claude-sonnet-5", "anthropic"))


class Invalid(Case):
    configure = False

    def config_error(self, text, where="project"):
        self.sb.config(text, where=where)
        r = self.sb.run("go")
        self.assertEqual(r.code, 1, self.describe(r))
        self.assertEqual(r.stdout, "", "a config failure prints no JSON result")
        self.assert_no_requests()
        return r.stderr

    def test_unknown_provider(self):
        self.sb.config("provider: llamacorp\n")
        r = self.run_fail()
        self.assertEqual(r.json["error"],
                         'unknown provider "llamacorp" (expected "anthropic", "openai", "openrouter", or "google")')
        self.assertEqual(r.json["provider"], "llamacorp")
        self.assertEqual(r.json["model"], "claude-opus-5")
        self.assertEqual(r.stderr, "")
        self.assert_no_requests()

    def test_removed_permissions_key(self):
        self.assertEqual(self.config_error("permissions:\n  mode: trusted\n"),
                         "config: neo.yaml: permissions has been removed; use tool_approvals for optional "
                         "interactive confirmations\n")

    def test_removed_phases_key(self):
        self.assertEqual(self.config_error("phases:\n  plan: x\n"),
                         "config: neo.yaml: phases has been removed; put each prompt in "
                         ".neo/skills/<name>/SKILL.md (a skill named design, plan, build, or review replaces "
                         "the built-in one)\n")

    def test_invalid_yaml(self):
        err = self.config_error("provider: [unclosed\n")
        self.assertTrue(err.startswith("config: neo.yaml: "), err)

    def test_wrong_type(self):
        err = self.config_error("model: [a, b]\n")
        self.assertTrue(err.startswith("config: neo.yaml: "), err)

    def test_invalid_openai_auth(self):
        self.assertEqual(self.config_error("provider: openai\nopenai_auth: oauth\n"),
                         'config: neo.yaml: openai_auth must be one of "api_key", "subscription" (got "oauth")\n')

    def test_invalid_subagent_provider(self):
        self.assertEqual(self.config_error("subagents:\n  provider: llamacorp\n"),
                         'config: neo.yaml: subagents.provider must be one of "anthropic", "openai", '
                         '"openrouter", "google" (got "llamacorp")\n')

    def test_blank_tool_approval_entry(self):
        self.assertEqual(self.config_error("tool_approvals:\n  - git\n  - '  '\n"),
                         "config: neo.yaml: tool_approvals[1] must not be empty\n")

    def test_error_names_the_home_config_path(self):
        err = self.config_error("permissions: {}\n", where="home")
        self.assertEqual(err, "config: %s: permissions has been removed; use tool_approvals for optional "
                              "interactive confirmations\n" % self.sb.home_path(".neo", "config.yaml"))

    def test_broken_project_config_does_not_fall_back(self):
        self.sb.config("provider: google\n", where="home")
        err = self.config_error("permissions: {}\n")
        self.assertTrue(err.startswith("config: neo.yaml: permissions has been removed"))


class HeadlessPolicy(Case):
    """What configuration does and does not change in a headless run."""

    def test_tool_approvals_do_not_gate_headless_runs(self):
        # Approvals are interactive friction; `neo run` has no prompt to show,
        # so listed tools run without one.
        self.sb.use_provider(extra="tool_approvals:\n  - bash\n  - write_file\n  - rm -rf\n")
        self.fake.script(reply("", tool("a", "bash", command="echo ran > proof.txt"),
                               tool("b", "write_file", path="w.txt", content="x")),
                         reply("done"))
        r = self.run_ok()
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (2, 0))
        self.assertEqual(self.sb.read("proof.txt"), "ran\n")
        self.assertTrue(self.sb.exists("w.txt"))

    def test_subagent_config_is_accepted_but_unused(self):
        self.sb.use_provider(extra="subagents:\n  provider: google\n  model: gemini-3.5-flash\n")
        self.fake.script(reply("ok"))
        self.run_ok()
        req = self.fake.requests[0]
        self.assertEqual(req.provider, "anthropic")
        self.assertNotIn("agent", req.tools)

    def test_output_and_feature_flags_are_accepted(self):
        self.sb.use_provider(extra="output:\n  verbose: true\nfeatures:\n  skills: false\n  agents_file: true\n")
        self.fake.script(reply("ok"))
        self.run_ok()
