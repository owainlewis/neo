"""Context compaction: when it triggers and what the provider sees."""

from harness import NeoTest, call, expand_providers, per_provider, system_text, tool_names, tool_results, user_texts

SUMMARY_SYSTEM = """You summarize coding agent transcripts. Produce a compact summary that preserves:
- the user's goal and any constraints they stated,
- decisions already made and why,
- files created or changed, and commands run,
- unresolved errors or open questions,
- enough recent context for the agent to continue seamlessly.

Drop repeated logs, obsolete exploration, and large tool output once its conclusion is captured. Write plain prose; do not address the user."""
INSTRUCTION = "Summarize the conversation above following your instructions. Reply with only the summary."
PREAMBLE = "[Earlier conversation was compacted to fit the context window. Summary of what happened so far:]\n\n"
CONFIG = "provider: %s\ncompaction:\n  context_window_tokens: 1000\n"


def tool_turn(i, input_tokens):
    return {"tool_calls": [call("c%d" % i, "bash", command="echo step-%d" % i)], "usage": {"input": input_tokens}}


@expand_providers
class Compaction(NeoTest):
    @per_provider
    def test_compacts_once_reported_prompt_reaches_70_percent(self, provider):
        # 11 tool turns leave 23 messages (prompt + 11 call/result pairs). The
        # 11th response reports 700 prompt tokens = 70% of the 1000 window, so
        # the next turn first summarises everything but the most recent 20.
        script = [tool_turn(i, 699) for i in range(1, 11)] + [tool_turn(11, 700)]
        script += [{"text": "  The user asked for eleven steps; three are summarised.  ", "usage": {"input": 50}},
                   {"text": "All steps done.", "usage": {"input": 100}}]
        sb = self.sandbox(script, provider=provider, config=CONFIG % provider)
        r = sb.run_json("run eleven steps")
        self.assertOK(r)
        self.assertEqual(r.json["final"], "All steps done.")
        self.assertEqual(r.json["tool_calls"], 11)
        self.assertScriptConsumed(sb)
        self.assertEqual(len(sb.requests), 13)

        summary_req, next_req = sb.requests[11], sb.requests[12]
        # The summary request: dedicated system prompt, no tools, the head of
        # the transcript (prompt + first call/result pair).
        self.assertEqual(tool_names(summary_req), [])
        self.assertEqual(system_text(summary_req), SUMMARY_SYSTEM + "\n\n" + INSTRUCTION)
        self.assertEqual(user_texts(summary_req), ["run eleven steps"])
        self.assertEqual([i for i, _, _ in tool_results(summary_req)], ["c1"])
        if provider != "google":
            self.assertEqual(summary_req["body"]["model"], next_req["body"]["model"])

        # The continued conversation starts with the summary, then the 20 most
        # recent messages (10 call/result pairs).
        self.assertEqual(user_texts(next_req), [PREAMBLE + "The user asked for eleven steps; three are summarised."])
        self.assertEqual([i for i, _, _ in tool_results(next_req)], ["c%d" % i for i in range(2, 12)])
        self.assertEqual(tool_names(next_req), ["bash", "edit_file", "glob", "grep", "read_file", "write_file"])
        self.assertTrue(system_text(next_req).startswith("You are neo, a coding agent"))

    def test_below_threshold_does_not_compact(self):
        script = [tool_turn(i, 699) for i in range(1, 13)] + [{"text": "done", "usage": {"input": 699}}]
        sb = self.sandbox(script, config=CONFIG % "anthropic")
        r = sb.run_json("run steps")
        self.assertOK(r)
        self.assertEqual(len(sb.requests), 13)
        self.assertEqual(len(tool_results(sb.requests[12])), 12)

    def test_cached_tokens_count_towards_the_prompt_size(self):
        script = [tool_turn(i, 10) for i in range(1, 11)]
        script.append({"tool_calls": [call("c11", "bash", command="true")],
                       "usage": {"input": 100, "cache_read": 400, "cache_write": 200}})
        script += [{"text": "summary"}, {"text": "done"}]
        sb = self.sandbox(script, config=CONFIG % "anthropic")
        self.assertOK(sb.run_json("go"))
        self.assertEqual(user_texts(sb.requests[12]), [PREAMBLE + "summary"])

    def test_short_transcripts_are_never_compacted(self):
        # 21 messages would be needed; 9 tool turns leave only 19.
        script = [tool_turn(i, 5000) for i in range(1, 10)] + [{"text": "done", "usage": {"input": 5000}}]
        sb = self.sandbox(script, config=CONFIG % "anthropic")
        self.assertOK(sb.run_json("go"))
        self.assertEqual(len(sb.requests), 10)

    def test_default_window_is_200k(self):
        script = [tool_turn(i, 139999) for i in range(1, 12)] + [{"text": "done"}]
        sb = self.sandbox(script)
        self.assertOK(sb.run_json("go"))
        self.assertEqual(len(sb.requests), 12)
        script = [tool_turn(i, 140000) for i in range(1, 12)] + [{"text": "summary"}, {"text": "done"}]
        sb = self.sandbox(script)
        self.assertOK(sb.run_json("go"))
        self.assertEqual(user_texts(sb.requests[12]), [PREAMBLE + "summary"])

    def test_summary_request_is_uncached_plain_system(self):
        script = [tool_turn(i, 900) for i in range(1, 12)] + [{"text": "summary"}, {"text": "done"}]
        sb = self.sandbox(script, config=CONFIG % "anthropic")
        self.assertOK(sb.run_json("go"))
        body = sb.requests[11]["body"]
        self.assertEqual(body["system"], SUMMARY_SYSTEM + "\n\n" + INSTRUCTION)
        self.assertNotIn("cache_control", str(body))
        self.assertNotIn("tools", body)
        self.assertEqual(body["max_tokens"], 16384)
        # Once compacted, the transcript is back under the threshold and is
        # not summarised again on the following turn.
        self.assertEqual(len(sb.requests), 13)

    def test_failed_summary_fails_the_run(self):
        script = [tool_turn(i, 900) for i in range(1, 12)]
        script.append({"status": 400, "body": {"error": {"type": "invalid_request_error", "message": "too long"}}})
        sb = self.sandbox(script, config=CONFIG % "anthropic")
        r = sb.run_json("go")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["error"], "compact transcript: anthropic 400 invalid_request_error: too long")
        self.assertNotIn("final", r.json)

    def test_empty_summary_fails_the_run(self):
        script = [tool_turn(i, 900) for i in range(1, 12)] + [{"text": "  \n"}]
        sb = self.sandbox(script, config=CONFIG % "anthropic")
        r = sb.run_json("go")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["error"], "compact transcript: summarization returned no text")
