"""Black-box test harness for the neo conformance suite.

A test builds a Sandbox (temp HOME + temp working directory + scripted fake
provider), runs the binary named by $NEO_BIN, and asserts only on things a user
or a provider could observe: exit code, stdout, stderr, files on disk and the
requests the binary sent.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import time
import unittest

from fakeprovider import FakeProvider, make_certs

NEO_BIN = os.path.abspath(os.environ.get("NEO_BIN", "neo"))
_CERT_DIR = None

API_KEYS = {
    "anthropic": "ANTHROPIC_API_KEY",
    "openai": "OPENAI_API_KEY",
    "openrouter": "OPENROUTER_API_KEY",
    "google": "GOOGLE_API_KEY",
}
PROVIDERS = list(API_KEYS)


def certs() -> dict:
    global _CERT_DIR
    if _CERT_DIR is None:
        _CERT_DIR = os.environ.get("NEO_CONFORMANCE_CERTS") or tempfile.mkdtemp(prefix="neo-conf-certs-")
    return make_certs(_CERT_DIR)


class Result:
    def __init__(self, proc, elapsed):
        self.code = proc.returncode
        self.stdout = proc.stdout
        self.stderr = proc.stderr
        self.elapsed = elapsed
        self._json = None

    @property
    def json(self) -> dict:
        if self._json is None:
            self._json = json.loads(self.stdout)
        return self._json

    def __repr__(self):
        return "Result(code=%r, stdout=%r, stderr=%r)" % (self.code, self.stdout, self.stderr)


class Sandbox:
    """An isolated HOME and working directory wired to a scripted provider."""

    def __init__(self, script=None, provider="anthropic", config=None, git=False):
        # realpath: the binary reports its cwd after symlink resolution on
        # platforms where the temp dir is a symlink (macOS /tmp).
        self.base = os.path.realpath(tempfile.mkdtemp(prefix="neo-conf-"))
        self.home = os.path.join(self.base, "home")
        self.cwd = os.path.join(self.base, "work")
        os.makedirs(self.home)
        os.makedirs(self.cwd)
        if git:
            os.makedirs(os.path.join(self.cwd, ".git"))
        self.fake = FakeProvider(certs(), script or [])
        self.env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": self.home,
            "HTTPS_PROXY": self.fake.proxy_url,
            "https_proxy": self.fake.proxy_url,
            "SSL_CERT_FILE": self.fake.certs["ca"],
            "LANG": "C.UTF-8",
            "TZ": "UTC",
        }
        self.provider = provider
        if provider:
            self.env[API_KEYS[provider]] = "test-key-" + provider
        if config is None and provider:
            config = "provider: %s\n" % provider
        if config is not None:
            self.write("neo.yaml", config)

    # -- files ---------------------------------------------------------------

    def path(self, rel: str) -> str:
        return os.path.join(self.cwd, rel)

    def write(self, rel: str, content: str, base=None, mode=None) -> str:
        full = os.path.join(base or self.cwd, rel)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w", encoding="utf-8") as f:
            f.write(content)
        if mode is not None:
            os.chmod(full, mode)
        return full

    def write_home(self, rel: str, content: str) -> str:
        return self.write(rel, content, base=self.home)

    def read(self, rel: str) -> str:
        with open(self.path(rel), encoding="utf-8") as f:
            return f.read()

    def exists(self, rel: str) -> bool:
        return os.path.exists(self.path(rel))

    # -- running -------------------------------------------------------------

    def neo(self, *args, stdin=None, cwd=None, env=None, timeout=120) -> Result:
        full_env = dict(self.env)
        if env:
            for k, v in env.items():
                if v is None:
                    full_env.pop(k, None)
                else:
                    full_env[k] = v
        started = time.monotonic()
        proc = subprocess.run(
            [NEO_BIN, *args],
            input=stdin if stdin is not None else None,
            stdin=subprocess.DEVNULL if stdin is None else None,
            capture_output=True, text=True, cwd=cwd or self.cwd, env=full_env, timeout=timeout)
        return Result(proc, time.monotonic() - started)

    def run_json(self, prompt="go", *extra, **kw) -> Result:
        return self.neo("run", "--json", *extra, prompt, **kw)

    # -- recorded requests ---------------------------------------------------

    @property
    def requests(self) -> list:
        return self.fake.requests

    def close(self):
        self.fake.close()
        shutil.rmtree(self.base, ignore_errors=True)


# -- provider-neutral views of recorded requests ------------------------------

def system_text(req: dict) -> str:
    """The system prompt of a recorded request, whatever the wire format."""
    body, provider = req["body"], req["provider"]
    if provider == "anthropic":
        system = body.get("system", "")
        if isinstance(system, list):
            return "".join(b["text"] for b in system)
        return system or ""
    if provider in ("openai", "openai-codex"):
        return body.get("instructions", "")
    if provider == "openrouter":
        return "".join(m["content"] for m in body["messages"] if m["role"] == "system")
    if provider == "google":
        si = body.get("systemInstruction")
        return "".join(p.get("text", "") for p in si["parts"]) if si else ""
    raise AssertionError("unknown provider " + provider)


def tool_names(req: dict) -> list:
    body, provider = req["body"], req["provider"]
    if provider == "anthropic":
        return [t["name"] for t in body.get("tools", [])]
    if provider in ("openai", "openai-codex"):
        return [t["name"] for t in body.get("tools", [])]
    if provider == "openrouter":
        return [t["function"]["name"] for t in body.get("tools", [])]
    if provider == "google":
        return [d["name"] for t in body.get("tools", []) for d in t["functionDeclarations"]]
    raise AssertionError("unknown provider " + provider)


def tool_schemas(req: dict) -> dict:
    """name -> (description, JSON schema), whatever the wire format."""
    body, provider = req["body"], req["provider"]
    out = {}
    if provider == "anthropic":
        for t in body.get("tools", []):
            out[t["name"]] = (t["description"], t["input_schema"])
    elif provider in ("openai", "openai-codex"):
        for t in body.get("tools", []):
            out[t["name"]] = (t["description"], t["parameters"])
    elif provider == "openrouter":
        for t in body.get("tools", []):
            out[t["function"]["name"]] = (t["function"]["description"], t["function"]["parameters"])
    elif provider == "google":
        for t in body.get("tools", []):
            for d in t["functionDeclarations"]:
                out[d["name"]] = (d["description"], d["parameters"])
    return out


def tool_results(req: dict) -> list:
    """Tool results carried by a request as [(tool_use_id, content, is_error)].

    is_error is None for wire formats that cannot express it.
    """
    body, provider = req["body"], req["provider"]
    out = []
    if provider == "anthropic":
        for m in body["messages"]:
            for b in m["content"]:
                if b["type"] == "tool_result":
                    out.append((b["tool_use_id"], b.get("content", ""), bool(b.get("is_error", False))))
    elif provider in ("openai", "openai-codex"):
        for item in body["input"]:
            if item["type"] == "function_call_output":
                out.append((item["call_id"], item["output"], None))
    elif provider == "openrouter":
        for m in body["messages"]:
            if m["role"] == "tool":
                out.append((m["tool_call_id"], m.get("content", ""), None))
    elif provider == "google":
        for c in body["contents"]:
            for p in c["parts"]:
                fr = p.get("functionResponse")
                if fr:
                    resp = fr["response"]
                    is_err = "error" in resp
                    out.append((fr.get("id", ""), resp["error"] if is_err else resp["output"], is_err))
    return out


def last_tool_result(req: dict):
    results = tool_results(req)
    if not results:
        raise AssertionError("request carries no tool results: %s" % json.dumps(req["body"])[:2000])
    return results[-1]


def user_texts(req: dict) -> list:
    """Plain user text blocks of a request, in order."""
    body, provider = req["body"], req["provider"]
    out = []
    if provider == "anthropic":
        for m in body["messages"]:
            if m["role"] == "user":
                out += [b["text"] for b in m["content"] if b["type"] == "text"]
    elif provider in ("openai", "openai-codex"):
        for item in body["input"]:
            if item["type"] == "message" and item["role"] == "user":
                out += [p["text"] for p in item["content"] if p["type"] == "input_text"]
    elif provider == "openrouter":
        for m in body["messages"]:
            if m["role"] == "user":
                out.append(m["content"] if isinstance(m["content"], str)
                           else "".join(p.get("text", "") for p in m["content"]))
    elif provider == "google":
        for c in body["contents"]:
            if c.get("role") == "user":
                out += [p["text"] for p in c["parts"] if "text" in p]
    return out


def call(id_, name, **input_):
    return {"id": id_, "name": name, "input": input_}


class NeoTest(unittest.TestCase):
    """Base class: sandboxes are closed automatically."""

    maxDiff = None

    def sandbox(self, *args, **kw) -> Sandbox:
        sb = Sandbox(*args, **kw)
        self.addCleanup(sb.close)
        return sb

    def assertOK(self, result: Result):
        self.assertEqual(result.code, 0, result)
        self.assertTrue(result.json["ok"], result)

    def assertScriptConsumed(self, sb: Sandbox):
        self.assertEqual(sb.fake.script, [], "scripted responses were not all requested")
        self.assertEqual(sb.fake.unexpected, [], "binary made more requests than scripted")


def per_provider(fn):
    """Mark a test method taking (self, provider); see expand_providers."""
    fn._per_provider = True
    return fn


def expand_providers(cls):
    """Turn each @per_provider method into one test method per provider."""
    for name, fn in list(vars(cls).items()):
        if not getattr(fn, "_per_provider", False):
            continue
        delattr(cls, name)
        for provider in PROVIDERS:
            def test(self, _fn=fn, _provider=provider):
                return _fn(self, _provider)
            test.__name__ = "%s__%s" % (name, provider)
            test.__doc__ = fn.__doc__
            setattr(cls, test.__name__, test)
    return cls
