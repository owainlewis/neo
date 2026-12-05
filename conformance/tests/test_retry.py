"""Retry, backoff and HTTP error reporting, per provider."""

from neoconf.cases import Case, Drop, HttpError, Raw, each_provider, reply, serial, tool

NOW = {"Retry-After": "0"}  # an explicit "retry immediately" hint keeps tests fast

# How each provider's error envelope surfaces its type in the message.
DEFAULT_KIND = {"anthropic": " api_error", "openai": " server_error", "openrouter": "", "google": " INTERNAL"}
KEY_HINT = {"anthropic": "check ANTHROPIC_API_KEY", "openai": "check OPENAI_API_KEY",
            "openrouter": "check OPENROUTER_API_KEY", "google": "check GOOGLE_API_KEY"}


def gaps(fake):
    return [b.time - a.time for a, b in zip(fake.requests, fake.requests[1:])]


@each_provider
class Retry(Case):
    def test_429_is_retried(self):
        self.fake.script(HttpError(429, "slow down", headers=NOW), reply("recovered"))
        r = self.run_ok()
        self.assertEqual(r.json["final"], "recovered")
        self.assertEqual(len(self.fake.requests), 2)
        self.assertEqual(self.fake.requests[0].raw, self.fake.requests[1].raw, "the retry resends the same body")

    def test_5xx_is_retried(self):
        self.fake.script(HttpError(500, "a", headers=NOW), HttpError(502, "b", headers=NOW),
                         HttpError(503, "c", headers=NOW), HttpError(529, "d", headers=NOW), reply("recovered"))
        r = self.run_ok()
        self.assertEqual(len(self.fake.requests), 5)

    def test_retries_are_exhausted_after_five_attempts(self):
        self.fake.script(*[HttpError(500, "boom %d" % i, headers=NOW) for i in range(1, 8)])
        r = self.run_fail()
        self.assertEqual(len(self.fake.requests), 5, "one attempt plus four retries")
        self.assertEqual(r.json["error"], "%s 500%s: boom 5" % (self.provider, DEFAULT_KIND[self.provider]))
        self.assertEqual(self.fake.remaining(), 2)

    def test_client_errors_are_not_retried(self):
        for status in (400, 404, 422):
            before = len(self.fake.requests)
            self.fake.script(HttpError(status, "rejected"))
            r = self.run_fail()
            self.assertEqual(len(self.fake.requests) - before, 1, status)
            self.assertEqual(r.json["error"],
                             "%s %d%s: rejected" % (self.provider, status, DEFAULT_KIND[self.provider]))

    def test_error_type_is_reported(self):
        kind = "RESOURCE_EXHAUSTED" if self.provider == "google" else "invalid_request_error"
        self.fake.script(HttpError(400, "max_tokens is too large", kind=kind))
        r = self.run_fail()
        if self.provider == "openrouter":
            want = "openrouter 400: max_tokens is too large"  # its envelope carries a numeric code, no type
        else:
            want = "%s 400 %s: max_tokens is too large" % (self.provider, kind)
        self.assertEqual(r.json["error"], want)

    def test_auth_failures_name_the_credential(self):
        for status in (401, 403):
            before = len(self.fake.requests)
            self.fake.script(HttpError(status, "invalid key"))
            r = self.run_fail()
            self.assertEqual(len(self.fake.requests) - before, 1)
            self.assertEqual(r.json["error"], "%s %d%s: invalid key (%s)" % (
                self.provider, status, DEFAULT_KIND[self.provider], KEY_HINT[self.provider]))

    def test_request_timeout_status(self):
        self.fake.script(HttpError(408, "took too long"), reply("recovered"))
        if self.provider == "google":
            r = self.run_ok()
            self.assertEqual(len(self.fake.requests), 2, "Gemini retries 408")
        else:
            r = self.run_fail()
            self.assertEqual(len(self.fake.requests), 1)
            self.assertEqual(r.json["error"], "%s 408%s: took too long" % (self.provider, DEFAULT_KIND[self.provider]))

    def test_non_json_error_body_is_excerpted(self):
        html = "<html>\n  <body>Bad   Gateway\n\n nginx</body>\n</html>"
        self.fake.script(*[HttpError(502, body=html, headers={"Content-Type": "text/html", "Retry-After": "0"})] * 5)
        r = self.run_fail()
        self.assertEqual(r.json["error"], "%s 502: <html> <body>Bad Gateway nginx</body> </html>" % self.provider)

    def test_long_error_body_is_cut_at_200_characters(self):
        self.fake.script(HttpError(400, body="é" * 300, headers={"Content-Type": "text/plain"}))
        r = self.run_fail()
        self.assertEqual(r.json["error"], "%s 400: %s…" % (self.provider, "é" * 200))

    @serial
    def test_exponential_backoff_without_a_hint(self):
        self.fake.script(HttpError(503, "busy"), HttpError(503, "busy"), reply("recovered"))
        self.run_ok()
        first, second = gaps(self.fake)
        # 500ms then 1s, each with up to +50% jitter.
        self.assertGreaterEqual(first, 0.45)
        self.assertLess(first, 1.0)
        self.assertGreaterEqual(second, 0.95)
        self.assertLess(second, 1.9)

    @serial
    def test_retry_after_header_is_honoured(self):
        self.fake.script(HttpError(429, "slow down", headers={"Retry-After": "1"}), reply("recovered"))
        self.run_ok()
        (gap,) = gaps(self.fake)
        self.assertGreaterEqual(gap, 0.95)
        self.assertLess(gap, 1.6)

    @serial
    def test_invalid_retry_after_falls_back_to_backoff(self):
        self.fake.script(HttpError(429, "slow down", headers={"Retry-After": "soon"}), reply("recovered"))
        self.run_ok()
        (gap,) = gaps(self.fake)
        self.assertGreaterEqual(gap, 0.45)
        self.assertLess(gap, 1.0)

    def test_connection_closed_before_response_is_retried(self):
        self.fake.script(Drop("before"), reply("recovered"))
        r = self.run_ok()
        self.assertEqual(len(self.fake.requests), 2)
        self.assertEqual(r.json["final"], "recovered")

    def test_mid_response_disconnect_is_retried(self):
        self.fake.script(Drop("mid"), reply("recovered"))
        r = self.run_ok()
        self.assertEqual(len(self.fake.requests), 2)
        self.assertEqual(r.json["final"], "recovered")

    def test_retry_inside_a_tool_loop(self):
        self.fake.script(reply("", tool("c1", "bash", command="echo once >> ran.log")),
                         HttpError(500, "blip", headers=NOW), reply("done"))
        r = self.run_ok()
        self.assertEqual(self.sb.read("ran.log"), "once\n", "a retried request must not re-run tools")
        self.assertEqual(r.json["tool_calls"], 1)
        self.assertEqual(len(self.fake.requests), 3)


class AnthropicRetry(Case):
    provider = "anthropic"

    @serial
    def test_retry_after_in_the_error_body(self):
        body = {"type": "error", "error": {"type": "rate_limit_error", "message": "slow"}, "retry_after": 1}
        self.fake.script(HttpError(429, body=body), reply("recovered"))
        self.run_ok()
        (gap,) = gaps(self.fake)
        self.assertGreaterEqual(gap, 0.95)
        self.assertLess(gap, 1.6)

    @serial
    def test_header_wins_over_body_hint(self):
        body = {"type": "error", "error": {"type": "rate_limit_error", "message": "slow"}, "retry_after": 5}
        self.fake.script(HttpError(429, body=body, headers=NOW), reply("recovered"))
        self.run_ok()
        self.assertLess(gaps(self.fake)[0], 0.4)

    def test_stream_that_ends_early_is_retried(self):
        sse = ('event: message_start\ndata: {"type":"message_start","message":{"usage":{"input_tokens":3}}}\n\n'
               'event: content_block_start\ndata: {"type":"content_block_start","index":0,'
               '"content_block":{"type":"text","text":""}}\n\n'
               'event: content_block_delta\ndata: {"type":"content_block_delta","index":0,'
               '"delta":{"type":"text_delta","text":"half an ans"}}\n\n')
        self.fake.script(Raw(sse, headers={"Content-Type": "text/event-stream"}, streamed=True), reply("whole answer"))
        r = self.run_ok()
        self.assertEqual(r.json["final"], "whole answer", "a truncated stream must never be taken as an answer")
        self.assertEqual(len(self.fake.requests), 2)

    def test_stream_that_always_ends_early_fails_loudly(self):
        sse = 'event: message_start\ndata: {"type":"message_start","message":{"usage":{"input_tokens":3}}}\n\n'
        self.fake.script(*[Raw(sse, headers={"Content-Type": "text/event-stream"}, streamed=True)] * 5)
        r = self.run_fail(timeout=60)
        self.assertEqual(r.json["error"], "anthropic: stream ended before the response was complete")
        self.assertEqual(len(self.fake.requests), 5)
        self.assertNotIn("final", r.json)
