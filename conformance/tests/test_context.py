"""What goes into the system prompt: AGENTS.md, agent profiles, skills."""

import os

from neoconf.cases import Case, each_provider, reply

HEADER = ("\n\n# Project instructions\n\n"
          "The following come from AGENTS.md files in this project. "
          "Treat them as authoritative user guidance for work in this repository.\n")


def section(path, content):
    return "\n## %s\n\n%s\n" % (path, content)


@each_provider
class AgentsFile(Case):
    def system(self, cwd=None):
        self.fake.script(reply("ok"))
        r = self.sb.run("go", cwd=cwd)
        self.assertEqual(r.code, 0, self.describe(r))
        self.last = r
        return self.fake.requests[-1].system

    def test_project_file_is_loaded(self):
        path = self.sb.write("AGENTS.md", "\n  Always run the linter.  \n\n")
        system = self.system()
        self.assertTrue(system.endswith(HEADER + section(path, "Always run the linter.")), system[-300:])
        self.assertRegex(system, r"Today's date: \d{4}-\d{2}-\d{2}\n\n*\n\n# Project instructions\n")

    def test_no_section_without_files(self):
        self.assertNotIn("# Project instructions", self.system())


class AgentsFileRules(Case):
    def system(self, cwd=None):
        self.fake.script(reply("ok"))
        r = self.sb.run("go", cwd=cwd)
        self.assertEqual(r.code, 0, self.describe(r))
        self.last = r
        return self.fake.requests[-1].system

    def test_order_is_global_then_root_down_to_cwd(self):
        g = self.sb.write_home(".neo/AGENTS.md", "global rule\n")
        root = self.sb.write("AGENTS.md", "root rule\n")
        pkg = self.sb.write("pkg/AGENTS.md", "pkg rule")
        self.sb.write("pkg/sub/AGENTS.md", "   \n")  # whitespace only: skipped
        deep = self.sb.write("pkg/sub/deep/AGENTS.md", "deep rule\n")
        self.sb.write("pkg/sub/deep/neo.yaml", "provider: anthropic\n")
        self.sb.write("pkg/sub/deep/below/AGENTS.md", "below cwd: never loaded\n")
        system = self.system(cwd=self.sb.path("pkg/sub/deep"))
        self.assertTrue(system.endswith(
            HEADER + section(g, "global rule") + section(root, "root rule") + section(pkg, "pkg rule")
            + section(deep, "deep rule")), system[-500:])
        self.assertEqual(self.last.stderr, "")

    def test_walk_stops_at_the_repository_root(self):
        # The sandbox workspace is a repository root; a file above it is not ours.
        with open(os.path.join(self.sb.base, "AGENTS.md"), "w") as f:
            f.write("above the repository\n")
        self.sb.write("AGENTS.md", "inside\n")
        system = self.system()
        self.assertNotIn("above the repository", system)
        self.assertIn("inside", system)

    def test_without_a_repository_only_cwd_is_read(self):
        os.rmdir(self.sb.path(".git"))
        self.sb.write("AGENTS.md", "parent rule\n")
        inner = self.sb.write("inner/AGENTS.md", "inner rule\n")
        self.sb.write("inner/neo.yaml", "provider: anthropic\n")
        system = self.system(cwd=self.sb.path("inner"))
        self.assertTrue(system.endswith(HEADER + section(inner, "inner rule")), system[-300:])
        self.assertNotIn("Repository root:", system)

    def test_feature_flag_disables_loading(self):
        self.sb.use_provider(extra="features:\n  agents_file: false\n")
        self.sb.write("AGENTS.md", "project rule\n")
        self.sb.write_home(".neo/AGENTS.md", "global rule\n")
        system = self.system()
        self.assertNotIn("# Project instructions", system)
        self.assertNotIn("project rule", system)

    def test_symlink_escaping_the_workspace_is_refused_with_a_warning(self):
        outside = os.path.join(self.sb.base, "outside.md")
        with open(outside, "w") as f:
            f.write("outside secret\n")
        root = self.sb.write("AGENTS.md", "root rule\n")
        link = self.sb.path("AGENTS.md")
        os.makedirs(self.sb.path("pkg"))
        self.sb.write("pkg/neo.yaml", "provider: anthropic\n")
        link = self.sb.path("pkg", "AGENTS.md")
        os.symlink(outside, link)
        system = self.system(cwd=self.sb.path("pkg"))
        self.assertNotIn("outside secret", system)
        self.assertTrue(system.endswith(HEADER + section(root, "root rule")))
        self.assertEqual(self.last.stderr, (
            'warning: AGENTS.md: validate project instructions %s: path "%s" is outside workspace root %s\n'
            % (link, link, self.sb.work)))

    def test_symlink_inside_the_workspace_is_followed(self):
        self.sb.write("docs/guide.md", "linked rule\n")
        link = self.sb.path("AGENTS.md")
        os.symlink(self.sb.path("docs/guide.md"), link)
        system = self.system()
        self.assertTrue(system.endswith(HEADER + section(link, "linked rule")))

    def test_anthropic_block_layout(self):
        self.sb.write("AGENTS.md", "root rule\n")
        self.system()
        blocks = self.fake.requests[-1].body["system"]
        self.assertEqual(len(blocks), 3, "base, environment, project instructions")
        self.assertIn("cache_control", blocks[0])
        self.assertTrue(blocks[1]["text"].startswith("\n\n# Environment\n\n"))
        self.assertTrue(blocks[2]["text"].startswith("\n\n# Project instructions\n\n"))
        self.assertNotIn("cache_control", blocks[1])
        self.assertNotIn("cache_control", blocks[2])


class Profiles(Case):
    def test_profile_replaces_the_base_prompt(self):
        self.sb.write(".neo/agents/reviewer.md", "\n  You are a strict reviewer.\nBe brief.  \n")
        self.sb.write("AGENTS.md", "project rule\n")
        self.fake.script(reply("ok"))
        r = self.sb.neo("run", "--json", "--agent", "reviewer", "hi")
        self.assertEqual(r.code, 0, self.describe(r))
        system = self.fake.requests[0].system
        self.assertTrue(system.startswith("You are a strict reviewer.\nBe brief.\n\n# Environment\n"), system[:120])
        self.assertNotIn("You are neo, a coding agent", system)
        self.assertIn("project rule", system, "project instructions still apply to a custom agent")

    def test_name_is_case_insensitive_and_project_shadows_home(self):
        self.sb.write(".neo/agents/Reviewer.MD", "project reviewer\n")
        self.sb.write_home(".neo/agents/reviewer.md", "home reviewer\n")
        self.fake.script(reply("ok"))
        r = self.sb.neo("run", "--json", "--agent", "REVIEWER", "hi")
        self.assertEqual(r.code, 0, self.describe(r))
        self.assertTrue(self.fake.requests[0].system.startswith("project reviewer\n"))

    def test_home_profile(self):
        self.sb.write_home(".neo/agents/helper.md", "home helper\n")
        self.fake.script(reply("ok"))
        r = self.sb.neo("run", "--json", "--agent=helper", "hi")
        self.assertEqual(r.code, 0, self.describe(r))
        self.assertTrue(self.fake.requests[0].system.startswith("home helper\n"))

    def test_project_profiles_come_from_the_repository_root(self):
        self.sb.write(".neo/agents/rooted.md", "rooted agent\n")
        self.sb.write("pkg/neo.yaml", "provider: anthropic\n")
        self.fake.script(reply("ok"))
        r = self.sb.neo("run", "--json", "--agent=rooted", "hi", cwd=self.sb.path("pkg"))
        self.assertEqual(r.code, 0, self.describe(r))
        self.assertTrue(self.fake.requests[0].system.startswith("rooted agent\n"))

    def test_unknown_profile_lists_available(self):
        self.sb.write(".neo/agents/reviewer.md", "x\n")
        self.sb.write_home(".neo/agents/helper.md", "y\n")
        r = self.sb.neo("run", "--json", "--agent", "zed", "hi")
        self.assertEqual((r.code, r.stdout), (1, ""))
        self.assertEqual(r.stderr, 'agent "zed" not found; available: helper, reviewer\n')
        self.assert_no_requests()

    def test_unknown_profile_with_none_defined(self):
        r = self.sb.neo("run", "--json", "--agent", "zed", "hi")
        self.assertEqual((r.code, r.stdout), (1, ""))
        self.assertEqual(r.stderr, 'agent "zed" not found; no agents defined. Create one at %s or %s/<name>.md\n' % (
            self.sb.home_path(".neo", "agents"), self.sb.path(".neo", "agents")))

    def test_profile_name_must_not_be_a_path(self):
        r = self.sb.neo("run", "--json", "--agent", "../secrets", "hi")
        self.assertEqual((r.code, r.stderr), (1, 'agent "../secrets": name must not contain a path\n'))

    def test_empty_profile_is_not_a_profile(self):
        self.sb.write(".neo/agents/blank.md", "  \n")
        r = self.sb.neo("run", "--json", "--agent", "blank", "hi")
        self.assertEqual(r.code, 1)
        self.assertTrue(r.stderr.startswith('agent "blank" not found; no agents defined.'), r.stderr)

    def test_agents_listing(self):
        project = self.sb.write(".neo/agents/Reviewer.MD", "project reviewer\n")
        self.sb.write_home(".neo/agents/reviewer.md", "home reviewer\n")
        home = self.sb.write_home(".neo/agents/a.md", "help\n")
        self.sb.write(".neo/agents/blank.md", "  ")
        self.sb.write(".neo/agents/notes.txt", "not markdown")
        r = self.sb.neo("agents")
        self.assertEqual((r.code, r.stderr), (0, ""))
        self.assertEqual(r.stdout, "a         %s\nreviewer  %s\n" % (home, project))

    def test_agents_listing_when_empty(self):
        r = self.sb.neo("agents")
        self.assertEqual((r.code, r.stderr), (0, ""))
        self.assertEqual(r.stdout,
                         "No agents defined. Create one at ~/.neo/agents/<name>.md or .neo/agents/<name>.md\n")


class Skills(Case):
    def test_skills_are_not_advertised_in_headless_runs(self):
        self.sb.write(".neo/skills/shipit/SKILL.md",
                      "---\nname: shipit\ndescription: Ship the thing to production\n---\nSteps: zyxwv-marker.\n")
        self.fake.script(reply("ok"))
        self.run_ok("please /shipit now")
        req = self.fake.requests[0]
        self.assertNotIn("shipit", req.system)
        self.assertNotIn("zyxwv-marker", req.system)
        # And a /name in a headless prompt is plain text, not an expansion.
        self.assertEqual(req.events, [{"kind": "user_text", "text": "please /shipit now"}])
