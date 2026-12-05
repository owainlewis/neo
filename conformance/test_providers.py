"""Provider wire formats: what each adapter sends and how it reads replies."""

import json

from harness import NeoTest, expand_providers, per_provider, call, last_tool_result, system_text, tool_names, tool_results, user_texts

TOOLS = ["bash", "edit_file", "glob", "grep", "read_file", "write_file"]
PATHS = {
    "anthropic": "/v1/messages",
    "openai": "/v1/responses",
    "openrouter": "/api/v1/chat/completions",
    "google": "/v1beta/models/gemini-3.5-flash:generateContent",
}
HOSTS = {
    "anthropic": "api.anthropic.com",
    "openai": "api.openai.com",
    "openrouter": "openrouter.ai",
    "google": "generativelanguage.googleapis.com",
}


@expand_providers
class EveryProvider(NeoTest):
    """Behaviour that must be identical whichever provider is selected."""

    @per_provider
    def test_plain_answer(self, provider):
        sb = self.sandbox([{"text": "Hello there."}], provider=provider)
        r = sb.run_json("Say hello")
        self.assertOK(r)
        self.assertEqual(r.json["final"], "Hello there.")
        self.assertEqual(r.json["provider"], provider)
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (0, 0))
        self.assertScriptConsumed(sb)
        self.assertEqual(sb.fake.connects, [HOSTS[provider] + ":443"])
        req = sb.requests[0]
        self.assertEqual((req["method"], req["path"]), ("POST", PATHS[provider]))
        self.assertEqual(req["headers"]["content-type"], "application/json")
        self.assertEqual(user_texts(req), ["Say hello"])
        self.assertEqual(tool_names(req), TOOLS)
        self.assertTrue(system_text(req).startswith(
            "You are neo, a coding agent working in the user's current working directory."))

    @per_provider
    def test_authentication_headers(self, provider):
        sb = self.sandbox([{"text": "ok"}], provider=provider)
        self.assertOK(sb.run_json("hi"))
        headers = sb.requests[0]["headers"]
        key = "test-key-" + provider
        if provider == "anthropic":
            self.assertEqual(headers["x-api-key"], key)
            self.assertEqual(headers["anthropic-version"], "2023-06-01")
            self.assertEqual(headers["accept"], "text/event-stream")
            self.assertNotIn("authorization", headers)
        elif provider == "google":
            self.assertEqual(headers["x-goog-api-key"], key)
            self.assertNotIn("authorization", headers)
        else:
            self.assertEqual(headers["authorization"], "Bearer " + key)

    @per_provider
    def test_tool_round_trip(self, provider):
        sb = self.sandbox([
            {"text": "Writing the file.", "tool_calls": [call("call_1", "write_file", path="out.txt", content="data\n")]},
            {"tool_calls": [call("call_2", "read_file", path="out.txt")]},
            {"text": "Finished."},
        ], provider=provider)
        r = sb.run_json("make a file")
        self.assertOK(r)
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (2, 0))
        self.assertEqual(r.json["final"], "Writing the file.\nFinished.")
        self.assertEqual(sb.read("out.txt"), "data\n")
        self.assertScriptConsumed(sb)
        results = tool_results(sb.requests[2])
        self.assertEqual([(i, c) for i, c, _ in results],
                         [("call_1", "wrote 5 bytes to out.txt"), ("call_2", "     1\tdata\n")])
        # The first request of the conversation is replayed unchanged as a prefix.
        self.assertEqual(user_texts(sb.requests[2])[0], "make a file")

    @per_provider
    def test_tool_error_round_trip(self, provider):
        sb = self.sandbox([
            {"tool_calls": [call("call_1", "read_file", path="missing.txt")]},
            {"text": "No such file."},
        ], provider=provider)
        r = sb.run_json("read it")
        self.assertOK(r)
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (1, 1))
        id_, content, is_error = last_tool_result(sb.requests[1])
        self.assertEqual(id_, "call_1")
        self.assertEqual(content, "error: open missing.txt: no such file or directory\n")
        if is_error is not None:
            self.assertTrue(is_error)

    @per_provider
    def test_parallel_tool_calls_keep_result_order(self, provider):
        sb = self.sandbox([
            {"tool_calls": [call("c1", "read_file", path="a.txt"),
                            call("c2", "read_file", path="b.txt"),
                            call("c3", "read_file", path="nope.txt"),
                            call("c4", "glob", pattern="*.txt")]},
            {"text": "done"},
        ], provider=provider)
        sb.write("a.txt", "A\n")
        sb.write("b.txt", "B\n")
        r = sb.run_json("read both")
        self.assertOK(r)
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (4, 1))
        results = tool_results(sb.requests[1])
        self.assertEqual([i for i, _, _ in results], ["c1", "c2", "c3", "c4"])
        self.assertEqual(results[0][1], "     1\tA\n")
        self.assertEqual(results[1][1], "     1\tB\n")
        self.assertEqual(results[2][1], "error: open nope.txt: no such file or directory\n")
        self.assertEqual(sorted(results[3][1].split("\n")), ["a.txt", "b.txt"])

    @per_provider
    def test_tool_call_without_arguments(self, provider):
        sb = self.sandbox([
            {"tool_calls": [{"id": "c1", "name": "bash", "input": {}}]},
            {"text": "done"},
        ], provider=provider)
        r = sb.run_json("go")
        self.assertOK(r)
        self.assertEqual(last_tool_result(sb.requests[1])[1], "error: missing required input: command\n")
        body = sb.requests[1]["body"]
        # The empty argument object must survive the replay.
        if provider == "anthropic":
            self.assertEqual(body["messages"][1]["content"][0]["input"], {})
        elif provider == "openai":
            self.assertEqual([i["arguments"] for i in body["input"] if i["type"] == "function_call"], ["{}"])
        elif provider == "openrouter":
            self.assertEqual(body["messages"][2]["tool_calls"][0]["function"]["arguments"], "{}")
        else:
            self.assertEqual(body["contents"][1]["parts"][0]["functionCall"]["args"], {})

    @per_provider
    def test_http_400_is_not_retried(self, provider):
        sb = self.sandbox([{"status": 400, "body": {"error": {"type": "invalid_request_error", "message": "bad request"}}}],
                          provider=provider)
        r = sb.run_json("hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["error"], "%s 400 invalid_request_error: bad request" % provider)
        self.assertEqual(len(sb.requests), 1)
        self.assertEqual(sb.fake.unexpected, [])

    @per_provider
    def test_auth_errors_carry_a_hint(self, provider):
        hints = {"anthropic": "ANTHROPIC_API_KEY", "openai": "OPENAI_API_KEY",
                 "openrouter": "OPENROUTER_API_KEY", "google": "GOOGLE_API_KEY"}
        for status in (401, 403):
            sb = self.sandbox([{"status": status, "body": {"error": {"message": "invalid key"}}}], provider=provider)
            r = sb.run_json("hi")
            self.assertEqual(r.code, 1)
            self.assertEqual(r.json["error"], "%s %d: invalid key (check %s)" % (provider, status, hints[provider]))
            self.assertEqual(len(sb.requests), 1)

    def test_error_type_falls_back_to_status_then_code(self):
        sb = self.sandbox([{"status": 400, "body": {"error": {"status": "INVALID_ARGUMENT", "code": 400, "message": "m"}}}],
                          provider="google")
        self.assertEqual(sb.run_json("hi").json["error"], "google 400 INVALID_ARGUMENT: m")
        sb = self.sandbox([{"status": 404, "body": {"error": {"code": "model_not_found", "message": "m"}}}],
                          provider="openai")
        self.assertEqual(sb.run_json("hi").json["error"], "openai 404 model_not_found: m")

    @per_provider
    def test_non_json_error_body_is_excerpted(self, provider):
        sb = self.sandbox([{"status": 404, "body": "<html>\n  not   found\n</html>", "headers": {"content-type": "text/html"}}],
                          provider=provider)
        r = sb.run_json("hi")
        self.assertEqual(r.json["error"], "%s 404: <html> not found </html>" % provider)
        sb = self.sandbox([{"status": 400, "body": "x" * 300}])
        self.assertEqual(sb.run_json("hi").json["error"], "anthropic 400: " + "x" * 200 + "…")
        sb = self.sandbox([{"status": 400, "body": ""}])
        self.assertEqual(sb.run_json("hi").json["error"], "anthropic 400")

    @per_provider
    def test_max_tokens_stop_is_an_error_that_keeps_the_text(self, provider):
        sb = self.sandbox([{"text": "partial answer", "stop": "max_tokens"}], provider=provider)
        r = sb.run_json("hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["ok"], False)
        self.assertEqual(r.json["final"], "partial answer")
        self.assertEqual(r.json["error"], "response truncated: model hit its max output tokens limit")
        self.assertEqual(list(r.json.keys()),
                         ["ok", "elapsed_ms", "provider", "model", "tool_calls", "tool_errors", "final", "error"])

    @per_provider
    def test_malformed_tool_arguments(self, provider):
        if provider == "google":
            return  # arguments are a JSON object on the wire, not an encoded string
        sb = self.sandbox([{"tool_calls": [{"id": "c1", "name": "bash", "raw_input": "{\"command\": "}]}],
                          provider=provider)
        r = sb.run_json("hi")
        self.assertEqual(r.code, 1)
        prefix = {"anthropic": "decode tool input for bash: ",
                  "openai": "openai: decode tool arguments for bash: ",
                  "openrouter": "chat completions: decode tool arguments for bash: "}[provider]
        self.assertTrue(r.json["error"].startswith(prefix), r.json["error"])
        self.assertEqual(len(sb.requests), 1)
        self.assertEqual(r.json["tool_calls"], 0)

    @per_provider
    def test_undecodable_success_body(self, provider):
        if provider == "anthropic":
            return  # streamed; covered by the stream tests
        sb = self.sandbox([{"raw": "<html>gateway</html>", "content_type": "text/html"}], provider=provider)
        r = sb.run_json("hi")
        self.assertEqual(r.code, 1)
        self.assertTrue(r.json["error"].startswith("decode: "), r.json["error"])
        self.assertTrue(r.json["error"].endswith(" (body: <html>gateway</html>)"), r.json["error"])
        self.assertEqual(len(sb.requests), 1)


class Anthropic(NeoTest):
    def test_request_shape(self):
        sb = self.sandbox([{"text": "ok"}])
        self.assertOK(sb.run_json("hi"))
        body = sb.requests[0]["body"]
        self.assertEqual(sorted(body.keys()), ["max_tokens", "messages", "model", "stream", "system", "tools"])
        self.assertEqual(body["max_tokens"], 16384)
        self.assertIs(body["stream"], True)
        self.assertEqual(body["messages"], [
            {"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]}])
        self.assertEqual([sorted(t.keys()) for t in body["tools"]], [["description", "input_schema", "name"]] * 6)
        # system is a block list: cached static base, then uncached environment.
        self.assertEqual(len(body["system"]), 2)
        self.assertEqual(body["system"][0]["cache_control"], {"type": "ephemeral"})
        self.assertNotIn("cache_control", body["system"][1])
        self.assertTrue(body["system"][1]["text"].startswith("\n\n# Environment\n\n"))

    def test_cache_breakpoint_moves_to_the_last_block(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "bash", command="true"), call("c2", "bash", command="true")]},
                           {"text": "ok"}])
        self.assertOK(sb.run_json("hi"))
        messages = sb.requests[1]["body"]["messages"]
        marked = [(mi, bi) for mi, m in enumerate(messages) for bi, b in enumerate(m["content"]) if "cache_control" in b]
        self.assertEqual(marked, [(2, 1)])
        self.assertEqual(messages[1], {"role": "assistant", "content": [
            {"type": "tool_use", "id": "c1", "name": "bash", "input": {"command": "true"}},
            {"type": "tool_use", "id": "c2", "name": "bash", "input": {"command": "true"}}]})
        self.assertEqual(messages[2]["content"][0], {"type": "tool_result", "tool_use_id": "c1"})

    def test_prompt_caching_can_be_disabled(self):
        sb = self.sandbox([{"text": "ok"}], config="provider: anthropic\nfeatures:\n  prompt_caching: false\n")
        self.assertOK(sb.run_json("hi"))
        self.assertNotIn("cache_control", json.dumps(sb.requests[0]["body"]))

    def test_error_tool_result_is_flagged(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "bash", command="exit 3")]}, {"text": "ok"}])
        self.assertOK(sb.run_json("hi"))
        block = sb.requests[1]["body"]["messages"][2]["content"][0]
        self.assertEqual(block, {"type": "tool_result", "tool_use_id": "c1", "content": "error: exit 3\n",
                                 "is_error": True, "cache_control": {"type": "ephemeral"}})

    def test_stop_reasons(self):
        def run(stop, text="some text", script_tail=()):
            sb = self.sandbox([{"text": text, "stop": stop}, *script_tail])
            return sb, sb.run_json("hi")

        sb, r = run("stop_sequence")
        self.assertOK(r)
        sb, r = run("refusal", "I cannot help with that.")
        self.assertOK(r)
        self.assertEqual(r.json["final"], "I cannot help with that.")
        sb, r = run("made_up_reason")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["error"], 'unexpected provider stop reason "made_up_reason" from anthropic')
        self.assertEqual(r.json["final"], "some text")
        sb, r = run("tool_use")
        self.assertEqual(r.json["error"], "provider stopped for a tool call but sent none (from anthropic)")
        sb, r = run("model_context_window_exceeded")
        self.assertEqual(r.json["error"], "response truncated: model context window exceeded")
        self.assertEqual(r.json["final"], "some text")
        # pause_turn asks the client to send the transcript back and continue.
        sb, r = run("pause_turn", "first half", [{"text": "second half"}])
        self.assertOK(r)
        self.assertEqual(r.json["final"], "first half\nsecond half")
        self.assertEqual(sb.requests[1]["body"]["messages"][1],
                         {"role": "assistant", "content": [{"type": "text", "text": "first half",
                                                            "cache_control": {"type": "ephemeral"}}]})

    def test_unknown_blocks_and_events_are_tolerated(self):
        def ev(name, data):
            return "event: %s\ndata: %s\n\n" % (name, json.dumps(data))
        sb = self.sandbox([{"sse": [
            ": keep-alive comment\n\n",
            ev("message_start", {"type": "message_start", "message": {"usage": {"input_tokens": 3}}}),
            ev("content_block_start", {"type": "content_block_start", "index": 0,
                                        "content_block": {"type": "thinking", "thinking": ""}}),
            ev("content_block_delta", {"type": "content_block_delta", "index": 0,
                                        "delta": {"type": "thinking_delta", "thinking": "hmm"}}),
            ev("content_block_stop", {"type": "content_block_stop", "index": 0}),
            ev("future_event", {"type": "future_event", "x": 1}),
            ev("content_block_start", {"type": "content_block_start", "index": 1,
                                        "content_block": {"type": "text", "text": "Hel"}}),
            ev("content_block_delta", {"type": "content_block_delta", "index": 1,
                                        "delta": {"type": "text_delta", "text": "lo"}}),
            ev("content_block_stop", {"type": "content_block_stop", "index": 1}),
            ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
            ev("message_stop", {"type": "message_stop"}),
            "data: [DONE]\n\n",
        ]}])
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual(r.json["final"], "Hello")


class OpenAI(NeoTest):
    def test_request_shape(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "bash", command="echo hi")], "text": "Running."}, {"text": "ok"}],
                          provider="openai")
        self.assertOK(sb.run_json("hi"))
        body = sb.requests[1]["body"]
        self.assertEqual(sorted(body.keys()), ["include", "input", "instructions", "model", "store", "tools"])
        self.assertIs(body["store"], False)
        self.assertEqual(body["include"], ["reasoning.encrypted_content"])
        self.assertEqual(body["input"], [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Running."}]},
            {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"echo hi\"}"},
            {"type": "function_call_output", "call_id": "c1", "output": "hi\n"},
        ])
        self.assertEqual([sorted(t.keys()) for t in body["tools"]], [["description", "name", "parameters", "type"]] * 6)
        self.assertEqual({t["type"] for t in body["tools"]}, {"function"})
        # System blocks are joined with a blank line.
        self.assertIn("summarize what changed.\n\n\n\n# Environment\n\n", body["instructions"])

    def test_empty_tool_output_is_still_sent(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "bash", command="true")]}, {"text": "ok"}], provider="openai")
        self.assertOK(sb.run_json("hi"))
        self.assertEqual(sb.requests[1]["body"]["input"][-1],
                         {"type": "function_call_output", "call_id": "c1", "output": ""})

    def test_reasoning_items_are_replayed_verbatim(self):
        reasoning = {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "opaque", "extra": {"k": [1, 2]}}
        skipped = {"type": "reasoning", "id": "rs_2", "summary": []}  # nothing to replay without encrypted content
        sb = self.sandbox([
            {"raw": json.dumps({"status": "completed", "output": [
                reasoning, skipped,
                {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"true\"}"}]})},
            {"text": "ok"}], provider="openai")
        self.assertOK(sb.run_json("hi"))
        items = sb.requests[1]["body"]["input"]
        self.assertEqual([i["type"] for i in items], ["message", "reasoning", "function_call", "function_call_output"])
        self.assertEqual(items[1], reasoning)

    def test_refusal_and_error_bodies(self):
        sb = self.sandbox([{"raw": json.dumps({"status": "completed", "output": [
            {"type": "message", "role": "assistant", "content": [{"type": "refusal", "refusal": "No."}]}]})}],
            provider="openai")
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual(r.json["final"], "No.")
        sb = self.sandbox([{"raw": json.dumps({"status": "failed", "error": {"message": "model exploded"}})}], provider="openai")
        r = sb.run_json("hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["error"], "openai: model exploded")


class OpenAISubscription(NeoTest):
    CONFIG = "provider: openai\nopenai_auth: subscription\n"

    def seeded(self, script, expires="2099-01-01T00:00:00Z"):
        sb = self.sandbox(script, provider=None, config=self.CONFIG)
        sb.write_home(".neo/auth.json", json.dumps({"openai-codex": {
            "access_token": "access-token-1", "refresh_token": "refresh-1",
            "expires_at": expires, "account_id": "acct_42"}}))
        return sb

    def test_uses_stored_credentials_against_the_codex_backend(self):
        sb = self.seeded([{"tool_calls": [call("c1", "bash", command="echo hi")]}, {"text": "done"}])
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual((r.json["provider"], r.json["model"]), ("openai-codex", "gpt-6.1-sol"))
        self.assertEqual(sb.fake.connects, ["chatgpt.com:443"])
        req = sb.requests[1]
        self.assertEqual(req["path"], "/backend-api/codex/responses")
        self.assertEqual(req["headers"]["authorization"], "Bearer access-token-1")
        self.assertEqual(req["headers"]["chatgpt-account-id"], "acct_42")
        self.assertEqual(req["headers"]["originator"], "neo")
        self.assertEqual(req["headers"]["openai-beta"], "responses=experimental")
        self.assertEqual(req["headers"]["accept"], "text/event-stream")
        body = req["body"]
        self.assertIs(body["stream"], True)
        self.assertEqual(body["tool_choice"], "auto")
        self.assertIs(body["store"], False)
        self.assertEqual(body["input"][-1], {"type": "function_call_output", "call_id": "c1", "output": "hi\n"})

    def test_auth_error_hint(self):
        sb = self.seeded([{"status": 401, "body": {"error": {"message": "token revoked"}}}])
        r = sb.run_json("hi")
        self.assertEqual(r.json["error"], "openai-codex 401: token revoked (run `neo login`)")

    def test_stream_failure_event(self):
        sb = self.seeded([{"raw": 'data: {"type":"response.failed","response":{"error":{"message":"boom"}}}\n\n',
                           "content_type": "text/event-stream"}])
        r = sb.run_json("hi")
        self.assertEqual(r.json["error"], "openai-codex: boom")

    def test_expired_credentials_without_refresh_token(self):
        sb = self.sandbox([], provider=None, config=self.CONFIG)
        sb.write_home(".neo/auth.json", json.dumps({"openai-codex": {
            "access_token": "old", "refresh_token": "", "expires_at": "2020-01-01T00:00:00Z", "account_id": "a"}}))
        r = sb.run_json("hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["error"],
                         "OpenAI subscription credentials: session expired and no refresh token; run `neo login`")
        self.assertEqual(sb.fake.connects, [])


class OpenRouter(NeoTest):
    def test_request_shape(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "bash", command="echo hi")], "text": "Running."}, {"text": "ok"}],
                          provider="openrouter")
        self.assertOK(sb.run_json("hi"))
        body = sb.requests[1]["body"]
        self.assertEqual(sorted(body.keys()), ["messages", "model", "tool_choice", "tools"])
        self.assertEqual(body["tool_choice"], "auto")
        self.assertEqual(body["messages"][0]["role"], "system")
        self.assertEqual(body["messages"][1:], [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "Running.", "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"echo hi\"}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "hi\n"},
        ])
        self.assertEqual([sorted(t.keys()) for t in body["tools"]], [["function", "type"]] * 6)

    def test_error_and_empty_bodies(self):
        sb = self.sandbox([{"raw": json.dumps({"error": {"message": "upstream unavailable"}})}], provider="openrouter")
        self.assertEqual(sb.run_json("hi").json["error"], "chat completions: upstream unavailable")
        sb = self.sandbox([{"raw": json.dumps({"choices": []})}], provider="openrouter")
        self.assertEqual(sb.run_json("hi").json["error"], "chat completions: no choices returned")


class Google(NeoTest):
    def test_request_shape(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "bash", command="echo hi"), call("c2", "bash", command="exit 1")],
                            "text": "Running."}, {"text": "ok"}], provider="google")
        self.assertOK(sb.run_json("hi"))
        body = sb.requests[1]["body"]
        self.assertEqual(sorted(body.keys()), ["contents", "systemInstruction", "tools"])
        self.assertEqual(sorted(body["systemInstruction"].keys()), ["parts"])
        self.assertEqual(len(body["tools"]), 1)
        self.assertEqual(body["contents"], [
            {"role": "user", "parts": [{"text": "hi"}]},
            {"role": "model", "parts": [
                {"text": "Running."},
                {"functionCall": {"id": "c1", "name": "bash", "args": {"command": "echo hi"}}},
                {"functionCall": {"id": "c2", "name": "bash", "args": {"command": "exit 1"}}}]},
            {"role": "user", "parts": [
                {"functionResponse": {"id": "c1", "name": "bash", "response": {"output": "hi\n"}}},
                {"functionResponse": {"id": "c2", "name": "bash", "response": {"error": "error: exit 1\n"}}}]},
        ])

    def test_function_calls_without_ids(self):
        sb = self.sandbox([{"tool_calls": [
            {"id": "x", "omit_id": True, "name": "bash", "input": {"command": "echo one"}},
            {"id": "y", "omit_id": True, "name": "bash", "input": {"command": "echo two"}}]},
            {"text": "ok"}], provider="google")
        self.assertOK(sb.run_json("hi"))
        parts = sb.requests[1]["body"]["contents"]
        self.assertEqual(parts[1]["parts"], [
            {"functionCall": {"name": "bash", "args": {"command": "echo one"}}},
            {"functionCall": {"name": "bash", "args": {"command": "echo two"}}}])
        self.assertEqual(parts[2]["parts"], [
            {"functionResponse": {"name": "bash", "response": {"output": "one\n"}}},
            {"functionResponse": {"name": "bash", "response": {"output": "two\n"}}}])

    def test_thought_signatures_are_replayed(self):
        sb = self.sandbox([
            {"raw": json.dumps({"candidates": [{"finishReason": "STOP", "content": {"role": "model", "parts": [
                {"text": "private", "thought": True, "thoughtSignature": "sig-0"},
                {"text": "Visible.", "thoughtSignature": "sig-1"},
                {"functionCall": {"name": "bash", "args": {"command": "true"}}, "thoughtSignature": "sig-2", "extra": 7}]}}]})},
            {"text": "ok"}], provider="google")
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual(r.json["final"], "Visible.\nok")
        self.assertEqual(sb.requests[1]["body"]["contents"][1]["parts"], [
            {"text": "private", "thought": True, "thoughtSignature": "sig-0"},
            {"text": "Visible.", "thoughtSignature": "sig-1"},
            {"functionCall": {"name": "bash", "args": {"command": "true"}}, "thoughtSignature": "sig-2", "extra": 7}])

    def test_blocked_and_abnormal_finishes(self):
        def error_for(payload):
            sb = self.sandbox([{"raw": json.dumps(payload)}], provider="google")
            r = sb.run_json("hi")
            self.assertEqual(r.code, 1)
            return r.json["error"]
        self.assertEqual(error_for({"candidates": []}), "google: no candidates returned")
        self.assertEqual(error_for({"promptFeedback": {"blockReason": "SAFETY"}}), "google: prompt blocked with SAFETY")
        self.assertEqual(error_for({"candidates": [{"content": {"parts": []}, "finishReason": "RECITATION"}]}),
                         "google: generation stopped with RECITATION")
        self.assertEqual(error_for({"candidates": [{"content": {"parts": []}, "finishReason": "MALFORMED_FUNCTION_CALL",
                                                     "finishMessage": "bad call"}]}),
                         "google: generation stopped with MALFORMED_FUNCTION_CALL: bad call")
        self.assertEqual(error_for({"error": {"message": "quota"}}), "google: quota")

    def test_model_name_is_path_escaped(self):
        sb = self.sandbox([{"text": "ok"}], provider="google", config="provider: google\nmodel: tuned/my model\n")
        self.assertOK(sb.run_json("hi"))
        self.assertEqual(sb.requests[0]["path"], "/v1beta/models/tuned%2Fmy%20model:generateContent")
