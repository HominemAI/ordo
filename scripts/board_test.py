#!/usr/bin/env python3
"""Tests for scripts/board.py: when a task was last touched, and `ls --recent`.

    python3 scripts/board_test.py

Each test runs a copy of board.py in a scratch folder with its own docs/, database
and home folder, so neither the repo's files nor the owner's board is touched."""
import importlib.util, json, os, shutil, subprocess, sys, tempfile, unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent


def task(item, **more):
    return {"id": item, "ref": "new", "name": item.title(), "sub": "", "decided": "", "status": ["ok", "Done"],
            "explain": "", "suggest": "", "asks": [{"text": "Yes?", "suggest": "Yes"}], "work": "built",
            "where": "", **more}


def said(seq, item, at, source="page", **more):
    return {"seq": seq, "item": item, "ask": 1, "at": at, "status": "open", "text": "yes", "source": source,
            "read": True, **more}


class Recency(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="board-test-"))
        self.addCleanup(shutil.rmtree, self.root)
        (self.root / "scripts").mkdir()
        self.docs = self.root / "docs"
        self.docs.mkdir()
        shutil.copy(HERE / "board.py", self.root / "scripts")
        self.env = {**os.environ, "ORDO_BOARD_DB": str(self.root / "store/ordo.db"), "HOME": str(self.root)}
        self.lines("board.jsonl", [
            {"group": "First"},
            task("plain"),
            task("answered"),
            task("ruled"),
            {"group": "Second"},
            task("stamped", touched="2026-12-20T10:00:00Z"),
            task("marked"),
            task("bare"),
        ])
        self.lines("board-answers.jsonl", [
            said(1, "answered", "2026-12-01T09:00:00Z"),
            said(2, "answered", "2026-12-10T09:00:00Z"),
            said(3, "ruled", "2026-12-10", source="record"),
            said(4, "bare", "", source="record"),
        ])
        (self.docs / "board-marks.json").write_text(json.dumps(
            {"marked:1": {"mark": "done", "at": "2026-12-15T03:38:47+00:00"}}))

    def lines(self, name, rows):
        (self.docs / name).write_text("".join(json.dumps(r) + "\n" for r in rows))

    def run_board(self, *args, ok=True, stdin=""):
        p = subprocess.run([sys.executable, str(self.root / "scripts/board.py"), *args], env=self.env,
                           input=stdin, capture_output=True, text=True)
        self.assertEqual(p.returncode == 0, ok, p.stderr)
        return p.stdout if ok else p.stderr

    def recent(self, *args):
        return [l.split()[:2] for l in self.run_board("ls", "--recent", *args).splitlines()]

    def stored(self, item):
        rows = map(json.loads, (self.docs / "board.jsonl").read_text().splitlines())
        return next(r for r in rows if r.get("id") == item).get("touched")

    def module(self):
        spec = importlib.util.spec_from_file_location("board_copy", self.root / "scripts/board.py")
        m = importlib.util.module_from_spec(spec)
        with mock.patch.dict(os.environ, self.env):
            spec.loader.exec_module(m)
        return m

    def test_newest_first_then_undated_in_board_order(self):
        # `plain` has nothing and `bare` has an answer whose date was not kept.
        out = self.run_board("ls", "--recent").splitlines()
        self.assertEqual([l[:10].strip() for l in out],
                         ["2026-12-20", "2026-12-15", "2026-12-10", "2026-12-10", "no date", "no date"])
        self.assertEqual([l[12:].split()[0] for l in out],
                         ["stamped", "marked", "answered", "ruled", "plain", "bare"])

    def test_the_count_and_the_other_filters(self):
        self.assertEqual([i for _, i in self.recent("2")], ["stamped", "marked"])
        self.assertEqual([i for _, i in self.recent("1", "--grep", "ruled")], ["ruled"])
        self.assertIn("1 or more", self.run_board("ls", "--recent", "0", ok=False))

    def test_the_default_is_20(self):
        self.lines("board.jsonl", [{"group": "G"}] + [task(f"t{n}") for n in range(25)])
        self.assertEqual(len(self.recent()), 20)

    def test_every_command_that_changes_a_task_stamps_it_alone(self):
        body = "ask: Is it so?\nsuggest: **Yes.** It is."
        for args, stdin in ((("set", "plain", "sub=x"), ""),
                            (("set", "plain", "work=queued"), ""),
                            (("set", "plain", "--reask"), ""),
                            (("record", "plain", "Yes", "--when", "2026-01-01"), ""),
                            (("reask", "plain", "1"), body),
                            (("task", "--update", "plain"), "explain: New words."),
                            (("reword", "plain", "words", "text"), ""),
                            (("mark", "plain", "1", "asking"), ""),
                            (("mark", "plain", "1", "clear"), "")):
            with self.subTest(args):
                rows = [json.loads(l) for l in (self.docs / "board.jsonl").read_text().splitlines()]
                for r in rows:
                    if r.get("id") == "plain":
                        r.pop("touched", None)
                self.lines("board.jsonl", rows)
                self.run_board(*args, stdin=stdin)
                self.assertRegex(self.stored("plain") or "", r"^20\d\d-\d\d-\d\dT\d\d:\d\d:\d\dZ$")
                self.assertIsNone(self.stored("ruled"))
                self.assertEqual(self.recent("1")[0][1], "plain")

    def test_a_new_task_is_stamped(self):
        self.run_board("add", "fresh", "name=Fresh", "--group", "Second")
        self.run_board("task", "Something else entirely", "--id", "asked", "--force",
                       stdin="ask: Is it so?\nsuggest: **Yes.** It is.")
        self.assertTrue(self.stored("fresh") and self.stored("asked"))

    def test_what_changes_no_words_stamps_nothing(self):
        was = self.recent()
        self.run_board("export")
        self.run_board("set", "ruled", "--group", "Second")
        self.run_board("answers")
        self.assertEqual(self.recent(), was)
        self.assertIsNone(self.stored("ruled"))

    def test_the_stamp_survives_a_rebuild(self):
        self.run_board("set", "plain", "sub=x")
        at = self.stored("plain")
        (self.root / "store/ordo.db").unlink()
        self.assertEqual(self.run_board("get", "plain", "touched").strip(), at)

    def test_the_page_stamps_what_it_saves_and_is_sent_the_date(self):
        m = self.module()
        con = m.connect()
        self.addCleanup(con.close)
        m.answer(con, {"id": "plain", "ask": 1, "text": "yes"})
        m.mark_save("bare", 1, "done")
        self.assertTrue(self.stored("plain") and self.stored("bare"))
        sent = {r["id"]: r["touched"] for r in m.board(con)["items"] if "id" in r}
        self.assertEqual(sent["marked"], "2026-12-15T03:38:47Z")
        self.assertEqual(sent["ruled"], "2026-12-10")
        self.assertEqual(sent["plain"], self.stored("plain"))


if __name__ == "__main__":
    unittest.main()
