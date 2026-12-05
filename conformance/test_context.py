"""System prompt assembly: base prompt, environment, AGENTS.md, agent profiles."""

import datetime
import os
import re

from harness import NeoTest, expand_providers, per_provider, system_text

BASE_PROMPT = """You are neo, a coding agent working in the user's current working directory.

Inspect the project before changing it, and prefer the smallest change that does
the job. After changing code, run the checks that cover it and say what you ran;
if something could not be verified, say that instead of implying it passed.

Answer the request that was made. An inspection, explanation, review, or design
request is answered, not implemented, unless changes were asked for. Leave
unrelated work alone, and do not commit, push, or deploy unless asked.

Before a tool call, write one short sentence explaining what you are checking or
changing and why. Do not narrate obvious individual calls or expose private
reasoning. Issue independent reads, searches, or inspections together in one
response. When you finish a task, briefly summarize what changed."""

INSTRUCTIONS_HEADER = ("\n\n# Project instructions\n\nThe following come from AGENTS.md files in this project. "
                       "Treat them as authoritative user guidance for work in this repository.\n")


class SystemPromptTest(NeoTest):
    def blocks(self, sb, *args, cwd=None):
        """Run once and return the Anthropic system blocks as a list of texts."""
        sb.fake.script.append({"text": "ok"})
        r = sb.neo(*(args or ("run", "--json", "hi")), cwd=cwd)
        self.assertEqual(r.code, 0, r)
        return [b["text"] for b in sb.requests[-1]["body"]["system"]], r


class BasePrompt(SystemPromptTest):
    def test_base_prompt_and_environment(self):
        sb = self.sandbox()
        blocks, r = self.blocks(sb)
        self.assertEqual(r.stderr, "")
        self.assertEqual(len(blocks), 2)
        self.assertEqual(blocks[0], BASE_PROMPT)
        today = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d")
        self.assertEqual(blocks[1], "\n\n# Environment\n\nWorking directory: %s\nPlatform: %s\nToday's date: %s\n" % (
            sb.cwd, "darwin" if os.uname().sysname == "Darwin" else "linux", today))

    def test_headless_prompt_has_no_interactive_capability_sections(self):
        sb = self.sandbox()
        sb.write(".neo/skills/zebra/SKILL.md", "---\nname: zebra\ndescription: Ship it\n---\nZebra steps.\n")
        text = "".join(self.blocks(sb)[0])
        for absent in ("# Workflow checklist", "# Delegation", "# Skills", "zebra", "Ship it"):
            self.assertNotIn(absent, text)

    def test_repository_root_is_reported_from_a_subdirectory(self):
        sb = self.sandbox(git=True)
        sub = sb.path("pkg/inner")
        os.makedirs(sub)
        sb.write("pkg/inner/neo.yaml", "provider: anthropic\n")
        blocks, _ = self.blocks(sb, cwd=sub)
        self.assertIn("Working directory: %s\nRepository root: %s\nPlatform: " % (sub, sb.cwd), blocks[1])

    def test_git_file_marks_a_worktree_root(self):
        sb = self.sandbox()
        sb.write(".git", "gitdir: /elsewhere/.git/worktrees/x\n")
        sub = sb.path("pkg")
        os.makedirs(sub)
        sb.write("pkg/neo.yaml", "provider: anthropic\n")
        blocks, _ = self.blocks(sb, cwd=sub)
        self.assertIn("Repository root: %s\n" % sb.cwd, blocks[1])

    @per_provider
    def test_blocks_are_joined_for_single_string_providers(self, provider):
        sb = self.sandbox([{"text": "ok"}], provider=provider)
        sb.write("AGENTS.md", "Be terse.\n")
        self.assertOK(sb.run_json("hi"))
        text = system_text(sb.requests[0])
        sep = "" if provider == "anthropic" else "\n\n"
        expected = (BASE_PROMPT + sep + r"\n\n# Environment\n\nWorking directory: WD\nPlatform: \w+\nToday's date: "
                    r"\d{4}-\d\d-\d\d\n" + sep + INSTRUCTIONS_HEADER + "\n## WD/AGENTS.md\n\nBe terse.\n")
        pattern = re.escape(expected).replace(re.escape(r"\w+"), r"\w+").replace(
            re.escape(r"\d{4}-\d\d-\d\d"), r"\d{4}-\d\d-\d\d").replace("\\\\n", "\\n").replace("WD", re.escape(sb.cwd))
        self.assertRegex(text, "^" + pattern + "$")


BasePrompt = expand_providers(BasePrompt)


class AgentsFile(SystemPromptTest):
    def test_project_agents_file(self):
        sb = self.sandbox()
        sb.write("AGENTS.md", "\n\nAlways run the linter.\n\n")
        blocks, _ = self.blocks(sb)
        self.assertEqual(len(blocks), 3)
        self.assertEqual(blocks[2], INSTRUCTIONS_HEADER + "\n## %s/AGENTS.md\n\nAlways run the linter.\n" % sb.cwd)

    def test_home_then_root_then_nested(self):
        sb = self.sandbox(git=True)
        sb.write_home(".neo/AGENTS.md", "Global rule.")
        sb.write("AGENTS.md", "Root rule.")
        sb.write("pkg/AGENTS.md", "   \n")
        sb.write("pkg/inner/AGENTS.md", "Inner rule.")
        sb.write("pkg/inner/neo.yaml", "provider: anthropic\n")
        sb.write("pkg/other/AGENTS.md", "Sibling rule, not an ancestor.")
        blocks, _ = self.blocks(sb, cwd=sb.path("pkg/inner"))
        self.assertEqual(blocks[2], INSTRUCTIONS_HEADER +
                         "\n## %s/.neo/AGENTS.md\n\nGlobal rule.\n" % sb.home +
                         "\n## %s/AGENTS.md\n\nRoot rule.\n" % sb.cwd +
                         "\n## %s/pkg/inner/AGENTS.md\n\nInner rule.\n" % sb.cwd)

    def test_parents_are_not_searched_outside_a_repository(self):
        sb = self.sandbox()
        sb.write("AGENTS.md", "Parent rule, but there is no repository.")
        sb.write("sub/neo.yaml", "provider: anthropic\n")
        blocks, _ = self.blocks(sb, cwd=sb.path("sub"))
        self.assertEqual(len(blocks), 2)

    def test_empty_file_adds_nothing(self):
        sb = self.sandbox()
        sb.write("AGENTS.md", " \n\n")
        self.assertEqual(len(self.blocks(sb)[0]), 2)

    def test_can_be_disabled(self):
        sb = self.sandbox(config="provider: anthropic\nfeatures:\n  agents_file: false\n")
        sb.write("AGENTS.md", "Ignored.")
        sb.write_home(".neo/AGENTS.md", "Ignored too.")
        self.assertEqual(len(self.blocks(sb)[0]), 2)

    def test_symlink_escaping_the_workspace_is_skipped_with_a_warning(self):
        sb = self.sandbox()
        outside = sb.write_home("secret.md", "Outside content.")
        os.symlink(outside, sb.path("AGENTS.md"))
        blocks, r = self.blocks(sb)
        self.assertEqual(len(blocks), 2)
        self.assertTrue(r.stderr.startswith("warning: AGENTS.md: validate project instructions %s/AGENTS.md: " % sb.cwd),
                        r.stderr)
        self.assertIn("is outside workspace root %s" % sb.cwd, r.stderr)
        self.assertTrue(r.json["ok"])

    def test_symlink_inside_the_workspace_is_followed(self):
        sb = self.sandbox()
        sb.write("docs/rules.md", "Linked rule.")
        os.symlink("docs/rules.md", sb.path("AGENTS.md"))
        blocks, r = self.blocks(sb)
        self.assertEqual(r.stderr, "")
        self.assertEqual(blocks[2], INSTRUCTIONS_HEADER + "\n## %s/AGENTS.md\n\nLinked rule.\n" % sb.cwd)


class AgentProfiles(SystemPromptTest):
    def test_profile_replaces_the_base_prompt(self):
        sb = self.sandbox()
        sb.write(".neo/agents/reviewer.md", "\nYou review code.\nBe blunt.\n\n")
        sb.write("AGENTS.md", "Project rule.")
        blocks, _ = self.blocks(sb, "run", "--json", "--agent", "reviewer", "hi")
        self.assertEqual(blocks[0], "You review code.\nBe blunt.")
        self.assertTrue(blocks[1].startswith("\n\n# Environment\n"))
        self.assertIn("Project rule.", blocks[2])

    def test_flag_forms_and_case(self):
        for args in (("--agent=reviewer", "run", "--json", "hi"), ("run", "--json", "hi", "-agent", " Reviewer "),
                     ("run", "--agent", "other", "--json", "--agent=REVIEWER", "hi")):
            sb = self.sandbox()
            sb.write_home(".neo/agents/reviewer.md", "From home.")
            sb.write_home(".neo/agents/other.md", "Other.")
            self.assertEqual(self.blocks(sb, *args)[0][0], "From home.", args)

    def test_project_profile_overrides_home(self):
        sb = self.sandbox(git=True)
        sb.write_home(".neo/agents/reviewer.md", "From home.")
        sb.write(".neo/agents/reviewer.md", "From project root.")
        sb.write("pkg/neo.yaml", "provider: anthropic\n")
        blocks, _ = self.blocks(sb, "run", "--json", "--agent", "reviewer", "hi", cwd=sb.path("pkg"))
        self.assertEqual(blocks[0], "From project root.")

    def test_unknown_agent(self):
        sb = self.sandbox()
        r = sb.neo("run", "--json", "--agent", "ghost", "hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.stdout, "")
        self.assertEqual(r.stderr, 'agent "ghost" not found; no agents defined. Create one at '
                                   "%s/.neo/agents or %s/.neo/agents/<name>.md\n" % (sb.home, sb.cwd))
        sb.write(".neo/agents/alpha.md", "a")
        sb.write_home(".neo/agents/beta.md", "b")
        r = sb.neo("run", "--json", "--agent", "ghost", "hi")
        self.assertEqual(r.stderr, 'agent "ghost" not found; available: alpha, beta\n')
        self.assertEqual(sb.requests, [])

    def test_agent_name_must_not_be_a_path(self):
        sb = self.sandbox()
        r = sb.neo("run", "--json", "--agent", "../etc/passwd", "hi")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.stderr, 'agent "../etc/passwd": name must not contain a path\n')
