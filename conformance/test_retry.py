"""Retry, backoff and stream-failure handling."""

import json

from harness import NeoTest, call, expand_providers, per_provider

OVERLOADED = {"error": {"type": "overloaded_error", "message": "Overloaded"}}
FAST = {"Retry-After": "0"}


def gap(sb, a, b):
    return sb.requests[b]["time"] - sb.requests[a]["time"]


@expand_providers
class Retries(NeoTest):
    @per_provider
    def test_429_then_success(self, provider):
        sb = self.sandbox([{"status": 429, "headers": FAST, "body": OVERLOADED}, {"text": "recovered"}], provider=provider)
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual(r.json["final"], "recovered")
        self.assertScriptConsumed(sb)
        self.assertEqual(sb.requests[0]["raw"], sb.requests[1]["raw"])

    @per_provider
    def test_5xx_statuses_are_retried(self, provider):
        sb = self.sandbox([{"status": 500, "headers": FAST, "body": OVERLOADED},
                           {"status": 502, "headers": FAST, "body": "bad gateway"},
                           {"status": 503, "headers": FAST, "body": OVERLOADED},
                           {"status": 529, "headers": FAST, "body": OVERLOADED},
                           {"text": "recovered"}], provider=provider)
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertScriptConsumed(sb)

    @per_provider
    def test_gives_up_after_five_attempts(self, provider):
        sb = self.sandbox([{"status": 503, "headers": FAST, "body": OVERLOADED}] * 5 + [{"text": "never"}],
                          provider=provider)
        r = sb.run_json("hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["error"], "%s 503 overloaded_error: Overloaded" % provider)
        self.assertEqual(len(sb.requests), 5)
        self.assertEqual(sb.fake.unexpected, [])

    @per_provider
    def test_408_is_retried_only_by_google(self, provider):
        sb = self.sandbox([{"status": 408, "headers": FAST, "body": {"error": {"message": "timeout"}}}, {"text": "ok"}],
                          provider=provider)
        r = sb.run_json("hi")
        if provider == "google":
            self.assertOK(r)
            self.assertEqual(len(sb.requests), 2)
        else:
            self.assertEqual(r.code, 1)
            self.assertEqual(r.json["error"], "%s 408: timeout" % provider)
            self.assertEqual(len(sb.requests), 1)

    @per_provider
    def test_dropped_connection_is_retried(self, provider):
        sb = self.sandbox([{"disconnect": True}, {"text": "recovered"}], provider=provider)
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual(len(sb.requests), 2)
        self.assertGreaterEqual(gap(sb, 0, 1), 0.45)

    @per_provider
    def test_retry_mid_conversation_does_not_repeat_tools(self, provider):
        sb = self.sandbox([{"tool_calls": [call("c1", "bash", command="echo run >> log.txt")]},
                           {"status": 503, "headers": FAST, "body": OVERLOADED},
                           {"text": "done"}], provider=provider)
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual(r.json["tool_calls"], 1)
        self.assertEqual(sb.read("log.txt"), "run\n")
        self.assertEqual(sb.requests[1]["raw"], sb.requests[2]["raw"])


class Backoff(NeoTest):
    def test_exponential_backoff_without_retry_after(self):
        # 500ms base, doubled per attempt, plus up to 50% jitter.
        sb = self.sandbox([{"status": 503, "body": OVERLOADED}, {"status": 503, "body": OVERLOADED}, {"text": "ok"}])
        r = sb.run_json("hi")
        self.assertOK(r)
        first, second = gap(sb, 0, 1), gap(sb, 1, 2)
        self.assertGreaterEqual(first, 0.45)
        self.assertLess(first, 1.2)
        self.assertGreaterEqual(second, 0.95)
        self.assertLess(second, 2.0)

    def test_retry_after_seconds_header_is_honoured(self):
        sb = self.sandbox([{"status": 429, "headers": {"Retry-After": "2"}, "body": OVERLOADED}, {"text": "ok"}])
        self.assertOK(sb.run_json("hi"))
        self.assertGreaterEqual(gap(sb, 0, 1), 1.9)
        self.assertLess(gap(sb, 0, 1), 3.0)

    def test_retry_after_zero_skips_the_backoff(self):
        sb = self.sandbox([{"status": 429, "headers": FAST, "body": OVERLOADED}, {"text": "ok"}])
        self.assertOK(sb.run_json("hi"))
        self.assertLess(gap(sb, 0, 1), 0.3)

    def test_retry_after_http_date_in_the_past_means_now(self):
        sb = self.sandbox([{"status": 429, "headers": {"Retry-After": "Wed, 21 Oct 2015 07:28:00 GMT"}, "body": OVERLOADED},
                           {"text": "ok"}])
        self.assertOK(sb.run_json("hi"))
        self.assertLess(gap(sb, 0, 1), 0.3)

    def test_unparseable_or_negative_retry_after_falls_back_to_backoff(self):
        for value in ("soon", "-1"):
            sb = self.sandbox([{"status": 429, "headers": {"Retry-After": value}, "body": OVERLOADED}, {"text": "ok"}])
            self.assertOK(sb.run_json("hi"))
            self.assertGreaterEqual(gap(sb, 0, 1), 0.45, value)

    def test_anthropic_retry_after_in_the_error_body(self):
        body = dict(OVERLOADED, retry_after=0)
        sb = self.sandbox([{"status": 529, "body": body}, {"status": 529, "body": dict(OVERLOADED, retry_after="0")},
                           {"text": "ok"}])
        self.assertOK(sb.run_json("hi"))
        self.assertLess(gap(sb, 0, 1), 0.3)
        self.assertLess(gap(sb, 1, 2), 0.3)

    def test_body_retry_after_is_anthropic_only(self):
        sb = self.sandbox([{"status": 503, "body": dict(OVERLOADED, retry_after=0)}, {"text": "ok"}], provider="openai")
        self.assertOK(sb.run_json("hi"))
        self.assertGreaterEqual(gap(sb, 0, 1), 0.45)

    def test_run_timeout_interrupts_the_backoff(self):
        sb = self.sandbox([{"status": 429, "headers": {"Retry-After": "20"}, "body": OVERLOADED}, {"text": "never"}])
        r = sb.run_json("hi", "--timeout", "1s")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["error"], "context deadline exceeded")
        self.assertLess(r.elapsed, 5)
        self.assertEqual(len(sb.requests), 1)

    def test_run_timeout_interrupts_a_slow_response(self):
        sb = self.sandbox([{"delay": 6, "text": "late"}])
        r = sb.run_json("hi", "--timeout", "1s")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.json["ok"], False)
        self.assertEqual(r.json["error"], "context deadline exceeded")
        self.assertLess(r.elapsed, 5)


def ev(name, data):
    return "event: %s\ndata: %s\n\n" % (name, json.dumps(data))


START = ev("message_start", {"type": "message_start", "message": {"usage": {"input_tokens": 3}}})
TEXT = [ev("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ev("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "partial"}})]


class AnthropicStream(NeoTest):
    def test_mid_stream_disconnect_is_retried(self):
        sb = self.sandbox([{"reply_partial": {"text": "this reply is cut off"}}, {"text": "complete reply"}])
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual(r.json["final"], "complete reply")
        self.assertEqual(len(sb.requests), 2)

    def test_stream_that_ends_cleanly_without_message_stop_is_retried(self):
        sb = self.sandbox([{"sse": [START] + TEXT, "terminate": True}, {"text": "complete reply"}])
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual(r.json["final"], "complete reply")
        self.assertEqual(len(sb.requests), 2)

    def test_error_event_is_retried(self):
        sb = self.sandbox([{"sse": [START, ev("error", {"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}})]},
                           {"text": "complete reply"}])
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual(len(sb.requests), 2)

    def test_malformed_event_is_fatal_and_not_retried(self):
        sb = self.sandbox([{"sse": [START, "event: content_block_delta\ndata: {not json\n\n"]}, {"text": "never"}])
        r = sb.run_json("hi")
        self.assertEqual(r.code, 1)
        self.assertTrue(r.json["error"].startswith("decode stream event: "), r.json["error"])
        self.assertTrue(r.json["error"].endswith(" (data: {not json)"), r.json["error"])
        self.assertEqual(len(sb.requests), 1)

    def test_partial_tool_call_is_never_executed(self):
        sb = self.sandbox([
            {"reply_partial": {"tool_calls": [call("c1", "bash", command="touch should-not-exist")] * 3}},
            {"text": "complete reply"}])
        r = sb.run_json("hi")
        self.assertOK(r)
        self.assertEqual(r.json["tool_calls"], 0)
        self.assertFalse(sb.exists("should-not-exist"))
