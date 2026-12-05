"""A scripted fake for every model provider neo can talk to.

The fake is an intercepting HTTPS proxy. The binary under test is started with
HTTPS_PROXY pointing here and SSL_CERT_FILE trusting the suite's CA, so its
requests to api.anthropic.com, api.openai.com, openrouter.ai and
generativelanguage.googleapis.com terminate in this process instead of leaving
the machine. No base-URL override is needed in the binary.

Each model request consumes the next step of the script and is recorded so a
test can assert on what was sent.
"""

import json
import socket
import socketserver
import ssl
import threading
import time

from . import certs, wire


# --------------------------------------------------------------------------
# Script steps
# --------------------------------------------------------------------------

class ToolCall:
    def __init__(self, id, name, input=None, raw_arguments=None):
        self.id = id
        self.name = name
        self.input = input or {}
        # raw_arguments replaces the JSON-encoded input on the wire, for
        # scripting arguments that are not valid JSON.
        self.raw_arguments = raw_arguments


class Reply:
    """A normal model response: optional text, optional tool calls."""

    def __init__(self, text="", tools=None, stop=None, input_tokens=10, output_tokens=5,
                 cache_read_tokens=0, cache_creation_tokens=0):
        self.text = text
        self.tools = list(tools or [])
        self.stop = stop or ("tool_use" if self.tools else "end")
        self.input_tokens = input_tokens
        self.output_tokens = output_tokens
        self.cache_read_tokens = cache_read_tokens
        self.cache_creation_tokens = cache_creation_tokens


class HttpError:
    """A provider-shaped error response."""

    def __init__(self, status, message="fake failure", kind=None, headers=None, body=None):
        self.status = status
        self.message = message
        self.kind = kind
        self.headers = dict(headers or {})
        self.body = body  # dict, str or bytes; overrides the provider-shaped body


class Raw:
    """An arbitrary response, for malformed payloads."""

    def __init__(self, body, status=200, headers=None, streamed=False):
        self.body = body if isinstance(body, bytes) else body.encode()
        self.status = status
        self.headers = dict(headers or {"Content-Type": "application/json"})
        self.streamed = streamed


class Drop:
    """Close the connection: before any response, or part-way through one.

    With when="mid", `then` is the step whose response is cut in half.
    """

    def __init__(self, when="before", then=None):
        assert when in ("before", "mid")
        self.when = when
        self.then = then or Reply("this reply is cut off before it completes")


class Delay:
    """Wait before answering with `then`."""

    def __init__(self, seconds, then=None):
        self.seconds = seconds
        self.then = then or Reply("late")


def reply(text="", *tools, **kw):
    return Reply(text, tools, **kw)


def tool(id, name, **input):
    return ToolCall(id, name, input)


# --------------------------------------------------------------------------
# Server
# --------------------------------------------------------------------------

class Request:
    def __init__(self, provider, host, method, path, headers, raw):
        self.provider = provider
        self.host = host
        self.method = method
        self.path = path
        self.headers = headers  # lower-cased names
        self.raw = raw
        self.time = time.monotonic()
        try:
            self.body = json.loads(raw) if raw else None
        except ValueError:
            self.body = None
        self.neutral = wire.neutral(provider, path, self.body) if provider else None

    # Convenience accessors over the neutral view.
    @property
    def system(self):
        return self.neutral["system"]

    @property
    def events(self):
        return self.neutral["events"]

    @property
    def model(self):
        return self.neutral["model"]

    @property
    def tools(self):
        return self.neutral["tools"]

    def of_kind(self, kind):
        return [e for e in self.events if e["kind"] == kind]

    def tool_results(self):
        return self.of_kind("tool_result")

    def last_tool_result(self):
        results = self.tool_results()
        return results[-1] if results else None


class _Server(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True
    request_queue_size = 64


def _read_head(reader):
    lines = []
    while True:
        line = reader.readline(65537)
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            return lines
        lines.append(line.decode("latin-1").rstrip("\r\n"))


def _parse_head(lines):
    method, target, _ = (lines[0].split(" ", 2) + ["", ""])[:3]
    headers = {}
    for line in lines[1:]:
        name, _, value = line.partition(":")
        headers[name.strip().lower()] = value.strip()
    return method, target, headers


class _Handler(socketserver.BaseRequestHandler):
    def handle(self):
        fake = self.server.fake
        sock = self.request
        sock.settimeout(120)
        try:
            reader = sock.makefile("rb")
            head = _read_head(reader)
            if not head:
                return
            method, target, _ = _parse_head(head)
            if method != "CONNECT":
                fake._note("plain-http request refused: %s %s" % (method, target))
                sock.sendall(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                return
            host = target.rsplit(":", 1)[0]
            with fake._lock:
                fake.connects.append(target)
            sock.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            try:
                tls = fake._ssl.wrap_socket(sock, server_side=True)
            except (ssl.SSLError, OSError) as e:
                fake._note("TLS handshake failed for %s: %s" % (target, e))
                return
            self._serve(fake, host, tls)
        except (OSError, ssl.SSLError):
            pass

    def _serve(self, fake, host, tls):
        reader = tls.makefile("rb")
        while True:
            head = _read_head(reader)
            if not head:
                return
            method, path, headers = _parse_head(head)
            length = int(headers.get("content-length", "0") or 0)
            raw = reader.read(length) if length else b""
            if not fake._respond(tls, host, method, path, headers, raw):
                try:
                    tls.close()
                except OSError:
                    pass
                return


class FakeProvider:
    def __init__(self):
        c = certs.get()
        self._ssl = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self._ssl.load_cert_chain(c.leaf_pem, c.leaf_key)
        # HTTP/1.1 only: both Go's and reqwest's clients fall back to it when
        # the server does not negotiate h2.
        self._ssl.set_alpn_protocols(["http/1.1"])
        self._lock = threading.Lock()
        self._script = []
        self._routes = {}
        self.requests = []       # model requests, in arrival order
        self.other = []          # non-model requests
        self.connects = []       # CONNECT targets
        self.notes = []          # diagnostics (TLS failures, refused requests)
        self.exhausted = 0       # model requests that found the script empty
        self._server = _Server(("127.0.0.1", 0), _Handler)
        self._server.fake = self
        self.port = self._server.server_address[1]
        self.url = "http://127.0.0.1:%d" % self.port
        self._thread = threading.Thread(target=self._server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        self._thread.start()

    def close(self):
        self._server.shutdown()
        self._server.server_close()

    # -- scripting ----------------------------------------------------------

    def script(self, *steps):
        """Queue steps; each model request consumes one, in order."""
        with self._lock:
            self._script.extend(steps)
        return self

    def route(self, host, method, path, handler):
        """Serve a non-model endpoint. handler(Request) -> (status, headers, body)."""
        self._routes[(host, method, path)] = handler

    def remaining(self):
        with self._lock:
            return len(self._script)

    def _note(self, text):
        with self._lock:
            self.notes.append(text)

    # -- serving ------------------------------------------------------------

    def _respond(self, sock, host, method, path, headers, raw):
        """Answer one request. Returns False when the connection must close."""
        provider = wire.classify(host, method, path)
        req = Request(provider, host, method, path, headers, raw)
        if provider is None:
            with self._lock:
                self.other.append(req)
            handler = self._routes.get((host, method, path.split("?", 1)[0]))
            if handler is None:
                self._note("unrouted request: %s %s%s" % (method, host, path))
                return self._send(sock, 404, {"Content-Type": "application/json"},
                                  json.dumps({"error": {"message": "fake provider: no such endpoint"}}).encode())
            status, hdrs, body = handler(req)
            if isinstance(body, (dict, list)):
                body = json.dumps(body)
            if isinstance(body, str):
                body = body.encode()
            return self._send(sock, status, hdrs or {"Content-Type": "application/json"}, body)

        with self._lock:
            self.requests.append(req)
            step = self._script.pop(0) if self._script else None
            if step is None:
                self.exhausted += 1
        if step is None:
            # 400 is not retried, so an under-scripted test fails fast and loudly.
            return self._send(sock, 400, {"Content-Type": "application/json"}, json.dumps(
                {"error": {"message": "fake provider: script exhausted", "type": "script_exhausted"}}).encode())
        return self._play(sock, provider, step)

    def _play(self, sock, provider, step, cut=False):
        if isinstance(step, Delay):
            time.sleep(step.seconds)
            return self._play(sock, provider, step.then, cut)
        if isinstance(step, Drop):
            if step.when == "before":
                return False
            return self._play(sock, provider, step.then, cut=True)
        if isinstance(step, Reply):
            status, headers, body, streamed = wire.encode(provider, step)
        elif isinstance(step, HttpError):
            status, streamed = step.status, False
            headers = {"Content-Type": "application/json"}
            headers.update(step.headers)
            body = step.body
            if body is None:
                body = wire.error_body("openai" if provider == "codex" else provider, step.status, step.message, step.kind)
            if isinstance(body, (dict, list)):
                body = json.dumps(body)
            if isinstance(body, str):
                body = body.encode()
        elif isinstance(step, Raw):
            status, headers, body, streamed = step.status, step.headers, step.body, step.streamed
        else:
            raise TypeError("unknown script step %r" % (step,))
        return self._send(sock, status, headers, body, streamed, cut)

    def _send(self, sock, status, headers, body, streamed=False, cut=False):
        body = body or b""
        head = ["HTTP/1.1 %d %s" % (status, _REASONS.get(status, "Status"))]
        for name, value in headers.items():
            head.append("%s: %s" % (name, value))
        try:
            if streamed:
                head.append("Transfer-Encoding: chunked")
                sock.sendall(("\r\n".join(head) + "\r\n\r\n").encode())
                pieces = _chunks(body)
                if cut:
                    pieces = pieces[:max(1, len(pieces) // 2)]
                for piece in pieces:
                    sock.sendall(b"%x\r\n%s\r\n" % (len(piece), piece))
                if cut:
                    return False  # no terminating chunk: the stream just stops
                sock.sendall(b"0\r\n\r\n")
                return True
            head.append("Content-Length: %d" % len(body))
            sock.sendall(("\r\n".join(head) + "\r\n\r\n").encode())
            if cut:
                sock.sendall(body[:len(body) // 2])
                return False
            sock.sendall(body)
            return True
        except (OSError, ssl.SSLError):
            return False


def _chunks(body):
    """Split a body at SSE event boundaries, or into thirds."""
    if b"\n\n" in body:
        parts = body.split(b"\n\n")
        out = [p + b"\n\n" for p in parts[:-1]]
        if parts[-1]:
            out.append(parts[-1])
        return out
    step = max(1, (len(body) + 2) // 3)
    return [body[i:i + step] for i in range(0, len(body), step)] or [b""]


_REASONS = {200: "OK", 400: "Bad Request", 401: "Unauthorized", 403: "Forbidden", 404: "Not Found",
            408: "Request Timeout", 429: "Too Many Requests", 500: "Internal Server Error",
            502: "Bad Gateway", 503: "Service Unavailable", 529: "Overloaded"}
