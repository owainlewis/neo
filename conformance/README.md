# Conformance suite

A black-box, language-neutral test suite for the `neo` binary. It drives a
binary only through its public surface and never links against its code, so the
same tests judge any implementation.

```sh
conformance/run.sh <path-to-neo-binary>                 # headless tier
conformance/run.sh <path-to-neo-binary> --tier all      # headless + interactive
conformance/run.sh <path-to-neo-binary> -k test_tools -v
just conformance                                        # builds the Go binary first
```

Requirements: `python3` (standard library only), `openssl`, `bash`, `git`, and
`rg` (ripgrep). No network access and no API keys are used.

The last line of output is the pass rate, for example
`conformance: 413/413 passed (100.0%), 3 not applicable, 37.5s`. The exit code
is 0 only when every applicable test passed. `--json <file>` writes the summary
in machine-readable form.

## How it works

**Fake provider.** `neoconf/fake.py` is a local HTTPS-intercepting proxy. The
binary is started with `HTTPS_PROXY` pointing at it and `SSL_CERT_FILE` trusting
a throwaway CA generated per run (`neoconf/certs.py`), so requests to
`api.anthropic.com`, `api.openai.com`, `chatgpt.com`, `openrouter.ai` and
`generativelanguage.googleapis.com` terminate in the test process. The binary
needs no base-URL override and nothing leaves the machine. Any implementation
must therefore honour `HTTPS_PROXY` and `SSL_CERT_FILE`, as Go's HTTP client does.

**Scripts.** A test queues provider-neutral steps: `reply(text, tool(...))`,
`HttpError(429, headers=...)`, `Raw(...)` for malformed bodies, `Drop("mid")`
for a connection cut part-way through a response, `Delay(...)`. Each model
request consumes one step. `neoconf/wire.py` encodes a step in the wire format
of whichever provider was called (Anthropic SSE, OpenAI Responses JSON, the
ChatGPT/Codex SSE variant, OpenRouter Chat Completions, Gemini GenerateContent).

**Assertions.** Every request is recorded. Tests assert on a provider-neutral
view (`request.system`, `request.tools`, `request.events`) and, where the wire
format itself is the contract, on the raw JSON body. They also assert on files
on disk, the `neo run --json` result, exit codes, stdout and stderr.

**Isolation.** Each test gets its own `Sandbox`: a temporary `HOME`, a temporary
working directory (marked as a repository root with a `.git` directory), and its
own fake provider on its own port. Tests run four at a time; tests that measure
wall-clock time (`@serial`) run alone afterwards.

**Volatile values.** Temp paths and dates are replaced with `<WORK>`, `<HOME>`,
`<TMP>` and `<DATE>` before comparison with a golden file. `elapsed_ms` is
never compared.

## Tiers

| Tier | Directory | Drives | Covers |
| --- | --- | --- | --- |
| headless | `tests/` | `neo run`, `neo sessions`, `neo doctor`, `neo agents`, `neo logout`, `neo version`, `neo help` | CLI and exit codes, output contract, config, credentials, each provider's wire format, tools, retry and backoff, compaction, AGENTS.md, agent profiles, session files, subscription auth, logging |
| interactive | `tests_interactive/` | the chat UI through a pty (`neoconf/terminal.py`) | session persistence and resume, skills, subagent delegation, tool approvals, the workflow tool |

The interactive tier exists because those capabilities are only reachable from
the chat. It types into the terminal and waits for one piece of text (the
approval prompt), but it asserts on provider requests and files, not on how the
screen is drawn.

## Golden files

`golden/` holds the exact tool specifications and one full second-turn request
body per provider. Regenerate them only from the reference (Go) binary:

```sh
NEOCONF_UPDATE_GOLDEN=1 conformance/run.sh ./neo -k golden
```

## What is deliberately not asserted

- Screen rendering, colours and layout of the chat UI.
- The wording of messages produced by a library rather than by neo: YAML parse
  errors, JSON decode errors, flag-parser errors and ripgrep's own diagnostics
  are matched by prefix only.
- Byte-level JSON escaping in `neo run --json` (Go escapes `<`, `>` and `&` as
  `<` etc.); the parsed value, key order and indentation are asserted.
- The tagline on the first line of `neo help` beyond its `neo — a ` prefix.

## Adding a test

```python
from neoconf.cases import Case, each_provider, reply, tool

@each_provider                      # once per provider; omit for provider-independent behaviour
class Example(Case):
    def test_reads_a_file(self):
        self.sb.write("a.txt", "hello\n")
        self.fake.script(reply("", tool("c1", "read_file", path="a.txt")), reply("done"))
        result = self.run_ok("read a.txt")
        self.assertEqual(self.fake.requests[1].last_tool_result()["content"], "     1\thello\n")
```

Run a new test against the Go binary first: the Go binary is the reference.
