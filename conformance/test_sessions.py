"""Session store on disk: `neo sessions`, `neo sessions search`, file format."""

import json
import os
import re

from harness import NeoTest


def session(id_, title, updated, model="claude-opus-5", cwd="/srv/project", messages=None, **extra):
    meta = {"id": id_, "cwd": cwd, "model": model, "provider": "anthropic",
            "created_at": "2026-01-01T00:00:00Z", "updated_at": updated}
    if title:
        meta["title"] = title
    meta.update(extra)
    return {"metadata": meta, "messages": messages or [],
            "usage": {"input_tokens": 0, "output_tokens": 0, "cache_creation_tokens": 0, "cache_read_tokens": 0}}


def text(role, s, **extra):
    return dict({"role": role, "content": [{"type": "text", "text": s}]}, **extra)


class SessionsTest(NeoTest):
    def seed(self, sb, sessions, index=True):
        d = os.path.join(sb.home, ".neo", "sessions")
        os.makedirs(d, exist_ok=True)
        for s in sessions:
            with open(os.path.join(d, s["metadata"]["id"] + ".json"), "w") as f:
                json.dump(s, f, indent=2)
        if index:
            with open(os.path.join(d, "index.json"), "w") as f:
                json.dump({"sessions": [s["metadata"] for s in sessions]}, f, indent=2)

    def rows(self, out):
        return [re.split(r"\s{2,}", line.rstrip()) for line in out.splitlines()]


class ListSessions(SessionsTest):
    def test_no_store(self):
        sb = self.sandbox(provider=None)
        r = sb.neo("sessions")
        self.assertEqual((r.code, r.stdout, r.stderr), (0, "no saved sessions\n", ""))
        self.assertFalse(os.path.exists(os.path.join(sb.home, ".neo")))

    def test_lists_newest_first(self):
        sb = self.sandbox(provider=None)
        self.seed(sb, [
            session("sess_aaaa000000000001", "Fix the parser", "2026-03-01T10:15:00Z"),
            session("sess_aaaa000000000002", "", "2026-03-03T08:00:59.123456789Z", model="gpt-6.1-sol", cwd=""),
            session("sess_aaaa000000000003", "Home work", "2026-03-02T23:59:00+02:00", cwd=sb.home + "/src/app"),
            session("sess_aaaa000000000004", "At home", "2026-02-01T00:00:00Z", cwd=sb.home),
        ])
        r = sb.neo("sessions")
        self.assertEqual(r.code, 0, r)
        self.assertEqual(self.rows(r.stdout), [
            ["ID", "UPDATED", "MODEL", "CWD", "TITLE"],
            ["sess_aaaa000000000002", "2026-03-03 08:00", "gpt-6.1-sol", "-", "(untitled)"],
            ["sess_aaaa000000000003", "2026-03-02 21:59", "claude-opus-5", "~/src/app", "Home work"],
            ["sess_aaaa000000000001", "2026-03-01 10:15", "claude-opus-5", "/srv/project", "Fix the parser"],
            ["sess_aaaa000000000004", "2026-02-01 00:00", "claude-opus-5", "~", "At home"],
        ])
        # Columns are padded to the widest cell plus two spaces; no trailing padding.
        lines = r.stdout.splitlines()
        self.assertEqual(lines[0], "ID                     UPDATED           MODEL          CWD           TITLE")
        self.assertEqual(lines[1], "sess_aaaa000000000002  2026-03-03 08:00  gpt-6.1-sol    -             (untitled)")

    def test_times_are_shown_in_the_local_zone(self):
        sb = self.sandbox(provider=None)
        self.seed(sb, [session("sess_tz", "t", "2026-03-01T10:15:00Z")])
        r = sb.neo("sessions", env={"TZ": "Asia/Tokyo"})
        self.assertIn("2026-03-01 19:15", r.stdout)

    def test_listing_reads_only_the_index(self):
        sb = self.sandbox(provider=None)
        self.seed(sb, [session("sess_only_index", "Indexed", "2026-03-01T10:15:00Z")])
        os.remove(os.path.join(sb.home, ".neo/sessions/sess_only_index.json"))
        r = sb.neo("sessions")
        self.assertEqual(r.code, 0)
        self.assertIn("sess_only_index", r.stdout)

    def test_corrupt_index(self):
        sb = self.sandbox(provider=None)
        sb.write_home(".neo/sessions/index.json", "{not json")
        r = sb.neo("sessions")
        self.assertEqual(r.code, 1)
        self.assertEqual(r.stdout, "")
        self.assertTrue(r.stderr.startswith("list sessions: parse session index: "), r.stderr)


class SearchSessions(SessionsTest):
    def seeded(self):
        sb = self.sandbox(provider=None)
        long_text = "word " * 30 + "the Needle is here " + "tail " * 30
        self.seed(sb, [
            session("sess_1", "First", "2026-03-01T10:00:00Z", messages=[
                text("user", "please find the needle"), text("assistant", "looking")]),
            session("sess_2", "Second", "2026-03-02T10:00:00Z", messages=[
                text("user", "unrelated"),
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "bash",
                                                   "input": {"command": "grep needle-in-tool-input"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": long_text}]}]),
            session("sess_3", "Third", "2026-03-03T10:00:00Z", messages=[
                text("user", "expanded skill body mentioning needle", display_text="/plan   the  thing")]),
            session("sess_4", "Fourth", "2026-03-04T10:00:00Z", messages=[text("user", "nothing relevant")]),
        ])
        return sb

    def test_search_matches_text_and_tool_results_case_insensitively(self):
        sb = self.seeded()
        r = sb.neo("sessions", "search", "NEEDLE")
        self.assertEqual(r.code, 0, r)
        self.assertEqual(r.stderr, "")
        rows = self.rows(r.stdout)
        self.assertEqual(rows[0], ["ID", "UPDATED", "MODEL", "CWD", "TITLE", "MATCH"])
        self.assertEqual([row[0] for row in rows[1:]], ["sess_2", "sess_1"])
        # Message texts are joined with newlines and whitespace is collapsed.
        self.assertEqual(rows[2][5], "please find the needle looking")
        # 48 characters of context either side, whitespace collapsed, ellipses when cut.
        self.assertEqual(rows[1][5], "...ord " + "word " * 8 + "the Needle is here " + "tail " * 7 + "tail...")

    def test_display_text_replaces_the_expanded_prompt(self):
        sb = self.seeded()
        r = sb.neo("sessions", "search", "/plan")
        self.assertEqual([row[0] for row in self.rows(r.stdout)[1:]], ["sess_3"])
        self.assertEqual(self.rows(r.stdout)[1][5], "/plan the thing")

    def test_multi_word_query(self):
        sb = self.seeded()
        r = sb.neo("sessions", "search", "find", "the", "needle")
        self.assertEqual([row[0] for row in self.rows(r.stdout)[1:]], ["sess_1"])

    def test_no_match(self):
        sb = self.seeded()
        r = sb.neo("sessions", "search", "haystack")
        self.assertEqual((r.code, r.stdout, r.stderr), (0, "no matching sessions\n", ""))

    def test_blank_query(self):
        sb = self.seeded()
        r = sb.neo("sessions", "search", "  ")
        self.assertEqual((r.code, r.stdout, r.stderr), (1, "", "search sessions: search query is empty\n"))

    def test_unreadable_sessions_are_skipped_with_a_warning(self):
        sb = self.seeded()
        os.remove(os.path.join(sb.home, ".neo/sessions/sess_2.json"))
        sb.write_home(".neo/sessions/sess_4.json", "{broken")
        r = sb.neo("sessions", "search", "needle")
        self.assertEqual(r.code, 0)
        warnings = r.stderr.splitlines()
        self.assertEqual(len(warnings), 2)
        self.assertTrue(warnings[0].startswith("warning: skipped session sess_4: parse session sess_4: "), warnings)
        self.assertEqual(warnings[1], "warning: skipped session sess_2: session not found")
        self.assertEqual([row[0] for row in self.rows(r.stdout)[1:]], ["sess_1"])


class HeadlessRuns(SessionsTest):
    def test_headless_runs_do_not_touch_the_session_store(self):
        sb = self.sandbox([{"text": "ok"}])
        self.seed(sb, [session("sess_keep", "Keep", "2026-03-01T10:00:00Z")])
        with open(os.path.join(sb.home, ".neo/sessions/index.json")) as f:
            before = f.read()
        self.assertOK(sb.run_json("hi"))
        self.assertEqual(sorted(os.listdir(os.path.join(sb.home, ".neo/sessions"))), ["index.json", "sess_keep.json"])
        with open(os.path.join(sb.home, ".neo/sessions/index.json")) as f:
            self.assertEqual(f.read(), before)

    def test_headless_run_creates_nothing_in_home_or_cwd(self):
        sb = self.sandbox([{"text": "ok"}])
        self.assertOK(sb.run_json("hi"))
        self.assertEqual(os.listdir(sb.home), [])
        self.assertEqual(os.listdir(sb.cwd), ["neo.yaml"])
