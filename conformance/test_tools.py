"""Built-in tools: read_file, write_file, edit_file, bash, grep, glob."""

import os
import stat
import time

from harness import NeoTest, call, last_tool_result, tool_results, tool_schemas


class ToolTest(NeoTest):
    def tool(self, name, _files=None, _setup=None, **input_):
        """Run one tool call and return (sandbox, result text, is_error)."""
        sb = self.sandbox([{"tool_calls": [call("c1", name, **input_)]}, {"text": "done"}])
        for rel, content in (_files or {}).items():
            sb.write(rel, content)
        if _setup:
            _setup(sb)
        r = sb.run_json("go")
        self.assertOK(r)
        _, content, is_error = last_tool_result(sb.requests[1])
        self.assertEqual(r.json["tool_errors"], 1 if is_error else 0)
        return sb, content, is_error

    def ok(self, name, **kw):
        sb, content, is_error = self.tool(name, **kw)
        self.assertFalse(is_error, content)
        return sb, content

    def err(self, name, **kw):
        sb, content, is_error = self.tool(name, **kw)
        self.assertTrue(is_error, content)
        return sb, content


class Registry(ToolTest):
    def test_tool_definitions(self):
        sb = self.sandbox([{"text": "ok"}])
        self.assertOK(sb.run_json("hi"))
        schemas = tool_schemas(sb.requests[0])
        self.assertEqual(list(schemas), ["bash", "edit_file", "glob", "grep", "read_file", "write_file"])
        self.assertEqual(schemas["bash"], (
            "Run a shell command via /bin/bash -c. Returns bounded combined stdout+stderr, retaining the start "
            "and end when truncated. Use for git, tests, builds, file inspection beyond Read.",
            {"type": "object", "required": ["command"], "properties": {
                "command": {"type": "string", "description": "Shell command to execute"},
                "timeout": {"type": "integer", "minimum": 1, "maximum": 600,
                            "description": "Optional wall-clock limit in seconds (default 120, maximum 600). "
                                           "Raise it for a slow build or a full test suite."}}}))
        self.assertEqual(schemas["read_file"], (
            "Read a file from disk. Each line is prefixed with its 1-indexed line number and a tab, matching the "
            "line numbers grep reports. Use offset/limit to page through large files.",
            {"type": "object", "required": ["path"], "properties": {
                "path": {"type": "string", "description": "Absolute or relative path"},
                "offset": {"type": "integer", "description": "1-indexed starting line (optional)"},
                "limit": {"type": "integer", "description": "Maximum number of lines to return (optional)"}}}))
        self.assertEqual(schemas["write_file"], (
            "Write content to a file, creating parent directories. Overwrites if exists.",
            {"type": "object", "required": ["path", "content"],
             "properties": {"path": {"type": "string"}, "content": {"type": "string"}}}))
        self.assertEqual(schemas["edit_file"], (
            "Replace exactly one occurrence of old_string with new_string in a file. Fails if old_string is "
            "missing or appears more than once. Strip the line-number prefix read_file adds before matching; "
            "old_string must be the file's raw text.",
            {"type": "object", "required": ["path", "old_string", "new_string"],
             "properties": {"path": {"type": "string"}, "old_string": {"type": "string"},
                            "new_string": {"type": "string"}}}))
        self.assertEqual(schemas["grep"], (
            "Search the workspace with a regular expression, honouring .gitignore. Returns matching lines as "
            "path:line:text.",
            {"type": "object", "required": ["pattern"], "properties": {
                "pattern": {"type": "string", "description": "Regular expression to search for"},
                "path": {"type": "string",
                         "description": "File or directory to search (optional, defaults to the workspace root)"},
                "context_lines": {"type": "integer",
                                  "description": "Lines of context before and after each match (optional)"},
                "max_matches": {"type": "integer",
                                "description": "Maximum output lines to return; context lines count toward it "
                                               "(optional, default 200)"}}}))
        self.assertEqual(schemas["glob"], (
            "List workspace files matching a glob pattern, honouring .gitignore. Supports ** for recursive "
            "matches. Returns one path per line.",
            {"type": "object", "required": ["pattern"], "properties": {
                "pattern": {"type": "string", "description": "Glob pattern such as **/*.go"},
                "path": {"type": "string",
                         "description": "Directory to search from (optional, defaults to the workspace root)"},
                "max_matches": {"type": "integer", "description": "Maximum paths to return (optional, default 200)"}}}))

    def test_unknown_tool(self):
        _, content = self.err("teleport", to="mars")
        self.assertEqual(content, "unknown tool: teleport")

    def test_interactive_only_tools_are_not_callable_headless(self):
        for name in ("workflow", "agent"):
            _, content = self.err(name, prompt="x")
            self.assertEqual(content, "unknown tool: " + name)

    def test_tool_approvals_do_not_gate_headless_runs(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "bash", command="git --version"),
                                           call("c2", "write_file", path="a.txt", content="x")]}, {"text": "done"}],
                          config="provider: anthropic\ntool_approvals:\n  - git\n  - write_file\n  - bash\n")
        r = sb.run_json("go")
        self.assertOK(r)
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (2, 0))
        self.assertEqual(sb.read("a.txt"), "x")


class ReadFile(ToolTest):
    def test_numbers_lines(self):
        _, content = self.ok("read_file", _files={"f.txt": "alpha\nbeta\n\ngamma\n"}, path="f.txt")
        self.assertEqual(content, "     1\talpha\n     2\tbeta\n     3\t\n     4\tgamma\n")

    def test_no_trailing_newline(self):
        _, content = self.ok("read_file", _files={"f.txt": "alpha\nbeta"}, path="f.txt")
        self.assertEqual(content, "     1\talpha\n     2\tbeta")

    def test_empty_file(self):
        _, content = self.ok("read_file", _files={"f.txt": ""}, path="f.txt")
        self.assertEqual(content, "")
        _, content = self.ok("read_file", _files={"f.txt": ""}, path="f.txt", offset=1)
        self.assertEqual(content, "")

    def test_absolute_path(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "read_file", path="PLACEHOLDER")]}, {"text": "done"}])
        target = sb.write_home("elsewhere.txt", "outside the workspace\n")
        sb.fake.script[0]["tool_calls"][0]["input"]["path"] = target
        self.assertOK(sb.run_json("go"))
        self.assertEqual(last_tool_result(sb.requests[1])[1], "     1\toutside the workspace\n")

    def test_offset_and_limit(self):
        files = {"f.txt": "".join("line %d\n" % i for i in range(1, 11))}
        _, content = self.ok("read_file", _files=files, path="f.txt", offset=4, limit=2)
        self.assertEqual(content, "     4\tline 4\n     5\tline 5")
        _, content = self.ok("read_file", _files=files, path="f.txt", limit=1)
        self.assertEqual(content, "     1\tline 1")
        _, content = self.ok("read_file", _files=files, path="f.txt", offset=10)
        self.assertEqual(content, "    10\tline 10\n")
        _, content = self.ok("read_file", _files=files, path="f.txt", offset=9, limit=50)
        self.assertEqual(content, "     9\tline 9\n    10\tline 10\n")
        _, content = self.ok("read_file", _files=files, path="f.txt", offset=0, limit=0)
        self.assertEqual(content.count("\n"), 10)

    def test_offset_past_end(self):
        files = {"f.txt": "one\ntwo\n"}
        _, content = self.err("read_file", _files=files, path="f.txt", offset=4)
        self.assertEqual(content, "error: read_file: offset 4 is past end of file\n")
        # The position just after a final newline is addressable and empty.
        _, content = self.ok("read_file", _files=files, path="f.txt", offset=3)
        self.assertEqual(content, "")
        _, content = self.err("read_file", _files={"f.txt": ""}, path="f.txt", offset=2)
        self.assertEqual(content, "error: read_file: offset 2 is past end of file\n")

    def test_missing_file(self):
        _, content = self.err("read_file", path="nope/missing.txt")
        self.assertEqual(content, "error: open nope/missing.txt: no such file or directory\n")

    def test_directory(self):
        sb, content, is_error = self.tool("read_file", _files={"d/x.txt": "x"}, path="d")
        self.assertTrue(is_error)
        self.assertTrue(content.startswith("error: read d: "), content)

    def test_input_validation(self):
        _, content = self.err("read_file")
        self.assertEqual(content, "error: missing required input: path\n")
        _, content = self.err("read_file", path=42)
        self.assertEqual(content, "error: input path must be a string\n")

    def test_selection_too_large(self):
        _, content = self.err("read_file", _files={"big.txt": ("x" * 99 + "\n") * 700}, path="big.txt")
        self.assertEqual(content, "error: read_file: selection exceeds 65536 bytes; narrow with offset/limit\n")
        _, content = self.ok("read_file", _files={"big.txt": ("x" * 99 + "\n") * 700}, path="big.txt", limit=10)
        self.assertEqual(len(content), 10 * 106 + 9)

    def test_long_line(self):
        _, content = self.ok("read_file", _files={"f.txt": "a" * 9000 + "\nb\n"}, path="f.txt")
        self.assertEqual(content, "     1\t" + "a" * 9000 + "\n     2\tb\n")


class WriteFile(ToolTest):
    def test_creates_file_and_parents(self):
        sb, content = self.ok("write_file", path="a/b/c.txt", content="héllo\n")
        self.assertEqual(content, "wrote 7 bytes to a/b/c.txt")
        self.assertEqual(sb.read("a/b/c.txt"), "héllo\n")
        self.assertEqual(stat.S_IMODE(os.stat(sb.path("a/b/c.txt")).st_mode), 0o644)
        self.assertEqual(os.listdir(sb.path("a/b")), ["c.txt"])

    def test_overwrites_and_preserves_mode(self):
        def setup(sb):
            sb.write("run.sh", "old\n", mode=0o750)
        sb, content = self.ok("write_file", _setup=setup, path="run.sh", content="new")
        self.assertEqual(content, "wrote 3 bytes to run.sh")
        self.assertEqual(sb.read("run.sh"), "new")
        self.assertEqual(stat.S_IMODE(os.stat(sb.path("run.sh")).st_mode), 0o750)

    def test_empty_content(self):
        sb, content = self.ok("write_file", path="empty.txt", content="")
        self.assertEqual(content, "wrote 0 bytes to empty.txt")
        self.assertEqual(sb.read("empty.txt"), "")

    def test_input_validation(self):
        _, content = self.err("write_file", content="x")
        self.assertEqual(content, "error: missing required input: path\n")
        sb, content = self.err("write_file", path="x.txt")
        self.assertEqual(content, "error: missing required input: content\n")
        self.assertFalse(sb.exists("x.txt"))
        _, content = self.err("write_file", path="x.txt", content=5)
        self.assertEqual(content, "error: input content must be a string\n")

    def test_parent_is_a_file(self):
        sb, content = self.err("write_file", _files={"blocker": "x"}, path="blocker/child.txt", content="x")
        self.assertEqual(content, "error: stat blocker/child.txt: not a directory\n")


class EditFile(ToolTest):
    def test_replaces_single_occurrence(self):
        sb, content = self.ok("edit_file", _files={"f.txt": "one two three\n"}, path="f.txt",
                              old_string="two", new_string="2")
        self.assertEqual(content, "edited f.txt")
        self.assertEqual(sb.read("f.txt"), "one 2 three\n")

    def test_multiline_and_deletion(self):
        sb, _ = self.ok("edit_file", _files={"f.txt": "a\nb\nc\n"}, path="f.txt", old_string="b\nc\n", new_string="")
        self.assertEqual(sb.read("f.txt"), "a\n")

    def test_preserves_mode(self):
        def setup(sb):
            sb.write("run.sh", "echo old\n", mode=0o755)
        sb, _ = self.ok("edit_file", _setup=setup, path="run.sh", old_string="old", new_string="new")
        self.assertEqual(stat.S_IMODE(os.stat(sb.path("run.sh")).st_mode), 0o755)

    def test_target_not_found(self):
        sb, content = self.err("edit_file", _files={"f.txt": "one two three\n"}, path="f.txt",
                               old_string="four", new_string="4")
        self.assertEqual(content, "error: edit_file: old_string not found in f.txt; read the file and retry with exact text\n")
        self.assertEqual(sb.read("f.txt"), "one two three\n")

    def test_non_unique_match(self):
        sb, content = self.err("edit_file", _files={"f.txt": "x x\nx\n"}, path="f.txt", old_string="x", new_string="y")
        self.assertEqual(content, "error: edit_file: old_string found 3 times in f.txt; include more surrounding "
                                  "text so it is unique\n")
        self.assertEqual(sb.read("f.txt"), "x x\nx\n")

    def test_missing_file(self):
        _, content = self.err("edit_file", path="gone.txt", old_string="a", new_string="b")
        self.assertEqual(content, "error: edit_file: read gone.txt: open gone.txt: no such file or directory\n")

    def test_empty_old_string(self):
        _, content = self.err("edit_file", _files={"f.txt": "x"}, path="f.txt", old_string="", new_string="y")
        self.assertEqual(content, "error: edit_file: old_string must not be empty; provide exact unique text to replace\n")

    def test_input_validation(self):
        _, content = self.err("edit_file", path="f.txt", new_string="y")
        self.assertEqual(content, "error: missing required input: old_string\n")
        _, content = self.err("edit_file", _files={"f.txt": "x"}, path="f.txt", old_string="x")
        self.assertEqual(content, "error: missing required input: new_string\n")

    def test_refuses_when_file_changed_since_it_was_read(self):
        sb = self.sandbox([
            {"tool_calls": [call("c1", "read_file", path="f.txt")]},
            {"tool_calls": [call("c2", "bash", command="echo 'changed behind your back' >> f.txt")]},
            {"tool_calls": [call("c3", "edit_file", path="f.txt", old_string="original", new_string="edited")]},
            {"tool_calls": [call("c4", "read_file", path="./f.txt")]},
            {"tool_calls": [call("c5", "edit_file", path="f.txt", old_string="original", new_string="edited")]},
            {"text": "done"}])
        sb.write("f.txt", "original\n")
        r = sb.run_json("go")
        self.assertOK(r)
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (5, 1))
        results = tool_results(sb.requests[5])
        self.assertEqual(results[2], ("c3", "error: edit_file: f.txt changed since you read it; read it again and "
                                            "redo the edit against its current contents\n", True))
        self.assertEqual(results[4], ("c5", "edited f.txt", False))
        self.assertEqual(sb.read("f.txt"), "edited\nchanged behind your back\n")

    def test_consecutive_edits_do_not_need_a_reread(self):
        sb = self.sandbox([
            {"tool_calls": [call("c1", "write_file", path="f.txt", content="a b c\n")]},
            {"tool_calls": [call("c2", "edit_file", path="f.txt", old_string="a", new_string="1")]},
            {"tool_calls": [call("c3", "edit_file", path="f.txt", old_string="b", new_string="2")]},
            {"text": "done"}])
        r = sb.run_json("go")
        self.assertOK(r)
        self.assertEqual(r.json["tool_errors"], 0)
        self.assertEqual(sb.read("f.txt"), "1 2 c\n")


class Bash(ToolTest):
    def test_combined_output(self):
        _, content = self.ok("bash", command="echo out; echo err >&2; echo again")
        self.assertEqual(content, "out\nerr\nagain\n")

    def test_runs_in_the_working_directory_with_bash(self):
        sb, content = self.ok("bash", command="pwd; echo ${BASH_VERSION:+is-bash}; [[ -f neo.yaml ]] && echo has-config")
        self.assertEqual(content, sb.cwd + "\nis-bash\nhas-config\n")

    def test_stdin_is_empty(self):
        _, content = self.ok("bash", command="cat; echo eof")
        self.assertEqual(content, "eof\n")

    def test_environment_is_inherited(self):
        _, content = self.ok("bash", command="echo $HOME:$ANTHROPIC_API_KEY")
        self.assertTrue(content.endswith("/home:test-key-anthropic\n"), content)

    def test_non_zero_exit(self):
        _, content = self.err("bash", command="echo before; exit 3")
        self.assertEqual(content, "error: exit 3\nbefore\n")
        _, content = self.err("bash", command="definitely-not-a-command-xyz")
        self.assertTrue(content.startswith("error: exit 127\n"), content)

    def test_killed_by_signal(self):
        _, content = self.err("bash", command="kill -9 $$")
        # A command killed by a signal has no exit status; it is reported as -1.
        self.assertEqual(content, "error: exit -1\n")

    def test_timeout_argument(self):
        started = time.monotonic()
        sb, content = self.err("bash", command="echo started; sleep 30; echo finished", timeout=1)
        self.assertLess(time.monotonic() - started, 10)
        self.assertEqual(content, "error: bash command exceeded timeout 1s: context deadline exceeded\nstarted\n")

    def test_timeout_kills_the_whole_process_group(self):
        sb, content = self.err(
            "bash", command="(sleep 3; touch survived) & echo spawned; wait", timeout=1)
        self.assertTrue(content.startswith("error: bash command exceeded timeout 1s: context deadline exceeded\n"))
        time.sleep(3)
        self.assertFalse(sb.exists("survived"))

    def test_timeout_argument_forms(self):
        _, content = self.ok("bash", command="echo hi", timeout="5")
        self.assertEqual(content, "hi\n")
        _, content = self.ok("bash", command="echo hi", timeout=1.5)
        self.assertEqual(content, "hi\n")
        _, content = self.ok("bash", command="echo hi", timeout=99999)
        self.assertEqual(content, "hi\n")
        _, content = self.ok("bash", command="echo hi", timeout=None)
        self.assertEqual(content, "hi\n")
        _, content = self.err("bash", command="sleep 5", timeout=0.5)
        self.assertEqual(content, "error: bash command exceeded timeout 500ms: context deadline exceeded\n")

    def test_invalid_timeout(self):
        sb, content = self.err("bash", command="touch ran", timeout=0)
        self.assertEqual(content, "error: input timeout must be a positive number of seconds, got 0\n")
        self.assertFalse(sb.exists("ran"))
        _, content = self.err("bash", command="true", timeout=-2)
        self.assertEqual(content, "error: input timeout must be a positive number of seconds, got -2\n")
        _, content = self.err("bash", command="true", timeout="soon")
        self.assertEqual(content, "error: input timeout must be a number of seconds, got \"soon\"\n")
        _, content = self.err("bash", command="true", timeout=True)
        self.assertEqual(content, "error: input timeout must be a number of seconds, got true\n")

    def test_input_validation(self):
        _, content = self.err("bash")
        self.assertEqual(content, "error: missing required input: command\n")
        _, content = self.err("bash", command=["ls"])
        self.assertEqual(content, "error: input command must be a string\n")

    def test_large_output_keeps_head_and_tail(self):
        _, content = self.ok("bash", command="for i in $(seq 1 20000); do echo line-$i; done")
        total = sum(len("line-%d\n" % i) for i in range(1, 20001))
        head, tail = 32768, 65536 - 32768 - 256
        marker = "\n\n[bash output truncated: omitted %d bytes; showing first %d and last %d bytes]\n\n" % (
            total - head - tail, head, tail)
        self.assertIn(marker, content)
        self.assertEqual(len(content), head + len(marker) + tail)
        self.assertTrue(content.startswith("line-1\nline-2\n"))
        self.assertTrue(content.endswith("line-19999\nline-20000\n"))

    def test_serial_execution_in_call_order(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "bash", command="sleep 0.3; echo first > order.txt"),
                                           call("c2", "bash", command="cat order.txt; echo second >> order.txt"),
                                           call("c3", "read_file", path="order.txt")]},
                           {"text": "done"}])
        r = sb.run_json("go")
        self.assertOK(r)
        self.assertEqual([c for _, c, _ in tool_results(sb.requests[1])],
                         ["", "first\n", "     1\tfirst\n     2\tsecond\n"])

    def test_run_timeout_stops_a_running_command(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "bash", command="sleep 30"),
                                           call("c2", "bash", command="touch should-not-run")]},
                           {"text": "never"}])
        r = sb.run_json("go", "--timeout", "1s")
        self.assertEqual(r.code, 1)
        self.assertLess(r.elapsed, 10)
        self.assertEqual(r.json["ok"], False)
        self.assertEqual(r.json["error"], "context deadline exceeded")
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (1, 1))
        self.assertEqual(len(sb.requests), 1)
        self.assertFalse(sb.exists("should-not-run"))


class Grep(ToolTest):
    FILES = {
        "src/a.py": "import os\nprint('needle')\n# trailing\n",
        "src/b.py": "nothing here\n",
        "docs/readme.md": "A needle in the docs\nsecond line\nthird line\n",
        ".hidden/h.txt": "hidden needle\n",
        ".git/config": "needle in git internals\n",
        "ignored/x.txt": "ignored needle\n",
        ".gitignore": "ignored/\n",
    }

    def test_matches_with_path_and_line(self):
        _, content = self.ok("grep", _files=self.FILES, pattern="needle")
        self.assertEqual(sorted(content.split("\n")), [
            ".hidden/h.txt:1:hidden needle",
            "docs/readme.md:1:A needle in the docs",
            "src/a.py:2:print('needle')",
        ])

    def test_regex_and_path(self):
        _, content = self.ok("grep", _files=self.FILES, pattern=r"^import \w+$", path="src")
        self.assertEqual(content, "src/a.py:1:import os")
        _, content = self.ok("grep", _files=self.FILES, pattern="needle", path="src/a.py")
        self.assertEqual(content, "2:print('needle')")

    def test_no_matches(self):
        _, content = self.ok("grep", _files=self.FILES, pattern="haystack")
        self.assertEqual(content, "no matches")

    def test_context_lines(self):
        _, content = self.ok("grep", _files=self.FILES, pattern="second", context_lines=1)
        self.assertEqual(content, "docs/readme.md-1-A needle in the docs\ndocs/readme.md:2:second line\n"
                                  "docs/readme.md-3-third line")

    def test_max_matches(self):
        files = {"many.txt": "".join("hit %d\n" % i for i in range(1, 11))}
        _, content = self.ok("grep", _files=files, pattern="hit", max_matches=3)
        self.assertEqual(content, "many.txt:1:hit 1\nmany.txt:2:hit 2\nmany.txt:3:hit 3\n\n"
                                  "[showing the first 3 matching lines; narrow the pattern or raise max_matches]")
        _, content = self.ok("grep", _files=files, pattern="hit", max_matches=10)
        self.assertEqual(content.count("\n"), 9)

    def test_default_limit_is_200(self):
        files = {"many.txt": "".join("hit %d\n" % i for i in range(1, 251))}
        _, content = self.ok("grep", _files=files, pattern="hit")
        lines = content.split("\n")
        self.assertEqual(len(lines), 202)
        self.assertEqual(lines[199], "many.txt:200:hit 200")
        self.assertEqual(lines[201], "[showing the first 200 matching lines; narrow the pattern or raise max_matches]")

    def test_invalid_regex(self):
        _, content = self.err("grep", _files=self.FILES, pattern="(unclosed")
        self.assertTrue(content.startswith("error: rg: "), content)
        self.assertIn("unclosed group", content)

    def test_pattern_starting_with_dash(self):
        _, content = self.ok("grep", _files={"f.txt": "a --flag here\n"}, pattern="--flag")
        self.assertEqual(content, "f.txt:1:a --flag here")

    def test_missing_path(self):
        _, content = self.err("grep", _files=self.FILES, pattern="x", path="no-such-dir")
        self.assertTrue(content.startswith("error: rg: "), content)

    def test_input_validation(self):
        _, content = self.err("grep")
        self.assertEqual(content, "error: missing required input: pattern\n")

    def test_searches_from_the_repository_root(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "grep", pattern="needle")]}, {"text": "done"}], git=True)
        sb.write("top.txt", "needle at top\n")
        sb.write("pkg/inner/deep.txt", "needle deep\n")
        sb.write("pkg/inner/neo.yaml", "provider: anthropic\n")
        self.assertOK(sb.run_json("go", cwd=sb.path("pkg/inner")))
        self.assertEqual(sorted(last_tool_result(sb.requests[1])[1].split("\n")),
                         ["pkg/inner/deep.txt:1:needle deep", "top.txt:1:needle at top"])


class Glob(ToolTest):
    FILES = {
        "main.go": "", "pkg/a.go": "", "pkg/deep/b.go": "", "pkg/deep/notes.md": "",
        ".hidden/c.go": "", ".git/d.go": "", "vendor/e.go": "", ".gitignore": "vendor/\n",
    }

    def test_recursive_pattern(self):
        _, content = self.ok("glob", _files=self.FILES, pattern="**/*.go")
        self.assertEqual(sorted(content.split("\n")), [".hidden/c.go", "main.go", "pkg/a.go", "pkg/deep/b.go"])

    def test_path_argument(self):
        _, content = self.ok("glob", _files=self.FILES, pattern="*.md", path="pkg")
        self.assertEqual(content, "pkg/deep/notes.md")

    def test_no_matches(self):
        _, content = self.ok("glob", _files=self.FILES, pattern="**/*.rs")
        self.assertEqual(content, "no matches")

    def test_max_matches(self):
        files = {"f%02d.txt" % i: "" for i in range(12)}
        _, content = self.ok("glob", _files=files, pattern="*.txt", max_matches=5)
        lines = content.split("\n")
        self.assertEqual(len(lines), 7)
        self.assertEqual(lines[5:], ["", "[showing the first 5 paths; narrow the pattern or raise max_matches]"])

    def test_input_validation(self):
        _, content = self.err("glob", path="pkg")
        self.assertEqual(content, "error: missing required input: pattern\n")

    def test_without_ripgrep_on_path(self):
        sb = self.sandbox([{"tool_calls": [call("c1", "glob", pattern="*"), call("c2", "grep", pattern="x")]},
                           {"text": "done"}])
        bindir = os.path.join(sb.base, "bin")
        os.makedirs(bindir)
        r = sb.run_json("go", env={"PATH": bindir})
        self.assertOK(r)
        message = "error: grep and glob require ripgrep (rg), which is not installed on this machine\n"
        self.assertEqual([c for _, c, _ in tool_results(sb.requests[1])], [message, message])
