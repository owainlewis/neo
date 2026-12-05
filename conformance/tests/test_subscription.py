"""OpenAI ChatGPT/Codex subscription auth, driven by a stored credentials file."""

import base64
import json
import os
import stat
from datetime import datetime, timedelta, timezone

from neoconf.cases import Case, HttpError, Raw, reply, tool


def jwt(account):
    """An unsigned JWT-shaped access token carrying a ChatGPT account id."""
    claims = json.dumps({"https://api.openai.com/auth": {"chatgpt_account_id": account}}).encode()
    return "header." + base64.urlsafe_b64encode(claims).decode().rstrip("=") + ".signature"


def stamp(delta):
    return (datetime.now(timezone.utc) + delta).strftime("%Y-%m-%dT%H:%M:%SZ")


class Subscription(Case):
    configure = False

    def setUp(self):
        super().setUp()
        self.sb.config("provider: openai\nopenai_auth: subscription\n")
        self.sb.keys["OPENAI_API_KEY"] = None  # a subscription run must not need the API key

    def login(self, expires=timedelta(hours=1), refresh="refresh-1", access="access-1"):
        path = self.sb.write_home(".neo/auth.json", json.dumps({"openai-codex": {
            "access_token": access, "refresh_token": refresh, "expires_at": stamp(expires),
            "account_id": "acct_123"}}), mode=0o600)
        return path

    def test_request_goes_to_the_subscription_backend(self):
        self.login()
        self.fake.script(reply("Checking.", tool("c1", "bash", command="echo hi")), reply("done"))
        r = self.run_ok()
        # The adapter reports its own name; the configured provider id is "openai".
        self.assertEqual(r.json["provider"], "openai-codex")
        self.assertEqual(r.json["model"], "gpt-6.1-sol")
        self.assertEqual(r.json["final"], "Checking.\ndone")
        req = self.fake.requests[0]
        self.assertEqual(req.provider, "codex")
        self.assertEqual(req.host, "chatgpt.com")
        h = req.headers
        self.assertEqual(h.get("authorization"), "Bearer access-1")
        self.assertEqual(h.get("chatgpt-account-id"), "acct_123")
        self.assertEqual(h.get("originator"), "neo")
        self.assertEqual(h.get("openai-beta"), "responses=experimental")
        self.assertEqual(h.get("accept"), "text/event-stream")
        body = req.body
        self.assertIs(body["stream"], True)
        self.assertIs(body["store"], False)
        self.assertEqual(body["tool_choice"], "auto")
        self.assertEqual(body["include"], ["reasoning.encrypted_content"])
        self.assertEqual(self.fake.requests[1].last_tool_result()["content"], "hi\n")
        self.assertEqual(self.fake.other, [], "a fresh token needs no refresh")

    def test_not_logged_in(self):
        r = self.run_fail()
        self.assertEqual(r.json["error"], "OpenAI subscription credentials: not logged in: run `neo login`")
        self.assertEqual(r.json["provider"], "openai")
        self.assert_no_requests()

    def test_expired_without_refresh_token(self):
        self.login(expires=timedelta(hours=-1), refresh="")
        r = self.run_fail()
        self.assertEqual(r.json["error"], "OpenAI subscription credentials: session expired and no refresh token; "
                                          "run `neo login`")
        self.assert_no_requests()

    def test_expired_token_is_refreshed_and_stored(self):
        path = self.login(expires=timedelta(hours=-1))
        seen = []

        def token(req):
            seen.append(req)
            return 200, {"Content-Type": "application/json"}, {
                "access_token": jwt("acct_from_token"), "refresh_token": "refresh-2", "expires_in": 3600}

        self.fake.route("auth.openai.com", "POST", "/oauth/token", token)
        self.fake.script(reply("done"))
        self.run_ok()
        self.assertEqual(len(seen), 1)
        form = seen[0].raw.decode()
        self.assertIn("grant_type=refresh_token", form)
        self.assertIn("refresh_token=refresh-1", form)
        self.assertEqual(seen[0].headers.get("content-type"), "application/x-www-form-urlencoded")
        req = self.fake.requests[0]
        self.assertEqual(req.headers.get("authorization"), "Bearer " + jwt("acct_from_token"))
        self.assertEqual(req.headers.get("chatgpt-account-id"), "acct_from_token")
        stored = json.load(open(path))["openai-codex"]
        self.assertEqual(stored["access_token"], jwt("acct_from_token"))
        self.assertEqual(stored["refresh_token"], "refresh-2")
        self.assertEqual(stored["account_id"], "acct_from_token")
        self.assertEqual(stat.S_IMODE(os.stat(path).st_mode), 0o600)

    def test_refresh_returning_a_malformed_token(self):
        self.login(expires=timedelta(hours=-1))
        self.fake.route("auth.openai.com", "POST", "/oauth/token",
                        lambda req: (200, {"Content-Type": "application/json"},
                                     {"access_token": "opaque", "refresh_token": "r", "expires_in": 60}))
        r = self.run_fail()
        self.assertEqual(r.json["error"],
                         "OpenAI subscription credentials: refresh token: access token is not a JWT")
        self.assertEqual(self.fake.requests, [])

    def test_rejected_refresh_requires_login(self):
        self.login(expires=timedelta(hours=-1))
        self.fake.route("auth.openai.com", "POST", "/oauth/token",
                        lambda req: (401, {"Content-Type": "application/json"}, {"error": "invalid_grant"}))
        r = self.run_fail()
        self.assertTrue(r.json["error"].startswith("OpenAI subscription credentials: refresh token: "), r.json["error"])
        self.assertTrue(r.json["error"].endswith("run `neo login`"), r.json["error"])
        self.assertEqual(self.fake.requests, [])

    def test_auth_failure_hint(self):
        self.login()
        self.fake.script(HttpError(401, "token revoked"))
        r = self.run_fail()
        self.assertEqual(r.json["error"], "openai-codex 401 server_error: token revoked (run `neo login`)")

    def test_stream_failure_event(self):
        self.login()
        sse = 'data: {"type":"response.failed","response":{"error":{"message":"model overloaded"}}}\n\n'
        self.fake.script(Raw(sse, headers={"Content-Type": "text/event-stream"}, streamed=True))
        r = self.run_fail()
        self.assertEqual(r.json["error"], "openai-codex: model overloaded")

    def test_stream_without_completion(self):
        self.login()
        sse = 'data: {"type":"response.created","response":{}}\n\n'
        self.fake.script(Raw(sse, headers={"Content-Type": "text/event-stream"}, streamed=True))
        r = self.run_fail()
        self.assertEqual(r.json["error"], "openai-codex: stream ended without a completed response")

    def test_configured_model(self):
        self.sb.config("provider: openai\nopenai_auth: subscription\nmodel: gpt-custom\n")
        self.login()
        self.fake.script(reply("ok"))
        self.run_ok()
        self.assertEqual(self.fake.requests[0].model, "gpt-custom")

    def test_logout_removes_credentials(self):
        path = self.sb.write_home(".neo/auth.json", json.dumps({
            "openai-codex": {"access_token": "a", "refresh_token": "r", "expires_at": stamp(timedelta(hours=1)),
                             "account_id": "acct"},
            "other-provider": {"access_token": "keep", "refresh_token": "", "expires_at": stamp(timedelta(hours=1)),
                               "account_id": ""}}), mode=0o600)
        r = self.sb.neo("logout")
        self.assertEqual((r.code, r.stdout, r.stderr), (0, "Logged out of OpenAI subscription.\n", ""))
        stored = json.load(open(path))
        self.assertEqual(list(stored), ["other-provider"])
        self.assertEqual(stored["other-provider"]["access_token"], "keep")
        self.assertEqual(stat.S_IMODE(os.stat(path).st_mode), 0o600)
        r = self.run_fail()
        self.assertIn("not logged in", r.json["error"])

    def test_corrupt_credentials_file(self):
        path = self.sb.write_home(".neo/auth.json", "{nope")
        r = self.run_fail()
        self.assertTrue(r.json["error"].startswith("OpenAI subscription credentials: parse %s: " % path),
                        r.json["error"])
