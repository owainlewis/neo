"""An isolated home, working directory and fake provider for one test."""

import json
import os
import re
import shutil
import subprocess
import tempfile
import time

from . import certs, wire
from .fake import FakeProvider


def neo_bin():
    path = os.environ.get("NEO_BIN")
    if not path:
        raise RuntimeError("NEO_BIN is not set; run conformance/run.sh <path-to-neo-binary>")
    return os.path.abspath(path)


class Result:
    def __init__(self, code, stdout, stderr, elapsed):
        self.code = code
        self.stdout = stdout
        self.stderr = stderr
        self.elapsed = elapsed
        self._json = None

    @property
    def json(self):
        """The `neo run --json` result object."""
        if self._json is None:
            self._json = json.loads(self.stdout)
        return self._json

    def __repr__(self):
        return "Result(code=%r, stdout=%r, stderr=%r)" % (self.code, self.stdout, self.stderr)


class Sandbox:
    """Temp HOME + temp workspace + fake provider.

    The workspace contains a `.git` directory so the binary treats it as the
    repository root no matter where the temp directory lives.
    """

    def __init__(self, provider="anthropic", repo=True):
        self.provider = provider
        self.base = os.path.realpath(tempfile.mkdtemp(prefix="neoconf-"))
        self.home = os.path.join(self.base, "home")
        self.work = os.path.join(self.base, "work")
        os.makedirs(self.home)
        os.makedirs(self.work)
        if repo:
            os.mkdir(os.path.join(self.work, ".git"))
        self.fake = FakeProvider()
        self.env_extra = {}
        self.keys = {name: "test-key-" + p for p, name in wire.ENV_KEYS.items()}

    def close(self):
        self.fake.close()
        shutil.rmtree(self.base, ignore_errors=True)

    # -- files --------------------------------------------------------------

    def path(self, *parts):
        return os.path.join(self.work, *parts)

    def home_path(self, *parts):
        return os.path.join(self.home, *parts)

    def write(self, rel, content, mode=None, base=None):
        full = os.path.join(base or self.work, rel)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w", newline="") as f:
            f.write(content)
        if mode is not None:
            os.chmod(full, mode)
        return full

    def write_home(self, rel, content, mode=None):
        return self.write(rel, content, mode, base=self.home)

    def read(self, rel):
        with open(self.path(rel), newline="") as f:
            return f.read()

    def exists(self, rel):
        return os.path.exists(self.path(rel))

    def config(self, text=None, where="project", **keys):
        """Write neo.yaml (project) or ~/.neo/config.yaml (home)."""
        if text is None:
            lines = []
            for k, v in keys.items():
                lines.append("%s: %s" % (k, json.dumps(v) if not isinstance(v, str) else v))
            text = "\n".join(lines) + "\n"
        if where == "project":
            return self.write("neo.yaml", text)
        return self.write_home(os.path.join(".neo", "config.yaml"), text)

    def use_provider(self, provider=None, model=None, extra=""):
        """Select the sandbox's provider through a project neo.yaml."""
        provider = provider or self.provider
        text = "provider: %s\n" % provider
        if model:
            text += "model: %s\n" % model
        return self.config(text + extra)

    # -- running ------------------------------------------------------------

    def env(self):
        c = certs.get()
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": self.home,
            "TMPDIR": os.path.join(self.base),
            "LANG": "C.UTF-8",
            "TZ": "UTC",
            "HTTPS_PROXY": self.fake.url,
            "https_proxy": self.fake.url,
            "NO_PROXY": "",
            "no_proxy": "",
            "SSL_CERT_FILE": c.ca_pem,
            "SSL_CERT_DIR": c.empty_dir,
            # Keep the user's git identity and global config out of the run.
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_SYSTEM": os.devnull,
        }
        env.update(self.keys)
        env.update(self.env_extra)
        return {k: v for k, v in env.items() if v is not None}

    def neo(self, *args, stdin=None, cwd=None, timeout=120, env=None):
        """Run the binary. stdin=None attaches /dev/null."""
        full_env = self.env()
        if env:
            full_env.update(env)
            full_env = {k: v for k, v in full_env.items() if v is not None}
        started = time.monotonic()
        proc = subprocess.run(
            [neo_bin(), *args],
            input=stdin.encode() if isinstance(stdin, str) else stdin,
            stdin=subprocess.DEVNULL if stdin is None else None,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=cwd or self.work,
            env=full_env,
            timeout=timeout,
        )
        return Result(proc.returncode, proc.stdout.decode("utf-8", "replace"),
                      proc.stderr.decode("utf-8", "replace"), time.monotonic() - started)

    def run(self, prompt, *flags, **kw):
        """`neo run --json <flags> <prompt>`."""
        return self.neo("run", "--json", *flags, prompt, **kw)

    # -- normalisation ------------------------------------------------------

    def scrub(self, text):
        """Replace volatile values (temp paths, dates) with stable tokens."""
        text = text.replace(self.work, "<WORK>").replace(self.home, "<HOME>").replace(self.base, "<TMP>")
        text = re.sub(r"\d{4}-\d{2}-\d{2}", "<DATE>", text)
        return text


def scrub_result(result):
    """The JSON result with the one volatile field removed."""
    data = dict(result.json)
    data.pop("elapsed_ms", None)
    return data


def scrub_json(sb, value):
    """Apply Sandbox.scrub to every string inside a JSON value."""
    if isinstance(value, str):
        return sb.scrub(value)
    if isinstance(value, list):
        return [scrub_json(sb, v) for v in value]
    if isinstance(value, dict):
        return {k: scrub_json(sb, v) for k, v in value.items()}
    return value
