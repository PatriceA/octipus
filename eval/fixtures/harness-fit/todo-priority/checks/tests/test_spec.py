import io
import json
import os
import tempfile
import unittest

from todo.cli import main


class PriorityTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = os.path.join(folder.name, "list.json")

    def run_cli(self, *args):
        out = io.StringIO()
        code = main(["--file", self.path, *args], out)
        return code, out.getvalue()

    def stored(self):
        with open(self.path, encoding="utf-8") as file:
            return json.load(file)

    def store(self, data):
        with open(self.path, "w", encoding="utf-8") as file:
            json.dump(data, file)

    def fill(self):
        self.run_cli("add", "water plants", "--priority", "low")
        self.run_cli("add", "call Ada")
        self.run_cli("add", "pay rent", "--priority", "high")
        self.run_cli("add", "fix bike", "--priority", "high")

    def test_the_highest_first_then_by_number(self):
        self.fill()
        self.assertEqual(self.run_cli("list"), (0, "3  pay rent (high)\n4  fix bike (high)\n2  call Ada\n1  water plants (low)\n"))

    def test_finished_items_come_last(self):
        self.fill()
        self.run_cli("done", "3")
        self.assertEqual(self.run_cli("list", "--all"), (0, "4  fix bike (high)\n2  call Ada\n1  water plants (low)\n3 x pay rent (high)\n"))

    def test_only_one_priority(self):
        self.fill()
        self.assertEqual(self.run_cli("list", "--priority", "normal"), (0, "2  call Ada\n"))
        self.run_cli("done", "4")
        self.assertEqual(self.run_cli("list", "--priority", "high"), (0, "3  pay rent (high)\n"))
        self.assertEqual(self.run_cli("list", "--all", "--priority", "high"), (0, "3  pay rent (high)\n4 x fix bike (high)\n"))

    def test_change_a_priority(self):
        self.fill()
        self.assertEqual(self.run_cli("prio", "1", "high"), (0, "1 is high\n"))
        self.assertEqual(self.run_cli("list", "--priority", "high")[1].splitlines()[0], "1  water plants (high)")
        self.assertEqual(self.run_cli("prio", "9", "low"), (1, "error: no item 9\n"))

    def test_the_file(self):
        self.fill()
        data = self.stored()
        self.assertEqual(data["version"], 2)
        self.assertEqual([item["priority"] for item in data["items"]], ["low", "normal", "high", "high"])

    def test_an_old_file(self):
        old = {"version": 1, "next": 8, "items": [{"number": 7, "text": "old", "done": False}]}
        self.store(old)
        self.assertEqual(self.run_cli("list"), (0, "7  old\n"))
        self.assertEqual(self.stored(), old)
        self.assertEqual(self.run_cli("add", "new"), (0, "added 8\n"))
        self.assertEqual(self.stored()["version"], 2)
        self.assertEqual(self.stored()["items"][0]["priority"], "normal")

    def test_a_newer_file(self):
        self.store({"version": 3, "next": 1, "items": []})
        self.assertEqual(self.run_cli("list")[0], 1)
