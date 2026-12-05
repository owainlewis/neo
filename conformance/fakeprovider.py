"""Fake model-provider server for the neo conformance suite.

The neo binary has no base-URL override: every provider endpoint is a fixed
https:// URL. Instead of patching the binary, the suite points it at this
server through the standard HTTPS_PROXY variable and trusts a throwaway CA via
SSL_CERT_FILE. The server answers every CONNECT itself (nothing is ever
forwarded upstream), terminates TLS with a certificate for the provider host
names, and replays a scripted list of responses in the wire format of whichever
provider the request was addressed to.

Only the Python standard library and the `openssl` command are required.

Script steps (one is consumed per HTTP request, in order):

  {"text": "...", "tool_calls": [{"id": .., "name": .., "input": {..}}],
   "usage": {"input": n, "output": n, "cache_read": n, "cache_write": n},
   "stop": "<provider-neutral stop reason override>"}
      A normal model reply, rendered for the provider being called.
  {"status": 429, "headers": {"Retry-After": "0"}, "body": {...} | "text"}
      A raw HTTP response.
  {"sse": ["event: ..\ndata: ..\n\n", ...], "terminate": True|False}
      Raw SSE frames (Anthropic). terminate=False drops the connection without
      the closing chunk, as a mid-stream disconnect.
  {"reply_partial": {...reply fields...}}
      Start rendering a normal Anthropic reply but drop the connection halfway.
  {"disconnect": True}
      Close the connection without sending a response.
  {"raw": "<body>", "content_type": "application/json"}
      200 with an arbitrary body.
Any step may carry "delay": seconds, applied before the response is written.
"""

from __future__ import annotations

import json
import os
import socket
import ssl
import subprocess
import threading
import time

PROVIDER_HOSTS = {
    "api.anthropic.com": "anthropic",
    "api.openai.com": "openai",
    "openrouter.ai": "openrouter",
    "generativelanguage.googleapis.com": "google",
    "chatgpt.com": "openai-codex",
}
# Hosts the binary may contact for subscription auth. They are terminated
# locally too so nothing leaves the machine; requests to them are recorded.
EXTRA_HOSTS = ["auth.openai.com"]


def make_certs(directory: str) -> dict:
    """Create a throwaway CA and a leaf certificate covering provider hosts."""
    os.makedirs(directory, exist_ok=True)
    ca_key = os.path.join(directory, "ca.key")
    ca_crt = os.path.join(directory, "ca.crt")
    key = os.path.join(directory, "leaf.key")
    csr = os.path.join(directory, "leaf.csr")
    crt = os.path.join(directory, "leaf.crt")
    ext = os.path.join(directory, "leaf.ext")
    if os.path.exists(crt):
        return {"ca": ca_crt, "cert": crt, "key": key}

    def run(*args):
        subprocess.run(args, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    run("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", ca_key,
        "-out", ca_crt, "-days", "2", "-subj", "/CN=neo-conformance-ca",
        "-addext", "basicConstraints=critical,CA:TRUE",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign")
    run("openssl", "req", "-newkey", "rsa:2048", "-nodes", "-keyout", key, "-out", csr,
        "-subj", "/CN=neo-conformance-fake-provider")
    names = list(PROVIDER_HOSTS) + EXTRA_HOSTS
    with open(ext, "w") as f:
        f.write("subjectAltName=" + ",".join("DNS:" + n for n in names) + "\n")
        f.write("basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n")
    run("openssl", "x509", "-req", "-in", csr, "-CA", ca_crt, "-CAkey", ca_key,
        "-CAcreateserial", "-out", crt, "-days", "2", "-extfile", ext)
    return {"ca": ca_crt, "cert": crt, "key": key}


def _sse(event: str, data: dict) -> str:
    return "event: %s\ndata: %s\n\n" % (event, json.dumps(data))


def _split(s: str) -> list:
    """Split a string in two so adapters must accumulate deltas."""
    if len(s) < 2:
        return [s]
    mid = len(s) // 2
    return [s[:mid], s[mid:]]


def anthropic_frames(step: dict) -> list:
    usage = step.get("usage", {})
    frames = [_sse("message_start", {"type": "message_start", "message": {
        "id": "msg_fake", "type": "message", "role": "assistant", "content": [],
        "usage": {
            "input_tokens": usage.get("input", 10),
            "output_tokens": 1,
            "cache_creation_input_tokens": usage.get("cache_write", 0),
            "cache_read_input_tokens": usage.get("cache_read", 0),
        }}}),
        _sse("ping", {"type": "ping"})]
    index = 0
    text = step.get("text", "")
    if text:
        frames.append(_sse("content_block_start", {
            "type": "content_block_start", "index": index,
            "content_block": {"type": "text", "text": ""}}))
        for part in _split(text):
            frames.append(_sse("content_block_delta", {
                "type": "content_block_delta", "index": index,
                "delta": {"type": "text_delta", "text": part}}))
        frames.append(_sse("content_block_stop", {"type": "content_block_stop", "index": index}))
        index += 1
    calls = step.get("tool_calls", [])
    for call in calls:
        frames.append(_sse("content_block_start", {
            "type": "content_block_start", "index": index,
            "content_block": {"type": "tool_use", "id": call["id"], "name": call["name"], "input": {}}}))
        raw = call["raw_input"] if "raw_input" in call else json.dumps(call.get("input", {}))
        if call.get("input", True) or "raw_input" in call:
            for part in _split(raw):
                frames.append(_sse("content_block_delta", {
                    "type": "content_block_delta", "index": index,
                    "delta": {"type": "input_json_delta", "partial_json": part}}))
        frames.append(_sse("content_block_stop", {"type": "content_block_stop", "index": index}))
        index += 1
    stop = step.get("stop") or ("tool_use" if calls else "end_turn")
    frames.append(_sse("message_delta", {
        "type": "message_delta", "delta": {"stop_reason": stop},
        "usage": {"output_tokens": usage.get("output", 5)}}))
    frames.append(_sse("message_stop", {"type": "message_stop"}))
    return frames


def openai_body(step: dict) -> dict:
    usage = step.get("usage", {})
    output = []
    if step.get("text"):
        output.append({"type": "message", "id": "msg_fake", "role": "assistant", "status": "completed",
                       "content": [{"type": "output_text", "text": step["text"], "annotations": []}]})
    for call in step.get("tool_calls", []):
        output.append({"type": "function_call", "id": "fc_" + call["id"], "call_id": call["id"],
                       "name": call["name"],
                       "arguments": call["raw_input"] if "raw_input" in call else json.dumps(call.get("input", {})),
                       "status": "completed"})
    body = {"id": "resp_fake", "object": "response", "status": "completed", "output": output,
            "usage": {"input_tokens": usage.get("input", 10) + usage.get("cache_read", 0),
                      "output_tokens": usage.get("output", 5),
                      "input_tokens_details": {"cached_tokens": usage.get("cache_read", 0)}}}
    if step.get("stop") == "max_tokens":
        body["status"] = "incomplete"
        body["incomplete_details"] = {"reason": "max_output_tokens"}
    return body


def codex_stream(step: dict) -> str:
    """The ChatGPT/Codex backend streams Responses API events over SSE."""
    body = openai_body(step)
    items, body["output"] = body["output"], []
    out = ""
    for item in items:
        out += "event: response.output_item.done\ndata: %s\n\n" % json.dumps(
            {"type": "response.output_item.done", "item": item})
    kind = "response.incomplete" if body["status"] == "incomplete" else "response.completed"
    out += "event: %s\ndata: %s\n\n" % (kind, json.dumps({"type": kind, "response": body}))
    return out


def chat_body(step: dict) -> dict:
    usage = step.get("usage", {})
    message = {"role": "assistant", "content": step.get("text") or None}
    calls = step.get("tool_calls", [])
    if calls:
        message["tool_calls"] = [{
            "id": c["id"], "type": "function",
            "function": {"name": c["name"],
                         "arguments": c["raw_input"] if "raw_input" in c else json.dumps(c.get("input", {}))}}
            for c in calls]
    finish = "tool_calls" if calls else "stop"
    if step.get("stop") == "max_tokens":
        finish = "length"
    return {"id": "gen_fake", "object": "chat.completion",
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            "usage": {"prompt_tokens": usage.get("input", 10), "completion_tokens": usage.get("output", 5)}}


def google_body(step: dict) -> dict:
    usage = step.get("usage", {})
    parts = []
    if step.get("text"):
        parts.append({"text": step["text"]})
    for call in step.get("tool_calls", []):
        fc = {"name": call["name"], "args": call.get("input", {})}
        if not call.get("omit_id"):
            fc["id"] = call["id"]
        parts.append({"functionCall": fc})
    finish = "MAX_TOKENS" if step.get("stop") == "max_tokens" else "STOP"
    return {"candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": finish, "index": 0}],
            "usageMetadata": {"promptTokenCount": usage.get("input", 10) + usage.get("cache_read", 0),
                              "candidatesTokenCount": usage.get("output", 5),
                              "cachedContentTokenCount": usage.get("cache_read", 0)}}


class FakeProvider:
    """Scripted provider behind an HTTPS-intercepting proxy on 127.0.0.1."""

    def __init__(self, certs: dict, script: list):
        self.certs = certs
        self.script = list(script)
        self.requests = []          # recorded provider requests, in arrival order
        self.connects = []          # CONNECT targets seen
        self.unexpected = []        # requests received after the script ran out
        self._lock = threading.Lock()
        self._ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self._ctx.load_cert_chain(certs["cert"], certs["key"])
        self._ctx.set_alpn_protocols(["http/1.1"])
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._sock.bind(("127.0.0.1", 0))
        self._sock.listen(64)
        self.port = self._sock.getsockname()[1]
        self._closed = False
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    @property
    def proxy_url(self) -> str:
        return "http://127.0.0.1:%d" % self.port

    def close(self):
        self._closed = True
        try:
            self._sock.close()
        except OSError:
            pass

    # -- connection handling -------------------------------------------------

    def _serve(self):
        while not self._closed:
            try:
                conn, _ = self._sock.accept()
            except OSError:
                return
            threading.Thread(target=self._handle, args=(conn,), daemon=True).start()

    def _handle(self, conn):
        try:
            conn.settimeout(120)
            reader = conn.makefile("rb")
            line = reader.readline().decode("latin-1").strip()
            if not line:
                return
            parts = line.split(" ")
            if parts[0] != "CONNECT":
                self._read_headers(reader)
                conn.sendall(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                return
            target = parts[1]
            self._read_headers(reader)
            with self._lock:
                self.connects.append(target)
            conn.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            host = target.rsplit(":", 1)[0]
            try:
                tls = self._ctx.wrap_socket(conn, server_side=True)
            except (ssl.SSLError, OSError):
                return
            try:
                self._serve_http(tls, host)
            finally:
                try:
                    tls.close()
                except OSError:
                    pass
        except (OSError, ValueError):
            pass
        finally:
            try:
                conn.close()
            except OSError:
                pass

    @staticmethod
    def _read_headers(reader) -> dict:
        headers = {}
        while True:
            line = reader.readline()
            if not line or line in (b"\r\n", b"\n"):
                return headers
            name, _, value = line.decode("latin-1").partition(":")
            headers[name.strip().lower()] = value.strip()

    def _serve_http(self, tls, host):
        reader = tls.makefile("rb")
        while True:
            line = reader.readline().decode("latin-1").strip()
            if not line:
                return
            method, path, _ = line.split(" ", 2)
            headers = self._read_headers(reader)
            body = b""
            if headers.get("transfer-encoding", "").lower() == "chunked":
                while True:
                    size = int(reader.readline().strip() or b"0", 16)
                    if size == 0:
                        reader.readline()
                        break
                    body += reader.read(size)
                    reader.readline()
            else:
                body = reader.read(int(headers.get("content-length", "0") or 0))
            keep = self._respond(tls, host, method, path, headers, body)
            if not keep:
                return

    # -- scripted responses --------------------------------------------------

    def _respond(self, tls, host, method, path, headers, body) -> bool:
        provider = PROVIDER_HOSTS.get(headers.get("host", host).split(":")[0], "unknown")
        try:
            parsed = json.loads(body) if body else None
        except ValueError:
            parsed = None
        record = {"provider": provider, "host": host, "method": method, "path": path,
                  "headers": headers, "body": parsed, "raw": body.decode("utf-8", "replace"),
                  "time": time.monotonic()}
        with self._lock:
            step = self.script.pop(0) if self.script else None
            if step is None:
                self.unexpected.append(record)
            else:
                self.requests.append(record)
        if step is None:
            self._send(tls, 400, {"content-type": "application/json"}, json.dumps(
                {"error": {"type": "fake_script_exhausted",
                           "message": "fake provider: no scripted response left"}}).encode())
            return True
        if step.get("delay"):
            time.sleep(step["delay"])
        if step.get("disconnect"):
            return False
        if "status" in step:
            payload = step.get("body", "")
            if not isinstance(payload, (str, bytes)):
                payload = json.dumps(payload)
            if isinstance(payload, str):
                payload = payload.encode()
            hdrs = {"content-type": "application/json"}
            hdrs.update(step.get("headers", {}))
            self._send(tls, step["status"], hdrs, payload)
            return True
        if "raw" in step:
            self._send(tls, 200, {"content-type": step.get("content_type", "application/json")},
                       step["raw"].encode())
            return True
        if "sse" in step:
            return self._send_sse(tls, step["sse"], step.get("terminate", True))
        if "reply_partial" in step:
            frames = anthropic_frames(step["reply_partial"])
            return self._send_sse(tls, frames[: max(1, len(frames) // 2)], False)
        if provider == "anthropic":
            return self._send_sse(tls, anthropic_frames(step), True)
        if provider == "openai-codex":
            self._send(tls, 200, {"content-type": "text/event-stream"}, codex_stream(step).encode())
            return True
        if provider == "openai":
            payload = openai_body(step)
        elif provider == "openrouter":
            payload = chat_body(step)
        elif provider == "google":
            payload = google_body(step)
        else:
            self._send(tls, 404, {"content-type": "text/plain"}, b"fake provider: unknown host")
            return True
        self._send(tls, 200, {"content-type": "application/json"}, json.dumps(payload).encode())
        return True

    @staticmethod
    def _send(tls, status, headers, payload: bytes):
        head = "HTTP/1.1 %d FAKE\r\n" % status
        headers = dict(headers)
        headers["content-length"] = str(len(payload))
        for k, v in headers.items():
            head += "%s: %s\r\n" % (k, v)
        tls.sendall(head.encode() + b"\r\n" + payload)

    @staticmethod
    def _send_sse(tls, frames, terminate) -> bool:
        tls.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n"
                    b"cache-control: no-cache\r\ntransfer-encoding: chunked\r\n\r\n")
        for frame in frames:
            data = frame.encode()
            tls.sendall(b"%x\r\n" % len(data) + data + b"\r\n")
        if not terminate:
            return False
        tls.sendall(b"0\r\n\r\n")
        return True
