"""Provider selection, request wire format and response decoding, per provider."""

from neoconf import wire
from neoconf.cases import Case, HttpError, Raw, ToolCall, each_provider, only, reply, scrub_json, tool

import json

TOOLS = ["bash", "edit_file", "glob", "grep", "read_file", "write_file"]


@each_provider
class Basics(Case):
    def test_plain_answer(self):
        self.fake.script(reply("Hello from the model."))
        r = self.run_ok("Say hello")
        self.assertEqual(r.json["provider"], self.provider)
        self.assertEqual(r.json["model"], self.default_model)
        self.assertEqual(r.json["final"], "Hello from the model.")
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (0, 0))
        self.assertEqual(len(self.fake.requests), 1)
        req = self.fake.requests[0]
        self.assertEqual(req.provider, self.provider)
        self.assertEqual(req.model, self.default_model)
        self.assertEqual(req.events, [{"kind": "user_text", "text": "Say hello"}])

    def test_only_the_selected_provider_is_contacted(self):
        self.fake.script(reply("ok"))
        self.run_ok()
        hosts = {c.rsplit(":", 1)[0] for c in self.fake.connects}
        self.assertEqual(len(hosts), 1, hosts)
        self.assertEqual(self.fake.other, [])
        self.assertEqual(self.fake.notes, [])

    def test_credentials_header(self):
        self.fake.script(reply("ok"))
        self.run_ok()
        h = self.fake.requests[0].headers
        key = "test-key-" + self.provider
        if self.provider == "anthropic":
            self.assertEqual(h.get("x-api-key"), key)
            self.assertEqual(h.get("anthropic-version"), "2023-06-01")
            self.assertEqual(h.get("accept"), "text/event-stream")
            self.assertNotIn("authorization", h)
        elif self.provider == "google":
            self.assertEqual(h.get("x-goog-api-key"), key)
            self.assertNotIn("authorization", h)
            self.assertNotIn("key=", self.fake.requests[0].path)
        else:
            self.assertEqual(h.get("authorization"), "Bearer " + key)
        self.assertEqual(h.get("content-type"), "application/json")

    def test_api_key_is_trimmed(self):
        self.sb.keys[self.env_key] = "  padded-key \n"
        self.fake.script(reply("ok"))
        self.run_ok()
        h = self.fake.requests[0].headers
        self.assertIn("padded-key", json.dumps(h))
        self.assertNotIn("padded-key ", json.dumps(h))

    def test_configured_model_is_sent(self):
        self.sb.use_provider(model="custom/model-x1")
        self.fake.script(reply("ok"))
        r = self.run_ok()
        self.assertEqual(r.json["model"], "custom/model-x1")
        self.assertEqual(self.fake.requests[0].model, "custom/model-x1")

    def test_tools_offered(self):
        self.fake.script(reply("ok"))
        self.run_ok()
        self.assertEqual(self.fake.requests[0].tools, TOOLS, "tools are sent sorted by name")

    def test_tool_specs_match_golden(self):
        self.fake.script(reply("ok"))
        self.run_ok()
        # Every provider is offered the same names, descriptions and schemas.
        self.assert_golden("tool_specs", self.fake.requests[0].neutral["tool_specs"])

    def test_system_prompt(self):
        self.fake.script(reply("ok"))
        self.run_ok()
        system = self.fake.requests[0].system
        self.assertTrue(system.startswith(
            "You are neo, a coding agent working in the user's current working directory.\n"), system[:120])
        self.assertIn("# Environment\n\nWorking directory: %s\nPlatform: linux\nToday's date: " % self.sb.work, system)
        self.assertRegex(system, r"Today's date: \d{4}-\d{2}-\d{2}\n\Z")
        self.assertNotIn("Repository root:", system)
        # Capability sections belong to tools the headless agent does not have.
        self.assertNotIn("# Workflow checklist", system)
        self.assertNotIn("# Delegation", system)
        self.assertNotIn("# Skills", system)

    def test_request_matches_golden(self):
        """The full second-turn request body, scrubbed of paths and dates."""
        self.sb.write("notes.txt", "alpha\nbeta\n")
        self.fake.script(
            reply("Reading the notes.", tool("call_a", "read_file", path="notes.txt"),
                  tool("call_b", "bash", command="echo from-bash")),
            reply("Finished."))
        self.run_ok("Summarise notes.txt")
        req = self.fake.requests[1]
        self.assert_golden("request_%s_turn2" % self.provider, scrub_json(self.sb, req.body))

    def test_tool_round_trip(self):
        self.sb.write("notes.txt", "alpha\nbeta\n")
        self.fake.script(
            reply("Reading the notes.", tool("call_a", "read_file", path="notes.txt")),
            reply("", tool("call_b", "read_file", path="missing.txt")),
            reply("The notes say alpha and beta."))
        r = self.run_ok("Summarise notes.txt")
        self.assertEqual(r.json["final"], "Reading the notes.\nThe notes say alpha and beta.")
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (2, 1))
        self.assertEqual(len(self.fake.requests), 3)
        err = None if self.provider in ("openai", "openrouter") else True
        ok = None if self.provider in ("openai", "openrouter") else False
        self.assertEqual(self.fake.requests[2].events, [
            {"kind": "user_text", "text": "Summarise notes.txt"},
            {"kind": "assistant_text", "text": "Reading the notes."},
            {"kind": "tool_call", "id": "call_a", "name": "read_file", "input": {"path": "notes.txt"}},
            {"kind": "tool_result", "id": "call_a", "content": "     1\talpha\n     2\tbeta\n", "is_error": ok},
            {"kind": "tool_call", "id": "call_b", "name": "read_file", "input": {"path": "missing.txt"}},
            {"kind": "tool_result", "id": "call_b",
             "content": "error: open missing.txt: no such file or directory\n", "is_error": err},
        ])

    def test_parallel_tool_calls_keep_order_and_pairing(self):
        self.sb.write("a.txt", "A\n")
        self.sb.write("b.txt", "B\n")
        self.sb.write("c.txt", "C\n")
        self.fake.script(
            reply("", tool("p1", "read_file", path="a.txt"), tool("p2", "read_file", path="nope.txt"),
                  tool("p3", "grep", pattern="^C$"), tool("p4", "glob", pattern="b.*"),
                  tool("p5", "bash", command="echo serial"), tool("p6", "read_file", path="c.txt")),
            reply("done"))
        r = self.run_ok()
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (6, 1))
        results = self.fake.requests[1].tool_results()
        self.assertEqual([e["id"] for e in results], ["p1", "p2", "p3", "p4", "p5", "p6"])
        self.assertEqual([e["content"] for e in results], [
            "     1\tA\n", "error: open nope.txt: no such file or directory\n", "c.txt:1:C", "b.txt",
            "serial\n", "     1\tC\n"])

    def test_zero_argument_tool_call_replays_an_object(self):
        """A tool call with no arguments must be replayed with {} as its input."""
        self.fake.script(reply("", ToolCall("z1", "bash")), reply("ok"))
        self.run_ok()
        req = self.fake.requests[1]
        call = req.of_kind("tool_call")[0]
        self.assertEqual(call["input"], {})
        self.assertEqual(req.last_tool_result()["content"], "error: missing required input: command\n")
        raw = json.dumps(req.body)
        if self.provider == "anthropic":
            self.assertIn('"input": {}', raw)
        elif self.provider == "google":
            self.assertIn('"args": {}', raw)
        else:
            self.assertIn('"arguments": "{}"', raw)

    def test_max_tokens_stop(self):
        self.fake.script(reply("partial answer", stop="max_tokens"))
        r = self.run_fail()
        self.assertEqual(r.json["error"], "response truncated: model hit its max output tokens limit")
        self.assertEqual(r.json["final"], "partial answer")
        self.assertEqual(len(self.fake.requests), 1)

    def test_max_tokens_with_tool_calls_continues(self):
        self.fake.script(reply("", tool("m1", "bash", command="echo hi"), stop="max_tokens"), reply("done"))
        r = self.run_ok()
        self.assertEqual(r.json["tool_calls"], 1)

    def test_empty_tool_output_is_still_sent(self):
        self.fake.script(reply("", tool("e1", "bash", command="true")), reply("ok"))
        self.run_ok()
        req = self.fake.requests[1]
        self.assertEqual(req.last_tool_result()["content"], "")
        if self.provider == "openai":
            item = [i for i in req.body["input"] if i["type"] == "function_call_output"][0]
            self.assertIn("output", item, "function_call_output must always carry output")
            self.assertEqual(item["output"], "")

    def test_malformed_tool_arguments_fail_the_run(self):
        if self.provider == "google":
            self.skipTest("Gemini sends arguments as a JSON object, not a string")
        self.fake.script(reply("", ToolCall("bad", "bash", raw_arguments='{"command": ')))
        r = self.run_fail()
        prefix = {"anthropic": "decode tool input for bash: ",
                  "openai": "openai: decode tool arguments for bash: ",
                  "openrouter": "chat completions: decode tool arguments for bash: "}[self.provider]
        self.assertTrue(r.json["error"].startswith(prefix), r.json["error"])
        self.assertEqual(len(self.fake.requests), 1, "a malformed response is not retried")
        self.assertEqual(r.json["tool_calls"], 0)

    def test_malformed_success_body(self):
        if self.provider == "anthropic":
            body, headers, streamed = "event: message_start\ndata: {not json\n\n", {"Content-Type": "text/event-stream"}, True
        else:
            body, headers, streamed = '{"this is": not json', {"Content-Type": "application/json"}, False
        self.fake.script(Raw(body, headers=headers, streamed=streamed))
        r = self.run_fail()
        if self.provider == "anthropic":
            self.assertTrue(r.json["error"].startswith("decode stream event: "), r.json["error"])
            self.assertTrue(r.json["error"].endswith("(data: {not json)"), r.json["error"])
        else:
            self.assertTrue(r.json["error"].startswith("decode: "), r.json["error"])
            self.assertTrue(r.json["error"].endswith('(body: {"this is": not json)'), r.json["error"])
        self.assertEqual(len(self.fake.requests), 1, "a malformed response is not retried")

    def test_error_object_in_success_body(self):
        if self.provider == "anthropic":
            self.skipTest("covered by the stream error event test")
        body = {"error": {"message": "backend exploded"}}
        self.fake.script(Raw(json.dumps(body)))
        r = self.run_fail()
        label = {"openai": "openai", "openrouter": "chat completions", "google": "google"}[self.provider]
        self.assertEqual(r.json["error"], "%s: backend exploded" % label)


@each_provider
class Selection(Case):
    configure = False

    def test_provider_from_home_config(self):
        self.sb.config("provider: %s\n" % self.provider, where="home")
        self.fake.script(reply("ok"))
        r = self.run_ok()
        self.assertEqual(r.json["provider"], self.provider)
        self.assertEqual(r.json["model"], self.default_model)
        self.assertEqual(self.fake.requests[0].provider, self.provider)

    def test_missing_credentials(self):
        self.sb.use_provider()
        self.sb.keys[self.env_key] = None
        r = self.run_fail()
        url = {"anthropic": "https://console.anthropic.com/settings/keys",
               "openai": "https://platform.openai.com/api-keys",
               "openrouter": "https://openrouter.ai/keys",
               "google": "https://aistudio.google.com/app/apikey"}[self.provider]
        key = self.env_key
        self.assertEqual(r.json["error"], (
            "%s is not set. Create an API key at %s, then export it with `export %s=\"your-api-key\"`. "
            "Run `neo doctor` to check your setup") % (key, url, key))
        self.assertEqual(r.json["provider"], self.provider)
        self.assertEqual(r.json["model"], self.default_model)
        self.assertEqual(r.stderr, "")
        self.assert_no_requests()

    def test_blank_credentials_count_as_missing(self):
        self.sb.use_provider()
        self.sb.keys[self.env_key] = "   "
        r = self.run_fail()
        self.assertTrue(r.json["error"].startswith(self.env_key + " is not set. "))
        self.assert_no_requests()

    def test_other_providers_keys_are_not_needed(self):
        self.sb.use_provider()
        for name in wire.ENV_KEYS.values():
            if name != self.env_key:
                self.sb.keys[name] = None
        self.fake.script(reply("ok"))
        self.run_ok()


class AnthropicWire(Case):
    provider = "anthropic"

    def test_request_shape(self):
        self.fake.script(reply("ok"))
        self.run_ok()
        body = self.fake.requests[0].body
        self.assertIs(body["stream"], True)
        self.assertEqual(body["max_tokens"], 16384)
        self.assertEqual(set(body), {"model", "system", "messages", "tools", "max_tokens", "stream"})

    def test_prompt_caching_breakpoints(self):
        self.sb.write("a.txt", "x\n")
        self.fake.script(reply("", tool("c1", "read_file", path="a.txt")), reply("ok"))
        self.run_ok()
        for req in self.fake.requests:
            system = req.body["system"]
            self.assertEqual(len(system), 2, "base block plus the environment block")
            self.assertEqual(system[0].get("cache_control"), {"type": "ephemeral"})
            self.assertNotIn("cache_control", system[1])
            self.assertTrue(system[1]["text"].startswith("\n\n# Environment\n"))
            blocks = [b for m in req.body["messages"] for b in m["content"]]
            marked = [b for b in blocks if "cache_control" in b]
            self.assertEqual(len(marked), 1, "one rolling conversation breakpoint")
            self.assertIs(marked[0], blocks[-1], "the breakpoint is on the very last block")
            self.assertEqual(marked[0]["cache_control"], {"type": "ephemeral"})

    def test_prompt_caching_disabled(self):
        self.sb.use_provider(extra="features:\n  prompt_caching: false\n")
        self.fake.script(reply("ok"))
        self.run_ok()
        self.assertNotIn("cache_control", json.dumps(self.fake.requests[0].body))

    def test_stream_error_event_is_retried(self):
        sse = 'event: error\ndata: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}\n\n'
        self.fake.script(Raw(sse, headers={"Content-Type": "text/event-stream"}, streamed=True), reply("recovered"))
        r = self.run_ok()
        self.assertEqual(r.json["final"], "recovered")
        self.assertEqual(len(self.fake.requests), 2)

    def test_unknown_events_and_blocks_are_tolerated(self):
        events = wire.anthropic_events(reply("visible"))
        events.insert(2, {"type": "content_block_start", "index": 7,
                          "content_block": {"type": "thinking", "thinking": ""}})
        events.insert(3, {"type": "content_block_delta", "index": 7,
                          "delta": {"type": "thinking_delta", "thinking": "hmm"}})
        events.insert(4, {"type": "content_block_stop", "index": 7})
        events.insert(5, {"type": "some_future_event", "payload": [1, 2, 3]})
        # Shift the text block after the unknown one.
        for ev in events[6:]:
            if "index" in ev and ev["index"] != 7:
                ev["index"] += 8
        sse = "".join("event: %s\ndata: %s\n\n" % (e["type"], json.dumps(e)) for e in events)
        self.fake.script(Raw(": comment line\n\n" + sse, headers={"Content-Type": "text/event-stream"}, streamed=True),
                         )
        r = self.run_ok()
        self.assertEqual(r.json["final"], "visible")

    def test_unknown_stop_reason_fails(self):
        self.fake.script(reply("half", stop="some_new_reason"))
        r = self.run_fail()
        self.assertEqual(r.json["error"], 'unexpected provider stop reason "some_new_reason" from anthropic')
        self.assertEqual(r.json["final"], "half")
        self.assertEqual(len(self.fake.requests), 1)

    def test_tool_use_stop_without_a_tool_call_fails(self):
        self.fake.script(reply("thinking", stop="tool_use"))
        r = self.run_fail()
        self.assertEqual(r.json["error"], "provider stopped for a tool call but sent none (from anthropic)")
        self.assertEqual(len(self.fake.requests), 1)

    def test_context_window_exceeded(self):
        self.fake.script(reply("cut", tool("x", "bash", command="touch should-not-run"),
                               stop="model_context_window_exceeded"))
        r = self.run_fail()
        self.assertEqual(r.json["error"], "response truncated: model context window exceeded")
        self.assertEqual(r.json["final"], "cut")
        self.assertFalse(self.sb.exists("should-not-run"), "tools of a truncated response must not run")
        self.assertEqual(r.json["tool_calls"], 0)

    def test_refusal_ends_the_turn_without_running_tools(self):
        self.fake.script(reply("I can't help with that.", tool("x", "bash", command="touch should-not-run"),
                               stop="refusal"))
        r = self.run_ok()
        self.assertEqual(r.json["final"], "I can't help with that.")
        self.assertFalse(self.sb.exists("should-not-run"))

    def test_pause_turn_continues(self):
        self.fake.script(reply("first part", stop="pause_turn"), reply("second part"))
        r = self.run_ok()
        self.assertEqual(r.json["final"], "first part\nsecond part")
        self.assertEqual(self.fake.requests[1].events, [
            {"kind": "user_text", "text": "go"}, {"kind": "assistant_text", "text": "first part"}])

    def test_stop_sequence_ends_the_turn(self):
        self.fake.script(reply("stopped", stop="stop_sequence"))
        self.assertEqual(self.run_ok().json["final"], "stopped")


class OpenAIWire(Case):
    provider = "openai"

    def test_request_shape(self):
        self.fake.script(reply("ok"))
        self.run_ok()
        body = self.fake.requests[0].body
        self.assertIs(body["store"], False)
        self.assertEqual(body["include"], ["reasoning.encrypted_content"])
        self.assertNotIn("stream", body)
        self.assertNotIn("tool_choice", body)
        self.assertNotIn("max_output_tokens", body)
        self.assertEqual(body["input"], [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}])
        self.assertTrue(all(t["type"] == "function" for t in body["tools"]))

    def test_system_blocks_are_joined_with_blank_lines(self):
        self.fake.script(reply("ok"))
        self.run_ok()
        self.assertIn("summarize what changed.\n\n\n\n# Environment\n", self.fake.requests[0].body["instructions"])

    def test_reasoning_items_are_replayed_verbatim(self):
        reasoning = {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "b64-opaque",
                     "future_field": {"kept": True}}
        dropped = {"type": "reasoning", "id": "rs_2", "summary": []}  # no encrypted_content: not replayable
        body = {"status": "completed", "output": [
            reasoning, dropped,
            {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": '{"command":"echo hi"}'}]}
        self.fake.script(Raw(json.dumps(body)), reply("ok"))
        self.run_ok()
        items = self.fake.requests[1].body["input"]
        self.assertEqual(items[1], reasoning)
        self.assertEqual([i["type"] for i in items], ["message", "reasoning", "function_call", "function_call_output"])

    def test_refusal_content_becomes_text(self):
        body = {"status": "completed", "output": [{"type": "message", "role": "assistant", "content": [
            {"type": "refusal", "refusal": "I won't do that."}]}]}
        self.fake.script(Raw(json.dumps(body)))
        self.assertEqual(self.run_ok().json["final"], "I won't do that.")

    def test_cached_tokens_do_not_break_decoding(self):
        self.fake.script(reply("ok", input_tokens=10, cache_read_tokens=90))
        self.run_ok()


class OpenRouterWire(Case):
    provider = "openrouter"

    def test_request_shape(self):
        self.fake.script(reply("ok"))
        self.run_ok()
        body = self.fake.requests[0].body
        self.assertEqual(body["tool_choice"], "auto")
        self.assertNotIn("max_tokens", body)
        self.assertNotIn("stream", body)
        self.assertEqual(body["messages"][0]["role"], "system")
        self.assertEqual(body["messages"][1], {"role": "user", "content": "go"})
        self.assertTrue(all(t["type"] == "function" for t in body["tools"]))

    def test_tool_messages(self):
        self.fake.script(reply("note", tool("c1", "bash", command="echo hi")), reply("ok"))
        self.run_ok()
        msgs = self.fake.requests[1].body["messages"]
        self.assertEqual(msgs[2], {"role": "assistant", "content": "note", "tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "bash", "arguments": '{"command":"echo hi"}'}}]})
        self.assertEqual(msgs[3], {"role": "tool", "tool_call_id": "c1", "content": "hi\n"})

    def test_no_choices(self):
        self.fake.script(Raw('{"choices": []}'))
        self.assertEqual(self.run_fail().json["error"], "chat completions: no choices returned")


class GoogleWire(Case):
    provider = "google"

    def test_request_shape(self):
        self.fake.script(reply("ok"))
        self.run_ok()
        req = self.fake.requests[0]
        self.assertEqual(req.path, "/v1beta/models/gemini-3.5-flash:generateContent")
        body = req.body
        self.assertEqual(set(body), {"systemInstruction", "contents", "tools"})
        self.assertEqual(body["contents"], [{"role": "user", "parts": [{"text": "go"}]}])
        self.assertNotIn("role", body["systemInstruction"])
        self.assertEqual(len(body["tools"]), 1)

    def test_model_is_path_escaped(self):
        self.sb.use_provider(model="tuned/my model")
        self.fake.script(reply("ok"))
        self.run_ok()
        self.assertEqual(self.fake.requests[0].path, "/v1beta/models/tuned%2Fmy%20model:generateContent")

    def test_function_response_shape(self):
        self.fake.script(reply("", tool("g1", "bash", command="echo hi"), tool("g2", "bash", command="exit 2")),
                         reply("ok"))
        self.run_ok()
        parts = self.fake.requests[1].body["contents"][2]["parts"]
        self.assertEqual(parts, [
            {"functionResponse": {"id": "g1", "name": "bash", "response": {"output": "hi\n"}}},
            {"functionResponse": {"id": "g2", "name": "bash", "response": {"error": "error: exit 2\n"}}}])

    def test_function_call_parts_are_replayed_verbatim(self):
        part = {"functionCall": {"name": "bash", "args": {"command": "echo hi"}}, "thoughtSignature": "sig-opaque",
                "futureField": 1}
        body = {"candidates": [{"content": {"role": "model", "parts": [
            {"text": "private", "thought": True, "thoughtSignature": "t-sig"}, part]}, "finishReason": "STOP"}]}
        self.fake.script(Raw(json.dumps(body)), reply("ok"))
        self.run_ok()
        contents = self.fake.requests[1].body["contents"]
        self.assertEqual(contents[1], {"role": "model", "parts": [
            {"text": "private", "thought": True, "thoughtSignature": "t-sig"}, part]})
        # A call without an id is answered by name, with no id on the wire.
        self.assertEqual(contents[2]["parts"], [
            {"functionResponse": {"name": "bash", "response": {"output": "hi\n"}}}])

    def test_calls_without_ids_get_distinct_results(self):
        body = {"candidates": [{"content": {"role": "model", "parts": [
            {"functionCall": {"name": "bash", "args": {"command": "echo one"}}},
            {"functionCall": {"name": "bash", "args": {"command": "echo two"}}}]}, "finishReason": "STOP"}]}
        self.fake.script(Raw(json.dumps(body)), reply("ok"))
        r = self.run_ok()
        self.assertEqual(r.json["tool_calls"], 2)
        parts = self.fake.requests[1].body["contents"][2]["parts"]
        self.assertEqual([p["functionResponse"]["response"] for p in parts], [{"output": "one\n"}, {"output": "two\n"}])

    def test_no_candidates(self):
        self.fake.script(Raw('{"candidates": []}'))
        self.assertEqual(self.run_fail().json["error"], "google: no candidates returned")

    def test_prompt_blocked(self):
        self.fake.script(Raw('{"promptFeedback": {"blockReason": "SAFETY"}}'))
        self.assertEqual(self.run_fail().json["error"], "google: prompt blocked with SAFETY")

    def test_abnormal_finish_reason(self):
        self.fake.script(Raw(json.dumps({"candidates": [{"content": {"parts": [{"text": "x"}]},
                                                         "finishReason": "MALFORMED_FUNCTION_CALL",
                                                         "finishMessage": "bad call"}]})))
        self.assertEqual(self.run_fail().json["error"],
                         "google: generation stopped with MALFORMED_FUNCTION_CALL: bad call")
