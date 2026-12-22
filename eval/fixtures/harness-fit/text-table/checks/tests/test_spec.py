import unittest

from texttable import format_table


class SpecTest(unittest.TestCase):
    def check(self, rows, columns, lines, **options):
        self.assertEqual(format_table(rows, columns, **options).split("\n"), lines)

    def test_no_rows(self):
        self.check([], [("a", "One"), ("b", "Two2")], ["One  Two2", "---  ----"])

    def test_missing_values_and_other_keys(self):
        self.check([{"a": None, "z": 1}, {"b": 0}], [("a", "A"), ("b", "B")], ["A  B", "-  -", "", "   0"])

    def test_alignment(self):
        rows = [{"n": 5, "t": 5, "b": True, "e": None}, {"n": -10.5, "t": "x", "b": False}, {}]
        self.check(rows, [("n", "n"), ("t", "text"), ("b", "ok"), ("e", "none")], [
            "    n  text  ok     none",
            "-----  ----  -----  ----",
            "    5  5     True",
            "-10.5  x     False",
            "",
        ])

    def test_wrapping(self):
        rows = [{"t": "the quick brown fox", "n": 7}, {"t": "abcdefghijklm no", "n": 8}]
        self.check(rows, [("t", "Text"), ("n", "N")], [
            "Text      N",
            "--------  -",
            "the       7",
            "quick",
            "brown",
            "fox",
            "abcdefgh  8",
            "ijklm no",
        ], max_width=8)

    def test_wrapping_uses_the_full_width(self):
        self.check([{"t": "the quick brown fox"}], [("t", "T")], ["T", "---------", "the quick", "brown fox"], max_width=9)

    def test_a_long_word_after_a_short_one(self):
        # "abcdefg" does not fit behind "x", so it starts on a new line and is cut there.
        self.check([{"t": "x abcdefg y"}], [("t", "T")], ["T", "-----", "x", "abcde", "fg y"], max_width=5)

    def test_long_titles(self):
        self.check([{"n": 1}], [("n", "Number of parts")], ["Number", "    of", " parts", "------", "     1"], max_width=6)

    def test_line_breaks(self):
        self.check([{"a": "one\n\ntwo", "b": 1}], [("a", "A"), ("b", "B")], ["A    B", "---  -", "one  1", "", "two"])
        self.check([{"a": "one two\nthree"}], [("a", "A")], ["A", "-----", "one", "two", "three"], max_width=5)
