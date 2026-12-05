"""Base classes and helpers shared by the conformance tests."""

import json
import os
import sys
import unittest

from . import wire
from .fake import Delay, Drop, HttpError, Raw, Reply, ToolCall, reply, tool  # noqa: F401 (re-exported)
from .sandbox import Sandbox, scrub_json, scrub_result  # noqa: F401 (re-exported)

GOLDEN_DIR = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "golden")


class Case(unittest.TestCase):
    """One sandbox per test, configured for `provider` through neo.yaml."""

    provider = "anthropic"
    configure = True  # write a neo.yaml selecting the provider
    maxDiff = None

    def setUp(self):
        self.sb = Sandbox(self.provider)
        self.fake = self.sb.fake
        self.addCleanup(self.sb.close)
        if self.configure:
            self.sb.use_provider()

    # -- running ------------------------------------------------------------

    def run_ok(self, prompt="go", *flags, **kw):
        """Run headless and require success and a fully consumed script."""
        result = self.sb.run(prompt, *flags, **kw)
        self.assertEqual(result.code, 0, self.describe(result))
        self.assertTrue(result.json["ok"], self.describe(result))
        self.assert_script_consumed(result)
        return result

    def run_fail(self, prompt="go", *flags, **kw):
        """Run headless and require a reported failure (exit 1, ok=false)."""
        result = self.sb.run(prompt, *flags, **kw)
        self.assertEqual(result.code, 1, self.describe(result))
        self.assertFalse(result.json["ok"], self.describe(result))
        return result

    def one_tool(self, name, _prompt="go", **input):
        """Script a single tool call and return the tool_result the model saw."""
        self.fake.script(reply("", ToolCall("call_1", name, input)), reply("done"))
        self.result = self.sb.run(_prompt)
        self.assertEqual(self.result.code, 0, self.describe(self.result))
        self.assert_script_consumed(self.result)
        out = self.fake.requests[-1].last_tool_result()
        self.assertIsNotNone(out, "no tool_result was sent back to the provider")
        self.assertEqual(out["id"], "call_1")
        return out

    def tool_ok(self, name, **input):
        out = self.one_tool(name, **input)
        if out["is_error"] is not None:
            self.assertFalse(out["is_error"], out)
        self.assertEqual(self.result.json["tool_errors"], 0)
        return out["content"]

    def tool_err(self, name, **input):
        out = self.one_tool(name, **input)
        if out["is_error"] is not None:
            self.assertTrue(out["is_error"], out)
        self.assertEqual(self.result.json["tool_errors"], 1)
        return out["content"]

    # -- assertions ---------------------------------------------------------

    def describe(self, result):
        return "\nexit=%s\nstdout=%s\nstderr=%s\nfake notes=%s\nrequests=%d exhausted=%d remaining=%d" % (
            result.code, result.stdout, result.stderr, self.fake.notes,
            len(self.fake.requests), self.fake.exhausted, self.fake.remaining())

    def assert_script_consumed(self, result=None):
        msg = self.describe(result) if result else None
        self.assertEqual(self.fake.exhausted, 0, msg)
        self.assertEqual(self.fake.remaining(), 0, msg)

    def assert_no_requests(self):
        self.assertEqual(self.fake.requests, [])
        self.assertEqual(self.fake.connects, [], "the binary opened a connection it should not have")

    def assert_golden(self, name, value):
        """Compare a JSON value with golden/<name>.json.

        NEOCONF_UPDATE_GOLDEN=1 rewrites the file from the binary under test;
        only do that against the reference (Go) binary.
        """
        path = os.path.join(GOLDEN_DIR, name + ".json")
        if os.environ.get("NEOCONF_UPDATE_GOLDEN") == "1":
            with open(path, "w") as f:
                json.dump(value, f, indent=2, sort_keys=True, ensure_ascii=False)
                f.write("\n")
        with open(path) as f:
            want = json.load(f)
        self.assertEqual(json.loads(json.dumps(value)), want, "differs from golden/%s.json" % name)

    @property
    def env_key(self):
        return wire.ENV_KEYS[self.provider]

    @property
    def default_model(self):
        return wire.DEFAULT_MODELS[self.provider]


def each_provider(cls):
    """Class decorator: run every test in cls once per provider.

    Generates `<Name>_<provider>` subclasses in the defining module and unbinds
    the undecorated name so the loader does not collect it twice.
    """
    module = sys.modules[cls.__module__]
    for provider in wire.PROVIDERS:
        name = "%s_%s" % (cls.__name__, provider)
        sub = type(name, (cls,), {"provider": provider, "__module__": cls.__module__, "__qualname__": name})
        setattr(module, name, sub)
    return None


def only(*providers):
    """Method decorator: skip unless the case's provider is listed."""
    def deco(fn):
        def wrapper(self, *a, **kw):
            if self.provider not in providers:
                self.skipTest("not applicable to %s" % self.provider)
            return fn(self, *a, **kw)
        wrapper.__name__ = fn.__name__
        wrapper.__doc__ = fn.__doc__
        wrapper._serial = getattr(fn, "_serial", False)
        return wrapper
    return deco


def serial(fn):
    """Method decorator: the test measures wall-clock time, so run it alone."""
    fn._serial = True
    return fn
