import io
import json
import os
import tempfile
import unittest

from todo.cli import main


class TodoTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = os.path.join(folder.name, "list.json")

    def run_cli(self, *args):
        out = io.StringIO()
        code = main(["--file", self.path, *args], out)
        return code, out.getvalue()

    def test_add_list_done(self):
        self.assertEqual(self.run_cli("add", "Buy milk"), (0, "added 1\n"))
        self.run_cli("add", "Send letter")
        self.run_cli("done", "2")
        self.assertEqual(self.run_cli("list"), (0, "1  Buy milk\n"))
        self.assertEqual(self.run_cli("list", "--all"), (0, "1  Buy milk\n2 x Send letter\n"))

    def test_unknown_number(self):
        self.assertEqual(self.run_cli("done", "9"), (1, "error: no item 9\n"))

    def test_a_newer_file_is_left_alone(self):
        with open(self.path, "w", encoding="utf-8") as file:
            json.dump({"version": 99, "next": 1, "items": []}, file)
        self.assertEqual(self.run_cli("add", "x")[0], 1)
        with open(self.path, encoding="utf-8") as file:
            self.assertEqual(json.load(file)["version"], 99)


if __name__ == "__main__":
    unittest.main()
