# Neo conformance suite

A black-box, language-neutral test suite for the `neo` binary. It exists so
that two implementations (the Go binary and the experimental Rust port in
`rust/`) can be judged by the same tests.

```sh
conformance/run.sh <path-to-neo-binary>          # everything
conformance/run.sh ./neo test_tools              # one module
conformance/run.sh ./neo test_tools.EditFile -v  # one class, verbose
just conformance                                 # build the Go binary and test it
just conformance rust/target/release/neo         # test another build
```

Requirements: `python3` (standard library only), `openssl`, `bash`, `git`, `rg`.
No model API is ever contacted and no API keys are needed.

## How it works

The suite only uses neo's public surface: `neo run [--json]`, the utility
commands (`sessions`, `doctor`, `agents`, `logout`, `version`, `help`), config
files (`neo.yaml`, `~/.neo/config.yaml` under a temporary `HOME`), environment
variables, files on disk, exit codes, stdout and stderr.

Neo has no provider base-URL override; every endpoint is a fixed `https://`
URL. Rather than patch the binary, each test starts `fakeprovider.py`, an
HTTPS-intercepting proxy on `127.0.0.1`, and runs neo with:

- `HTTPS_PROXY` pointing at the fake, and
- `SSL_CERT_FILE` pointing at a throwaway CA generated for the run.

The fake answers every `CONNECT` itself (nothing is forwarded upstream),
terminates TLS for the provider host names, records each request, and replays a
scripted list of responses in the wire format of the provider being called:
Anthropic Messages (SSE), OpenAI Responses, the ChatGPT/Codex backend (SSE),
OpenRouter Chat Completions and Google Gemini `generateContent`. Scripts can
also return raw statuses and headers (429/5xx, `Retry-After`), malformed
bodies, hand-written SSE frames, slow responses and dropped connections.

An implementation therefore has to honour `HTTPS_PROXY` and `SSL_CERT_FILE`,
which the Go standard library does on Linux and which is the only requirement
the suite places on how a binary is built. macOS note: Go on macOS reads roots
from the system keychain and ignores `SSL_CERT_FILE`, so the suite is
Linux-only for the Go binary.

## Layout

| File | Covers |
| --- | --- |
| `fakeprovider.py` | The scripted provider and its wire-format renderers |
| `harness.py` | `Sandbox` (temp HOME + cwd + fake), provider-neutral request views |
| `test_cli.py` | Dispatch, flags, usage errors, exit codes, stdin, output modes, `neo agents` |
| `test_config.py` | Config discovery and precedence, defaults, validation errors, credentials |
| `test_providers.py` | Request shape and response handling for every provider, stop reasons |
| `test_retry.py` | 429/5xx retry, attempt limit, backoff timing, `Retry-After`, stream failures |
| `test_tools.py` | Tool definitions and behaviour of bash, read/write/edit, grep, glob |
| `test_context.py` | System prompt: base, environment, AGENTS.md layering, `--agent` profiles |
| `test_compaction.py` | When compaction triggers and what is sent |
| `test_sessions.py` | Session store format via `neo sessions` and `neo sessions search` |
| `test_doctor.py` | `neo doctor`, `neo logout`, `NEO_LOG` |

## Writing assertions

Assert on behaviour a user or a provider can observe. Avoid text that comes
from a language's standard library rather than from neo: for example a JSON
decoder's error wording. Where neo wraps such an error, assert on neo's prefix
(`decode stream event: `, `config: neo.yaml: `) and not on the tail. OS error
strings (`no such file or directory`) are fine: both implementations surface
the same `strerror` text and the model reads it.

Timing assertions use lower bounds with generous upper bounds; the suite runs
serially so those bounds hold on a loaded machine.

## Not reachable from the headless surface

`neo run` registers only the six core tools and does not create sessions,
advertise skills, or expose the `workflow` and `agent` tools. Session
persistence and resume, skill expansion, subagent delegation, the workflow
checklist, tool approvals and steering are interactive (TUI) features at the
commit this suite was written against. The suite pins the headless side of that
boundary (those tools are unknown to `neo run`, no session files are written,
`tool_approvals` does not gate headless calls) and covers the session file
format through `neo sessions`. See `rust/PORT_STATUS.md` for the gap list.
