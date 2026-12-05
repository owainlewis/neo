"""Config discovery, defaults, validation errors and credential errors."""

from harness import API_KEYS, PROVIDERS, NeoTest, Sandbox

DEFAULT_MODELS = {
    "anthropic": "claude-opus-5",
    "openai": "gpt-6.1-sol",
    "openrouter": "anthropic/claude-sonnet-5",
    "google": "gemini-3.5-flash",
}
KEY_URLS = {
    "anthropic": "https://console.anthropic.com/settings/keys",
    "openai": "https://platform.openai.com/api-keys",
    "openrouter": "https://openrouter.ai/keys",
    "google": "https://aistudio.google.com/app/apikey",
}


def missing_key_message(provider):
    var = API_KEYS[provider]
    return ("%s is not set. Create an API key at %s, then export it with "
            "`export %s=\"your-api-key\"`. Run `neo doctor` to check your setup"
            % (var, KEY_URLS[provider], var))


class Discovery(NeoTest):
    def test_embedded_defaults_without_any_config_file(self):
        sb = self.sandbox([{"text": "ok"}], provider=None)
        r = sb.run_json("hi", env={"ANTHROPIC_API_KEY": "k"})
        self.assertOK(r)
        self.assertEqual((r.json["provider"], r.json["model"]), ("anthropic", "claude-opus-5"))
        self.assertEqual(sb.requests[0]["body"]["model"], "claude-opus-5")

    def test_home_config_is_used_when_no_project_config(self):
        sb = self.sandbox([{"text": "ok"}], provider=None)
        sb.write_home(".neo/config.yaml", "provider: openrouter\nmodel: vendor/home-model\n")
        r = sb.run_json("hi", env={"OPENROUTER_API_KEY": "k"})
        self.assertOK(r)
        self.assertEqual((r.json["provider"], r.json["model"]), ("openrouter", "vendor/home-model"))
        self.assertEqual(sb.requests[0]["body"]["model"], "vendor/home-model")

    def test_project_config_wins_and_files_are_not_merged(self):
        sb = self.sandbox([{"text": "ok"}], provider=None, config="provider: google\n")
        sb.write_home(".neo/config.yaml", "provider: openrouter\nmodel: vendor/home-model\n")
        r = sb.run_json("hi", env={"GOOGLE_API_KEY": "k"})
        self.assertOK(r)
        # model is NOT inherited from the home file: first file wins outright.
        self.assertEqual((r.json["provider"], r.json["model"]), ("google", "gemini-3.5-flash"))

    def test_project_config_is_read_from_cwd_only(self):
        sb = self.sandbox([{"text": "ok"}], provider=None, config="provider: google\n", git=True)
        sub = sb.path("pkg/inner")
        import os
        os.makedirs(sub)
        r = sb.run_json("hi", cwd=sub, env={"ANTHROPIC_API_KEY": "k", "GOOGLE_API_KEY": "k"})
        self.assertOK(r)
        self.assertEqual(r.json["provider"], "anthropic")

    def test_empty_config_file_uses_built_in_defaults(self):
        sb = self.sandbox([{"text": "ok"}], provider=None, config="")
        r = sb.run_json("hi", env={"ANTHROPIC_API_KEY": "k"})
        self.assertOK(r)
        self.assertEqual((r.json["provider"], r.json["model"]), ("anthropic", "claude-opus-5"))

    def test_default_model_per_provider(self):
        for provider in PROVIDERS:
            with self.subTest(provider=provider):
                sb = self.sandbox([{"text": "ok"}], provider=provider)
                r = sb.run_json("hi")
                self.assertOK(r)
                self.assertEqual((r.json["provider"], r.json["model"]), (provider, DEFAULT_MODELS[provider]))

    def test_explicit_model(self):
        for provider in PROVIDERS:
            with self.subTest(provider=provider):
                sb = self.sandbox([{"text": "ok"}], provider=provider,
                                  config="provider: %s\nmodel: custom-model-1\n" % provider)
                r = sb.run_json("hi")
                self.assertOK(r)
                self.assertEqual(r.json["model"], "custom-model-1")
                req = sb.requests[0]
                if provider == "google":
                    self.assertEqual(req["path"], "/v1beta/models/custom-model-1:generateContent")
                else:
                    self.assertEqual(req["body"]["model"], "custom-model-1")

    def test_unknown_keys_are_ignored(self):
        sb = self.sandbox([{"text": "ok"}], config="provider: anthropic\nfuture_setting: 1\nfeatures:\n  other: true\n")
        self.assertOK(sb.run_json("hi"))


class Invalid(NeoTest):
    def config_error(self, config, *args):
        sb = self.sandbox(config=config)
        r = sb.neo(*(args or ("run", "--json", "hi")))
        self.assertEqual(r.code, 1, r)
        self.assertEqual(r.stdout, "")
        self.assertEqual(sb.requests, [])
        return r.stderr

    def test_malformed_yaml(self):
        err = self.config_error("provider: [unclosed\n")
        self.assertTrue(err.startswith("config: neo.yaml: "), err)

    def test_wrong_type(self):
        err = self.config_error("model:\n  - a\n  - b\n")
        self.assertTrue(err.startswith("config: neo.yaml: "), err)

    def test_removed_permissions_key(self):
        self.assertEqual(
            self.config_error("permissions:\n  mode: trusted\n"),
            "config: neo.yaml: permissions has been removed; use tool_approvals for optional "
            "interactive confirmations\n")

    def test_removed_phases_key(self):
        self.assertEqual(
            self.config_error("phases:\n  plan: x\n"),
            "config: neo.yaml: phases has been removed; put each prompt in .neo/skills/<name>/SKILL.md "
            "(a skill named design, plan, build, or review replaces the built-in one)\n")

    def test_invalid_openai_auth(self):
        self.assertEqual(
            self.config_error("provider: openai\nopenai_auth: oauth\n"),
            'config: neo.yaml: openai_auth must be one of "api_key", "subscription" (got "oauth")\n')

    def test_invalid_subagent_provider(self):
        self.assertEqual(
            self.config_error("subagents:\n  provider: mistral\n"),
            'config: neo.yaml: subagents.provider must be one of "anthropic", "openai", "openrouter", '
            '"google" (got "mistral")\n')

    def test_empty_tool_approval_entry(self):
        self.assertEqual(
            self.config_error("tool_approvals:\n  - git\n  - '  '\n"),
            "config: neo.yaml: tool_approvals[1] must not be empty\n")

    def test_home_config_errors_name_the_full_path(self):
        sb = self.sandbox(provider=None)
        sb.write_home(".neo/config.yaml", "permissions: {}\n")
        r = sb.neo("run", "--json", "hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(
            r.stderr,
            "config: %s/.neo/config.yaml: permissions has been removed; use tool_approvals for "
            "optional interactive confirmations\n" % sb.home)

    def test_unknown_provider_is_reported_in_the_result(self):
        sb = self.sandbox(provider=None, config="provider: mistral\nmodel: m\n")
        r = sb.run_json("hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.stderr, "")
        self.assertEqual(r.json["ok"], False)
        self.assertEqual((r.json["provider"], r.json["model"]), ("mistral", "m"))
        self.assertEqual(
            r.json["error"],
            'unknown provider "mistral" (expected "anthropic", "openai", "openrouter", or "google")')

    def test_unknown_provider_defaults_model_to_the_anthropic_default(self):
        sb = self.sandbox(provider=None, config="provider: mistral\n")
        r = sb.run_json("hi")
        self.assertEqual(r.json["model"], "claude-opus-5")


class Credentials(NeoTest):
    def test_missing_api_key(self):
        for provider in PROVIDERS:
            with self.subTest(provider=provider):
                sb = self.sandbox(provider=provider)
                r = sb.run_json("hi", env={API_KEYS[provider]: None})
                self.assertEqual(r.code, 1)
                self.assertEqual(r.stderr, "")
                self.assertEqual(r.json["ok"], False)
                self.assertEqual(r.json["provider"], provider)
                self.assertEqual(r.json["model"], DEFAULT_MODELS[provider])
                self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (0, 0))
                self.assertEqual(r.json["error"], missing_key_message(provider))
                self.assertEqual(sb.requests, [])
                self.assertEqual(sb.fake.connects, [])

    def test_blank_api_key_counts_as_missing(self):
        sb = self.sandbox()
        r = sb.run_json("hi", env={"ANTHROPIC_API_KEY": "   "})
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["error"], missing_key_message("anthropic"))

    def test_missing_api_key_plain_text(self):
        sb = self.sandbox()
        r = sb.neo("run", "hi", env={"ANTHROPIC_API_KEY": None})
        self.assertEqual(r.code, 1)
        self.assertEqual(r.stdout, "")
        self.assertEqual(r.stderr, missing_key_message("anthropic") + "\n")

    def test_api_key_is_trimmed(self):
        sb = self.sandbox([{"text": "ok"}])
        r = sb.run_json("hi", env={"ANTHROPIC_API_KEY": "  padded-key \n"})
        self.assertOK(r)
        self.assertEqual(sb.requests[0]["headers"]["x-api-key"], "padded-key")

    def test_only_the_selected_providers_key_is_required(self):
        sb = self.sandbox([{"text": "ok"}], provider="google")
        r = sb.run_json("hi", env={"ANTHROPIC_API_KEY": None, "OPENAI_API_KEY": None})
        self.assertOK(r)

    def test_openai_subscription_without_login(self):
        sb = self.sandbox(provider=None, config="provider: openai\nopenai_auth: subscription\n")
        r = sb.run_json("hi", env={"OPENAI_API_KEY": "ignored"})
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["provider"], "openai")
        self.assertEqual(r.json["model"], "gpt-6.1-sol")
        self.assertEqual(r.json["error"], "OpenAI subscription credentials: not logged in: run `neo login`")
        self.assertEqual(sb.fake.connects, [])
