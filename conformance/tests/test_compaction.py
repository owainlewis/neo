"""Context compaction: when it triggers and what the transcript becomes."""

from neoconf.cases import Case, each_provider, reply, tool

SUMMARY_SYSTEM = (
    "You summarize coding agent transcripts. Produce a compact summary that preserves:\n"
    "- the user's goal and any constraints they stated,\n"
    "- decisions already made and why,\n"
    "- files created or changed, and commands run,\n"
    "- unresolved errors or open questions,\n"
    "- enough recent context for the agent to continue seamlessly.\n\n"
    "Drop repeated logs, obsolete exploration, and large tool output once its conclusion is captured. "
    "Write plain prose; do not address the user.")
INSTRUCTION = "Summarize the conversation above following your instructions. Reply with only the summary."
PREAMBLE = "[Earlier conversation was compacted to fit the context window. Summary of what happened so far:]\n\n"

# The transcript must exceed 20 messages and the split must land on a completed
# tool exchange, which first happens before the 12th model call: by then the
# transcript is the prompt plus 11 call/result pairs (23 messages).
ROUNDS = 11


def tool_rounds(n, input_tokens):
    return [reply("", tool("c%d" % i, "bash", command="echo round %d" % i), input_tokens=input_tokens)
            for i in range(1, n + 1)]


@each_provider
class Compaction(Case):
    def configure_window(self, tokens):
        self.sb.use_provider(extra="compaction:\n  context_window_tokens: %d\n" % tokens)

    def test_compacts_once_the_prompt_reaches_70_percent(self):
        self.configure_window(1000)  # trigger at 700 prompt tokens
        self.fake.script(*tool_rounds(ROUNDS, input_tokens=700),
                         reply("  The user asked for eleven rounds; rounds 1 was run.  ", input_tokens=50),
                         reply("all rounds complete", input_tokens=100))
        r = self.run_ok("run eleven rounds")
        self.assertEqual(r.json["final"], "all rounds complete")
        self.assertEqual(r.json["tool_calls"], ROUNDS)
        self.assertEqual(len(self.fake.requests), ROUNDS + 2)

        summary_req = self.fake.requests[ROUNDS]
        self.assertEqual(summary_req.tools, [], "the summary request offers no tools")
        self.assertEqual(summary_req.model, self.default_model)
        # The head ends in a tool result, so the instruction rides in the
        # system prompt rather than as a second consecutive user message.
        self.assertEqual(summary_req.system, SUMMARY_SYSTEM + "\n\n" + INSTRUCTION)
        self.assertEqual([e["kind"] for e in summary_req.events], ["user_text", "tool_call", "tool_result"])
        self.assertEqual(summary_req.events[0]["text"], "run eleven rounds")
        self.assertEqual(summary_req.events[1]["id"], "c1")

        after = self.fake.requests[ROUNDS + 1]
        self.assertEqual(after.events[0], {
            "kind": "user_text",
            "text": PREAMBLE + "The user asked for eleven rounds; rounds 1 was run."})
        kinds = [e["kind"] for e in after.events[1:]]
        self.assertEqual(kinds, ["tool_call", "tool_result"] * (ROUNDS - 1), "the last 20 messages are kept verbatim")
        self.assertEqual(after.events[1]["id"], "c2")
        self.assertEqual(after.events[-1]["id"], "c%d" % ROUNDS)
        self.assertEqual(len(after.tools), 6, "normal requests still offer tools after compaction")
        self.assertNotIn("You summarize coding agent transcripts", after.system)

    def test_no_compaction_below_the_threshold(self):
        self.configure_window(1000)
        self.fake.script(*tool_rounds(ROUNDS, input_tokens=699), reply("done", input_tokens=699))
        self.run_ok()
        self.assertEqual(len(self.fake.requests), ROUNDS + 1)
        self.assertTrue(all(len(q.tools) == 6 for q in self.fake.requests))
        self.assertEqual(len(self.fake.requests[-1].events), 1 + 2 * ROUNDS)

    def test_short_transcripts_are_never_compacted(self):
        self.configure_window(1000)
        self.fake.script(*tool_rounds(9, input_tokens=50000), reply("done", input_tokens=50000))
        self.run_ok()
        self.assertEqual(len(self.fake.requests), 10)

    def test_default_window_is_200k(self):
        self.sb.use_provider()
        self.fake.script(*tool_rounds(ROUNDS, input_tokens=139999), reply("done"))
        self.run_ok()
        self.assertEqual(len(self.fake.requests), ROUNDS + 1)

    def test_default_window_triggers_at_140k(self):
        self.sb.use_provider()
        self.fake.script(*tool_rounds(ROUNDS, input_tokens=140000), reply("summary text"), reply("done"))
        self.run_ok()
        self.assertEqual(len(self.fake.requests), ROUNDS + 2)
        self.assertEqual(self.fake.requests[-1].events[0]["text"], PREAMBLE + "summary text")

    def test_cached_tokens_count_toward_the_prompt_size(self):
        if self.provider == "openrouter":
            self.skipTest("Chat Completions usage has no cached-token field")
        self.configure_window(1000)
        self.fake.script(*[reply("", tool("c%d" % i, "bash", command="true"), input_tokens=100, cache_read_tokens=600)
                           for i in range(1, ROUNDS + 1)],
                         reply("summary text"), reply("done"))
        self.run_ok()
        self.assertEqual(len(self.fake.requests), ROUNDS + 2)

    def test_empty_summary_fails_the_run(self):
        self.configure_window(1000)
        self.fake.script(*tool_rounds(ROUNDS, input_tokens=900), reply("   "))
        r = self.run_fail()
        self.assertEqual(r.json["error"], "compact transcript: summarization returned no text")
        self.assertNotIn("final", r.json)
        self.assertEqual(len(self.fake.requests), ROUNDS + 1)
