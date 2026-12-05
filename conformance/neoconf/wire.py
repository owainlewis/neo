"""Provider wire formats: encode scripted replies, decode recorded requests.

Tests script provider-neutral replies (text, tool calls, a stop reason, usage)
and assert on provider-neutral views of the requests the binary sent. This
module is the only place that knows what each provider's JSON looks like.

Providers:
  anthropic   POST api.anthropic.com/v1/messages                      (SSE)
  openai      POST api.openai.com/v1/responses                        (JSON)
  codex       POST chatgpt.com/backend-api/codex/responses            (SSE)
  openrouter  POST openrouter.ai/api/v1/chat/completions              (JSON)
  google      POST generativelanguage.googleapis.com/v1beta/models/<model>:generateContent (JSON)
"""

import json
from urllib.parse import unquote

PROVIDERS = ["anthropic", "openai", "openrouter", "google"]

ENV_KEYS = {
    "anthropic": "ANTHROPIC_API_KEY",
    "openai": "OPENAI_API_KEY",
    "openrouter": "OPENROUTER_API_KEY",
    "google": "GOOGLE_API_KEY",
}

DEFAULT_MODELS = {
    "anthropic": "claude-opus-5",
    "openai": "gpt-6.1-sol",
    "openrouter": "anthropic/claude-sonnet-5",
    "google": "gemini-3.5-flash",
}


def classify(host, method, path):
    """Map a request to the provider endpoint it targets, or None."""
    path = path.split("?", 1)[0]
    if method != "POST":
        return None
    if host == "api.anthropic.com" and path == "/v1/messages":
        return "anthropic"
    if host == "api.openai.com" and path == "/v1/responses":
        return "openai"
    if host == "chatgpt.com" and path == "/backend-api/codex/responses":
        return "codex"
    if host == "openrouter.ai" and path == "/api/v1/chat/completions":
        return "openrouter"
    if host == "generativelanguage.googleapis.com" and path.startswith("/v1beta/models/") and path.endswith(":generateContent"):
        return "google"
    return None


# --------------------------------------------------------------------------
# Scripted reply -> wire response
# --------------------------------------------------------------------------

def _sse(events):
    out = []
    for ev in events:
        out.append("event: %s\ndata: %s\n\n" % (ev["type"], json.dumps(ev)))
    return "".join(out).encode()


def _split(text, n=3):
    """Cut text into up to n pieces so streamed deltas are really reassembled."""
    if len(text) < n:
        return [text] if text else []
    step = (len(text) + n - 1) // n
    return [text[i:i + step] for i in range(0, len(text), step)]


def anthropic_events(reply):
    """The Messages API streaming events for a reply."""
    stop = {"end": "end_turn", "tool_use": "tool_use", "max_tokens": "max_tokens"}.get(reply.stop, reply.stop)
    usage = {"input_tokens": reply.input_tokens, "output_tokens": 0}
    if reply.cache_read_tokens:
        usage["cache_read_input_tokens"] = reply.cache_read_tokens
    if reply.cache_creation_tokens:
        usage["cache_creation_input_tokens"] = reply.cache_creation_tokens
    events = [{"type": "message_start", "message": {"id": "msg_fake", "type": "message", "role": "assistant",
                                                    "content": [], "model": "fake", "usage": usage}},
              {"type": "ping"}]
    index = 0
    if reply.text:
        events.append({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}})
        for piece in _split(reply.text):
            events.append({"type": "content_block_delta", "index": index,
                           "delta": {"type": "text_delta", "text": piece}})
        events.append({"type": "content_block_stop", "index": index})
        index += 1
    for call in reply.tools:
        events.append({"type": "content_block_start", "index": index,
                       "content_block": {"type": "tool_use", "id": call.id, "name": call.name, "input": {}}})
        raw = call.raw_arguments if call.raw_arguments is not None else (json.dumps(call.input) if call.input else "")
        for piece in _split(raw):
            events.append({"type": "content_block_delta", "index": index,
                           "delta": {"type": "input_json_delta", "partial_json": piece}})
        events.append({"type": "content_block_stop", "index": index})
        index += 1
    events.append({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None},
                   "usage": {"output_tokens": reply.output_tokens}})
    events.append({"type": "message_stop"})
    return events


def _responses_output(reply):
    output = []
    if reply.text:
        output.append({"type": "message", "id": "msg_fake", "role": "assistant", "status": "completed",
                       "content": [{"type": "output_text", "text": reply.text, "annotations": []}]})
    for call in reply.tools:
        args = call.raw_arguments if call.raw_arguments is not None else json.dumps(call.input)
        output.append({"type": "function_call", "id": "fc_" + call.id, "call_id": call.id, "name": call.name,
                       "arguments": args, "status": "completed"})
    return output


def _responses_envelope(reply, output):
    body = {"id": "resp_fake", "object": "response", "status": "completed", "output": output,
            "usage": {"input_tokens": reply.input_tokens + reply.cache_read_tokens,
                      "output_tokens": reply.output_tokens,
                      "input_tokens_details": {"cached_tokens": reply.cache_read_tokens}}}
    if reply.stop == "max_tokens":
        body["status"] = "incomplete"
        body["incomplete_details"] = {"reason": "max_output_tokens"}
    return body


def encode(provider, reply):
    """Return (status, headers, body_bytes, streamed) for a scripted reply."""
    if provider == "anthropic":
        return 200, {"Content-Type": "text/event-stream"}, _sse(anthropic_events(reply)), True
    if provider == "openai":
        body = _responses_envelope(reply, _responses_output(reply))
        return 200, {"Content-Type": "application/json"}, json.dumps(body).encode(), False
    if provider == "codex":
        # The subscription backend streams, and leaves `output` empty on the
        # terminal event; items arrive on response.output_item.done.
        items = _responses_output(reply)
        events = [{"type": "response.created", "response": {"id": "resp_fake", "status": "in_progress"}}]
        for i, item in enumerate(items):
            events.append({"type": "response.output_item.done", "output_index": i, "item": item})
        final = _responses_envelope(reply, [])
        events.append({"type": "response.incomplete" if reply.stop == "max_tokens" else "response.completed",
                       "response": final})
        return 200, {"Content-Type": "text/event-stream"}, _sse(events), True
    if provider == "openrouter":
        message = {"role": "assistant", "content": reply.text or None}
        if reply.tools:
            message["tool_calls"] = [
                {"id": c.id, "type": "function",
                 "function": {"name": c.name,
                              "arguments": c.raw_arguments if c.raw_arguments is not None else json.dumps(c.input)}}
                for c in reply.tools]
        finish = "tool_calls" if reply.tools else ("length" if reply.stop == "max_tokens" else "stop")
        body = {"id": "gen-fake", "object": "chat.completion",
                "choices": [{"index": 0, "message": message, "finish_reason": finish}],
                "usage": {"prompt_tokens": reply.input_tokens, "completion_tokens": reply.output_tokens}}
        return 200, {"Content-Type": "application/json"}, json.dumps(body).encode(), False
    if provider == "google":
        parts = []
        if reply.text:
            parts.append({"text": reply.text})
        for c in reply.tools:
            call = {"id": c.id, "name": c.name}
            if c.input:
                call["args"] = c.input
            parts.append({"functionCall": call})
        finish = "MAX_TOKENS" if reply.stop == "max_tokens" else "STOP"
        body = {"candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": finish, "index": 0}],
                "usageMetadata": {"promptTokenCount": reply.input_tokens + reply.cache_read_tokens,
                                  "candidatesTokenCount": reply.output_tokens,
                                  "cachedContentTokenCount": reply.cache_read_tokens}}
        return 200, {"Content-Type": "application/json"}, json.dumps(body).encode(), False
    raise ValueError("unknown provider %r" % provider)


def error_body(provider, status, message, kind=None):
    """A provider-shaped {"error": ...} body."""
    if provider == "anthropic":
        return {"type": "error", "error": {"type": kind or "api_error", "message": message}}
    if provider == "google":
        return {"error": {"code": status, "message": message, "status": kind or "INTERNAL"}}
    if provider == "openrouter":
        return {"error": {"code": status, "message": message}}
    return {"error": {"message": message, "type": kind or "server_error", "code": None}}


# --------------------------------------------------------------------------
# Recorded request -> neutral view
# --------------------------------------------------------------------------

def _args(text):
    try:
        return json.loads(text) if text else {}
    except ValueError:
        return {"__unparsed__": text}


def neutral(provider, path, body):
    """Reduce a request body to a provider-neutral dict.

    {
      "model": str,
      "system": str,                 # system prompt text, blocks concatenated
      "tools": [name, ...],          # in the order sent
      "tool_specs": {name: {"description": str, "schema": dict}},
      "events": [                    # the conversation, flattened in order
        {"kind": "user_text", "text": str},
        {"kind": "assistant_text", "text": str},
        {"kind": "tool_call", "id": str, "name": str, "input": dict},
        {"kind": "tool_result", "id": str, "content": str, "is_error": bool|None},
      ],
      "max_tokens": int|None,
    }

    is_error is None where the wire format cannot express it (OpenAI Responses
    and Chat Completions send tool output as a bare string).
    """
    out = {"model": None, "system": "", "tools": [], "tool_specs": {}, "events": [], "max_tokens": None}
    ev = out["events"]
    if not isinstance(body, dict):
        return out

    if provider == "anthropic":
        out["model"] = body.get("model")
        out["max_tokens"] = body.get("max_tokens")
        system = body.get("system", "")
        if isinstance(system, list):
            system = "".join(b.get("text", "") for b in system)
        out["system"] = system or ""
        for t in body.get("tools") or []:
            out["tools"].append(t["name"])
            out["tool_specs"][t["name"]] = {"description": t.get("description", ""), "schema": t.get("input_schema")}
        for m in body.get("messages") or []:
            for b in m.get("content") or []:
                kind = b.get("type")
                if kind == "text":
                    ev.append({"kind": "user_text" if m["role"] == "user" else "assistant_text", "text": b.get("text", "")})
                elif kind == "tool_use":
                    ev.append({"kind": "tool_call", "id": b.get("id"), "name": b.get("name"), "input": b.get("input") or {}})
                elif kind == "tool_result":
                    ev.append({"kind": "tool_result", "id": b.get("tool_use_id"), "content": b.get("content", ""),
                               "is_error": bool(b.get("is_error", False))})
        return out

    if provider in ("openai", "codex"):
        out["model"] = body.get("model")
        out["max_tokens"] = body.get("max_output_tokens")
        out["system"] = body.get("instructions", "") or ""
        for t in body.get("tools") or []:
            out["tools"].append(t["name"])
            out["tool_specs"][t["name"]] = {"description": t.get("description", ""), "schema": t.get("parameters")}
        for item in body.get("input") or []:
            kind = item.get("type")
            if kind == "message":
                for p in item.get("content") or []:
                    if p.get("type") in ("input_text", "output_text"):
                        ev.append({"kind": "user_text" if item.get("role") == "user" else "assistant_text",
                                   "text": p.get("text", "")})
            elif kind == "function_call":
                ev.append({"kind": "tool_call", "id": item.get("call_id"), "name": item.get("name"),
                           "input": _args(item.get("arguments", ""))})
            elif kind == "function_call_output":
                ev.append({"kind": "tool_result", "id": item.get("call_id"), "content": item.get("output", ""),
                           "is_error": None})
        return out

    if provider == "openrouter":
        out["model"] = body.get("model")
        out["max_tokens"] = body.get("max_tokens")
        for t in body.get("tools") or []:
            fn = t.get("function", {})
            out["tools"].append(fn.get("name"))
            out["tool_specs"][fn.get("name")] = {"description": fn.get("description", ""), "schema": fn.get("parameters")}
        for m in body.get("messages") or []:
            role = m.get("role")
            content = m.get("content")
            if isinstance(content, list):
                content = "".join(p.get("text", "") for p in content if p.get("type") == "text")
            if role == "system":
                out["system"] += content or ""
            elif role == "user":
                ev.append({"kind": "user_text", "text": content or ""})
            elif role == "assistant":
                if content:
                    ev.append({"kind": "assistant_text", "text": content})
                for c in m.get("tool_calls") or []:
                    fn = c.get("function", {})
                    ev.append({"kind": "tool_call", "id": c.get("id"), "name": fn.get("name"),
                               "input": _args(fn.get("arguments", ""))})
            elif role == "tool":
                ev.append({"kind": "tool_result", "id": m.get("tool_call_id"), "content": content or "",
                           "is_error": None})
        return out

    if provider == "google":
        model = path.split("?", 1)[0]
        model = model[len("/v1beta/models/"):-len(":generateContent")]
        out["model"] = unquote(model)
        out["max_tokens"] = (body.get("generationConfig") or {}).get("maxOutputTokens")
        si = body.get("systemInstruction") or {}
        out["system"] = "".join(p.get("text", "") for p in si.get("parts") or [])
        for t in body.get("tools") or []:
            for d in t.get("functionDeclarations") or []:
                out["tools"].append(d["name"])
                out["tool_specs"][d["name"]] = {"description": d.get("description", ""), "schema": d.get("parameters")}
        for c in body.get("contents") or []:
            user = c.get("role") != "model"
            for p in c.get("parts") or []:
                if "functionCall" in p:
                    fc = p["functionCall"]
                    ev.append({"kind": "tool_call", "id": fc.get("id"), "name": fc.get("name"), "input": fc.get("args") or {}})
                elif "functionResponse" in p:
                    fr = p["functionResponse"]
                    resp = fr.get("response") or {}
                    is_error = "error" in resp
                    ev.append({"kind": "tool_result", "id": fr.get("id"),
                               "content": resp.get("error") if is_error else resp.get("output", ""),
                               "is_error": is_error})
                elif "text" in p:
                    ev.append({"kind": "user_text" if user else "assistant_text", "text": p["text"]})
        return out

    return out
