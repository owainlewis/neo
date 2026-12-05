"""Built-in tools: read_file, write_file, edit_file, bash, grep, glob.

Tool behaviour does not depend on the provider, so these run against one.
Each test scripts a tool call and asserts on the tool_result the binary sends
back to the model and on the files left on disk.
"""

import os
import stat
import time

from neoconf.cases import Case, ToolCall, reply, tool


def lines(text):
    return sorted(text.split("\n"))


class ReadFile(Case):
    def test_numbers_lines(self):
        self.sb.write("a.txt", "hello\nworld\n")
        self.assertEqual(self.tool_ok("read_file", path="a.txt"), "     1\thello\n     2\tworld\n")

    def test_without_trailing_newline(self):
        self.sb.write("a.txt", "hello\nworld")
        self.assertEqual(self.tool_ok("read_file", path="a.txt"), "     1\thello\n     2\tworld")

    def test_absolute_path(self):
        full = self.sb.write("a.txt", "x\n")
        self.assertEqual(self.tool_ok("read_file", path=full), "     1\tx\n")

    def test_empty_file(self):
        self.sb.write("empty.txt", "")
        self.assertEqual(self.tool_ok("read_file", path="empty.txt"), "")

    def test_empty_file_offset_one(self):
        self.sb.write("empty.txt", "")
        self.assertEqual(self.tool_ok("read_file", path="empty.txt", offset=1), "")

    def test_blank_lines_and_crlf_are_preserved(self):
        self.sb.write("a.txt", "one\r\n\r\nthree\r\n")
        self.assertEqual(self.tool_ok("read_file", path="a.txt"), "     1\tone\r\n     2\t\r\n     3\tthree\r\n")

    def test_offset_and_limit(self):
        self.sb.write("a.txt", "".join("line %d\n" % i for i in range(1, 11)))
        self.assertEqual(self.tool_ok("read_file", path="a.txt", offset=3, limit=2), "     3\tline 3\n     4\tline 4")

    def test_offset_to_end(self):
        self.sb.write("a.txt", "a\nb\nc\n")
        self.assertEqual(self.tool_ok("read_file", path="a.txt", offset=3), "     3\tc\n")

    def test_limit_only(self):
        self.sb.write("a.txt", "a\nb\nc\n")
        self.assertEqual(self.tool_ok("read_file", path="a.txt", limit=1), "     1\ta")

    def test_limit_larger_than_file(self):
        self.sb.write("a.txt", "a\nb")
        self.assertEqual(self.tool_ok("read_file", path="a.txt", limit=50), "     1\ta\n     2\tb")

    def test_wide_line_numbers(self):
        self.sb.write("a.txt", "x\n" * 1000)
        out = self.tool_ok("read_file", path="a.txt", offset=999, limit=2)
        self.assertEqual(out, "   999\tx\n  1000\tx")

    def test_offset_past_end(self):
        self.sb.write("a.txt", "a\nb\n")
        self.assertEqual(self.tool_err("read_file", path="a.txt", offset=9),
                         "error: read_file: offset 9 is past end of file\n")

    def test_offset_past_end_of_empty_file(self):
        self.sb.write("empty.txt", "")
        self.assertEqual(self.tool_err("read_file", path="empty.txt", offset=2),
                         "error: read_file: offset 2 is past end of file\n")

    def test_non_numeric_offset_is_ignored(self):
        self.sb.write("a.txt", "a\nb\n")
        self.assertEqual(self.tool_ok("read_file", path="a.txt", offset="2"), "     1\ta\n     2\tb\n")

    def test_missing_file(self):
        self.assertEqual(self.tool_err("read_file", path="nope.txt"),
                         "error: open nope.txt: no such file or directory\n")

    def test_directory(self):
        os.mkdir(self.sb.path("sub"))
        self.assertEqual(self.tool_err("read_file", path="sub"), "error: read sub: is a directory\n")

    def test_missing_path_argument(self):
        self.assertEqual(self.tool_err("read_file"), "error: missing required input: path\n")

    def test_path_must_be_a_string(self):
        self.assertEqual(self.tool_err("read_file", path=42), "error: input path must be a string\n")

    def test_selection_too_large(self):
        self.sb.write("big.txt", ("x" * 99 + "\n") * 700)  # 70,000 bytes
        self.assertEqual(self.tool_err("read_file", path="big.txt"),
                         "error: read_file: selection exceeds 65536 bytes; narrow with offset/limit\n")

    def test_large_file_can_be_paged(self):
        self.sb.write("big.txt", ("x" * 99 + "\n") * 700)
        out = self.tool_ok("read_file", path="big.txt", offset=690, limit=3)
        self.assertEqual(out, "\n".join("%6d\t%s" % (n, "x" * 99) for n in (690, 691, 692)))

    def test_utf8_content(self):
        self.sb.write("u.txt", "héllo — ✓\n")
        self.assertEqual(self.tool_ok("read_file", path="u.txt"), "     1\théllo — ✓\n")


class WriteFile(Case):
    def test_creates_file_and_parents(self):
        out = self.tool_ok("write_file", path="deep/er/new.txt", content="hello\n")
        self.assertEqual(out, "wrote 6 bytes to deep/er/new.txt")
        self.assertEqual(self.sb.read("deep/er/new.txt"), "hello\n")

    def test_new_file_mode_is_0644(self):
        self.tool_ok("write_file", path="new.txt", content="x")
        self.assertEqual(stat.S_IMODE(os.stat(self.sb.path("new.txt")).st_mode), 0o644)

    def test_overwrite_preserves_mode(self):
        self.sb.write("run.sh", "old\n", mode=0o750)
        self.tool_ok("write_file", path="run.sh", content="new\n")
        self.assertEqual(self.sb.read("run.sh"), "new\n")
        self.assertEqual(stat.S_IMODE(os.stat(self.sb.path("run.sh")).st_mode), 0o750)

    def test_reports_bytes_not_characters(self):
        self.assertEqual(self.tool_ok("write_file", path="u.txt", content="é✓"), "wrote 5 bytes to u.txt")

    def test_empty_content(self):
        self.assertEqual(self.tool_ok("write_file", path="e.txt", content=""), "wrote 0 bytes to e.txt")
        self.assertEqual(self.sb.read("e.txt"), "")

    def test_leaves_no_temp_files(self):
        self.tool_ok("write_file", path="d/new.txt", content="x")
        self.assertEqual(os.listdir(self.sb.path("d")), ["new.txt"])

    def test_missing_content(self):
        self.assertEqual(self.tool_err("write_file", path="x.txt"), "error: missing required input: content\n")
        self.assertFalse(self.sb.exists("x.txt"))

    def test_content_must_be_a_string(self):
        self.assertEqual(self.tool_err("write_file", path="x.txt", content=5),
                         "error: input content must be a string\n")

    def test_parent_is_a_file(self):
        self.sb.write("file", "x")
        out = self.tool_err("write_file", path="file/child.txt", content="x")
        self.assertEqual(out, "error: stat file/child.txt: not a directory\n")


class EditFile(Case):
    def test_replaces_one_occurrence(self):
        self.sb.write("a.txt", "one\ntwo\nthree\n")
        self.assertEqual(self.tool_ok("edit_file", path="a.txt", old_string="two", new_string="2"), "edited a.txt")
        self.assertEqual(self.sb.read("a.txt"), "one\n2\nthree\n")

    def test_multiline_and_deletion(self):
        self.sb.write("a.txt", "one\ntwo\nthree\n")
        self.tool_ok("edit_file", path="a.txt", old_string="two\nthree\n", new_string="")
        self.assertEqual(self.sb.read("a.txt"), "one\n")

    def test_preserves_mode(self):
        self.sb.write("a.sh", "echo old\n", mode=0o755)
        self.tool_ok("edit_file", path="a.sh", old_string="old", new_string="new")
        self.assertEqual(stat.S_IMODE(os.stat(self.sb.path("a.sh")).st_mode), 0o755)

    def test_target_not_found(self):
        self.sb.write("a.txt", "one\n")
        self.assertEqual(self.tool_err("edit_file", path="a.txt", old_string="zzz", new_string="y"),
                         "error: edit_file: old_string not found in a.txt; read the file and retry with exact text\n")
        self.assertEqual(self.sb.read("a.txt"), "one\n")

    def test_non_unique_match(self):
        self.sb.write("a.txt", "x x x\n")
        self.assertEqual(
            self.tool_err("edit_file", path="a.txt", old_string="x", new_string="y"),
            "error: edit_file: old_string found 3 times in a.txt; include more surrounding text so it is unique\n")
        self.assertEqual(self.sb.read("a.txt"), "x x x\n")

    def test_empty_old_string(self):
        self.sb.write("a.txt", "one\n")
        self.assertEqual(
            self.tool_err("edit_file", path="a.txt", old_string="", new_string="y"),
            "error: edit_file: old_string must not be empty; provide exact unique text to replace\n")

    def test_missing_file(self):
        self.assertEqual(
            self.tool_err("edit_file", path="nope.txt", old_string="a", new_string="b"),
            "error: edit_file: read nope.txt: open nope.txt: no such file or directory\n")

    def test_missing_arguments(self):
        self.assertEqual(self.tool_err("edit_file", path="a.txt", new_string="b"),
                         "error: missing required input: old_string\n")

    def test_missing_new_string(self):
        self.sb.write("a.txt", "one\n")
        self.assertEqual(self.tool_err("edit_file", path="a.txt", old_string="one"),
                         "error: missing required input: new_string\n")

    def test_edit_after_external_change_is_refused(self):
        self.sb.write("a.txt", "version one\n")
        self.fake.script(
            reply("", tool("c1", "read_file", path="a.txt")),
            reply("", tool("c2", "bash", command="printf 'changed externally\\n' > a.txt")),
            reply("", tool("c3", "edit_file", path="a.txt", old_string="changed", new_string="edited")),
            reply("", tool("c4", "read_file", path="a.txt")),
            reply("", tool("c5", "edit_file", path="a.txt", old_string="changed", new_string="edited")),
            reply("done"))
        r = self.run_ok()
        results = [e["content"] for e in self.fake.requests[-1].tool_results()]
        self.assertEqual(results[2], "error: edit_file: a.txt changed since you read it; read it again and redo "
                                     "the edit against its current contents\n")
        self.assertEqual(results[4], "edited a.txt")
        self.assertEqual(self.sb.read("a.txt"), "edited externally\n")
        self.assertEqual(r.json["tool_errors"], 1)

    def test_own_writes_do_not_count_as_external(self):
        self.fake.script(
            reply("", tool("c1", "write_file", path="a.txt", content="alpha beta\n")),
            reply("", tool("c2", "edit_file", path="a.txt", old_string="alpha", new_string="ALPHA")),
            reply("", tool("c3", "edit_file", path="a.txt", old_string="beta", new_string="BETA")),
            reply("done"))
        r = self.run_ok()
        self.assertEqual(r.json["tool_errors"], 0)
        self.assertEqual(self.sb.read("a.txt"), "ALPHA BETA\n")

    def test_unread_file_can_be_edited(self):
        self.sb.write("a.txt", "one\n")
        time.sleep(0.01)
        self.assertEqual(self.tool_ok("edit_file", path="a.txt", old_string="one", new_string="1"), "edited a.txt")


class Bash(Case):
    def test_captures_stdout_and_stderr(self):
        self.assertEqual(self.tool_ok("bash", command="echo out; echo err >&2"), "out\nerr\n")

    def test_runs_in_the_working_directory(self):
        self.assertEqual(self.tool_ok("bash", command="pwd"), self.sb.work + "\n")

    def test_runs_with_bash(self):
        self.assertEqual(self.tool_ok("bash", command="x=(a b c); echo ${#x[@]} $0"), "3 /bin/bash\n")

    def test_non_zero_exit(self):
        self.assertEqual(self.tool_err("bash", command="echo before; exit 3"), "error: exit 3\nbefore\n")

    def test_non_zero_exit_without_output(self):
        self.assertEqual(self.tool_err("bash", command="false"), "error: exit 1\n")

    def test_command_not_found(self):
        out = self.tool_err("bash", command="definitely-not-a-command-xyz")
        self.assertTrue(out.startswith("error: exit 127\n"), out)

    def test_missing_command(self):
        self.assertEqual(self.tool_err("bash"), "error: missing required input: command\n")

    def test_timeout(self):
        started = time.monotonic()
        out = self.tool_err("bash", command="echo started; sleep 30; echo finished", timeout=1)
        self.assertEqual(out, "error: bash command exceeded timeout 1s: context deadline exceeded\nstarted\n")
        self.assertLess(time.monotonic() - started, 10)

    def test_timeout_kills_background_children(self):
        started = time.monotonic()
        out = self.tool_err("bash", command="(sleep 30; echo late) & echo spawned; wait", timeout=1)
        self.assertEqual(out, "error: bash command exceeded timeout 1s: context deadline exceeded\nspawned\n")
        self.assertLess(time.monotonic() - started, 10)

    def test_fractional_and_string_timeouts(self):
        out = self.tool_err("bash", command="sleep 30", timeout=0.5)
        self.assertEqual(out, "error: bash command exceeded timeout 500ms: context deadline exceeded\n")
        out = self.tool_err("bash", command="sleep 30", timeout=" 1.5 ")
        self.assertEqual(out, "error: bash command exceeded timeout 1.5s: context deadline exceeded\n")

    def test_timeout_within_limit_succeeds(self):
        self.assertEqual(self.tool_ok("bash", command="echo quick", timeout=5), "quick\n")

    def test_oversized_timeout_is_clamped_not_rejected(self):
        self.assertEqual(self.tool_ok("bash", command="echo quick", timeout=1e12), "quick\n")

    def test_null_timeout_means_default(self):
        self.assertEqual(self.tool_ok("bash", command="echo quick", timeout=None), "quick\n")

    def test_invalid_timeouts(self):
        cases = [
            (0, "error: input timeout must be a positive number of seconds, got 0\n"),
            (-5, "error: input timeout must be a positive number of seconds, got -5\n"),
            ("soon", 'error: input timeout must be a number of seconds, got "soon"\n'),
            (True, "error: input timeout must be a number of seconds, got true\n"),
        ]
        for value, want in cases:
            self.assertEqual(self.tool_err("bash", command="echo should-not-run", timeout=value), want)

    def test_large_output_keeps_head_and_tail(self):
        out = self.tool_ok("bash", command="printf 'HEAD\\n'; head -c 200000 /dev/zero | tr '\\0' x; printf '\\nTAIL\\n'")
        self.assertLessEqual(len(out.encode()), 65536)
        self.assertTrue(out.startswith("HEAD\nxxxx"))
        self.assertTrue(out.endswith("xxxx\nTAIL\n"))
        self.assertIn("\n\n[bash output truncated: omitted 134731 bytes; showing first 32768 and last 32512 bytes]\n\n", out)

    def test_output_at_the_limit_is_not_truncated(self):
        out = self.tool_ok("bash", command="head -c 65000 /dev/zero | tr '\\0' y")
        self.assertEqual(out, "y" * 65000)

    def test_failure_output_is_kept(self):
        out = self.tool_err("bash", command="echo diagnostic >&2; exit 7")
        self.assertEqual(out, "error: exit 7\ndiagnostic\n")

    def test_stdin_is_not_inherited(self):
        self.fake.script(reply("", tool("call_1", "bash", command="cat; echo end")), reply("done"))
        r = self.sb.neo("run", "--json", "prompt arg", stdin="secret stdin\n")
        self.assertEqual(r.code, 0, self.describe(r))
        self.assertEqual(self.fake.requests[-1].last_tool_result()["content"], "end\n")


class Search(Case):
    def setUp(self):
        super().setUp()
        self.sb.write("src/main.go", "package main\n\nfunc main() {\n\tprintln(\"needle\")\n}\n")
        self.sb.write("src/util.go", "package main\n\n// needle helper\nfunc util() {}\n")
        self.sb.write("docs/readme.md", "# Title\nno match here\n")
        self.sb.write(".hidden/config.yml", "needle: true\n")
        self.sb.write("ignored/out.txt", "needle in ignored\n")
        self.sb.write(".gitignore", "ignored/\n")
        self.sb.write(".git/objects/packed", "needle inside git dir\n")

    def test_grep_reports_path_line_text(self):
        out = self.tool_ok("grep", pattern="println")
        self.assertEqual(out, 'src/main.go:4:\tprintln("needle")')

    def test_grep_honours_gitignore_and_includes_hidden_files(self):
        out = self.tool_ok("grep", pattern="needle")
        self.assertEqual(lines(out), sorted([
            ".hidden/config.yml:1:needle: true",
            'src/main.go:4:\tprintln("needle")',
            "src/util.go:3:// needle helper",
        ]))

    def test_grep_no_matches(self):
        self.assertEqual(self.tool_ok("grep", pattern="absent-pattern-xyz"), "no matches")

    def test_grep_path_argument(self):
        self.assertEqual(self.tool_ok("grep", pattern="needle", path="src/util.go"), "3:// needle helper")
        out = self.tool_ok("grep", pattern="needle", path="src")
        self.assertEqual(lines(out), ['src/main.go:4:\tprintln("needle")', "src/util.go:3:// needle helper"])

    def test_grep_is_a_regular_expression(self):
        self.assertEqual(self.tool_ok("grep", pattern="^func \\w+\\(\\) \\{\\}$"), "src/util.go:4:func util() {}")

    def test_grep_pattern_starting_with_dash(self):
        self.sb.write("flags.txt", "use --verbose here\n")
        self.assertEqual(self.tool_ok("grep", pattern="--verbose"), "flags.txt:1:use --verbose here")

    def test_grep_context_lines(self):
        out = self.tool_ok("grep", pattern="needle helper", context_lines=1)
        self.assertEqual(out, "src/util.go-2-\nsrc/util.go:3:// needle helper\nsrc/util.go-4-func util() {}")

    def test_grep_max_matches(self):
        self.sb.write("many.txt", "".join("hit %d\n" % i for i in range(1, 11)))
        out = self.tool_ok("grep", pattern="^hit", max_matches=3)
        self.assertEqual(out, "many.txt:1:hit 1\nmany.txt:2:hit 2\nmany.txt:3:hit 3\n\n"
                              "[showing the first 3 matching lines; narrow the pattern or raise max_matches]")

    def test_grep_default_limit_is_200(self):
        self.sb.write("many.txt", "".join("hit %d\n" % i for i in range(1, 301)))
        out = self.tool_ok("grep", pattern="^hit")
        self.assertEqual(len(out.split("\n")), 202)
        self.assertTrue(out.endswith("\n\n[showing the first 200 matching lines; narrow the pattern or raise max_matches]"))

    def test_grep_exactly_at_limit_has_no_note(self):
        self.sb.write("many.txt", "".join("hit %d\n" % i for i in range(1, 4)))
        self.assertEqual(self.tool_ok("grep", pattern="^hit", max_matches=3),
                         "many.txt:1:hit 1\nmany.txt:2:hit 2\nmany.txt:3:hit 3")

    def test_grep_invalid_regex(self):
        out = self.tool_err("grep", pattern="(unclosed")
        self.assertTrue(out.startswith("error: rg: "), out)
        self.assertIn("regex parse error", out)

    def test_grep_missing_pattern(self):
        self.assertEqual(self.tool_err("grep"), "error: missing required input: pattern\n")

    def test_grep_missing_path(self):
        out = self.tool_err("grep", pattern="x", path="no-such-dir")
        self.assertTrue(out.startswith("error: rg: "), out)
        self.assertIn("no-such-dir", out)

    def test_glob_lists_matching_files(self):
        self.assertEqual(lines(self.tool_ok("glob", pattern="**/*.go")), ["src/main.go", "src/util.go"])

    def test_glob_honours_gitignore_and_skips_git_dir(self):
        # Patterns that match a directory name itself (a bare `**`, `ignored/*`)
        # are deliberately not used here: ripgrep treats them as a whitelist
        # that overrides both .gitignore and the .git exclusion. See "Go bugs
        # found" in rust/PORT_STATUS.md.
        self.sb.write("src/notes.txt", "x\n")
        self.assertEqual(lines(self.tool_ok("glob", pattern="*.txt")), ["src/notes.txt"])
        self.assertEqual(lines(self.tool_ok("glob", pattern="*.{go,md,yml,yaml}")), sorted([
            ".hidden/config.yml", "docs/readme.md", "neo.yaml", "src/main.go", "src/util.go"]))
        self.assertEqual(self.tool_ok("glob", pattern="packed"), "no matches")

    def test_glob_no_matches(self):
        self.assertEqual(self.tool_ok("glob", pattern="*.rs"), "no matches")

    def test_glob_path_argument(self):
        self.assertEqual(self.tool_ok("glob", pattern="*.md", path="docs"), "docs/readme.md")

    def test_glob_max_matches(self):
        for i in range(6):
            self.sb.write("many/f%d.dat" % i, "x")
        out = self.tool_ok("glob", pattern="*.dat", max_matches=4)
        body, _, note = out.partition("\n\n")
        self.assertEqual(len(body.split("\n")), 4)
        self.assertEqual(note, "[showing the first 4 paths; narrow the pattern or raise max_matches]")

    def test_glob_missing_pattern(self):
        self.assertEqual(self.tool_err("glob"), "error: missing required input: pattern\n")


class Subdirectory(Case):
    """Search is rooted at the repository; bash and file paths at the cwd."""

    def test_roots(self):
        self.sb.write("top.txt", "needle at top\n")
        self.sb.write("pkg/inner.txt", "needle inside\n")
        self.sb.write("pkg/neo.yaml", "provider: anthropic\n")
        self.fake.script(
            reply("", tool("c1", "bash", command="pwd"), tool("c2", "grep", pattern="needle"),
                  tool("c3", "glob", pattern="*.txt"), tool("c4", "read_file", path="inner.txt"),
                  tool("c5", "write_file", path="made.txt", content="x")),
            reply("done"))
        r = self.sb.run("go", cwd=self.sb.path("pkg"))
        self.assertEqual(r.code, 0, self.describe(r))
        req = self.fake.requests[-1]
        results = [e["content"] for e in req.tool_results()]
        self.assertEqual(results[0], self.sb.path("pkg") + "\n")
        self.assertEqual(lines(results[1]), ["pkg/inner.txt:1:needle inside", "top.txt:1:needle at top"])
        self.assertEqual(lines(results[2]), ["pkg/inner.txt", "top.txt"])
        self.assertEqual(results[3], "     1\tneedle inside\n")
        self.assertTrue(self.sb.exists("pkg/made.txt"))
        self.assertIn("Working directory: %s\nRepository root: %s\nPlatform: linux\n"
                      % (self.sb.path("pkg"), self.sb.work), req.system)


class Dispatching(Case):
    def test_unknown_tool(self):
        out = self.one_tool("teleport", destination="mars")
        self.assertEqual(out["content"], "unknown tool: teleport")
        self.assertTrue(out["is_error"])
        self.assertEqual((self.result.json["tool_calls"], self.result.json["tool_errors"]), (1, 1))

    def test_interactive_only_tools_are_unknown_in_headless(self):
        for name in ("agent", "workflow"):
            out = self.one_tool(name, prompt="do something")
            self.assertEqual(out["content"], "unknown tool: %s" % name)

    def test_counters(self):
        self.fake.script(
            reply("", tool("a", "bash", command="true"), tool("b", "bash", command="false")),
            reply("", tool("c", "read_file", path="nope")),
            reply("done"))
        r = self.run_ok()
        self.assertEqual((r.json["tool_calls"], r.json["tool_errors"]), (3, 2))

    def test_commentary_and_final_text_are_joined(self):
        self.fake.script(reply("Checking the tree.", tool("a", "bash", command="true")),
                         reply("Running again.", tool("b", "bash", command="true")),
                         reply("All done."))
        self.assertEqual(self.run_ok().json["final"], "Checking the tree.\nRunning again.\nAll done.")

    def test_failing_command_with_large_output_stays_bounded(self):
        # Every built-in tool bounds its own output, so the agent-level 64KiB
        # cap is a backstop that the built-in tools cannot reach. What is
        # observable is that the error prefix plus bash's own truncation fit.
        self.fake.script(reply("", tool("big", "bash", command="head -c 65536 /dev/zero | tr '\\0' z; exit 1")),
                         reply("done"))
        self.run_ok()
        content = self.fake.requests[-1].last_tool_result()["content"]
        self.assertLessEqual(len(content.encode()), 65536)
        self.assertTrue(content.startswith("error: exit 1\nzzzz"))
        self.assertIn("\n\n[bash output truncated: omitted 256 bytes; showing first 32768 and last 32512 bytes]\n\n", content)
        self.assertNotIn("[tool output truncated", content)
