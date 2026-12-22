import unittest

from versions import best, compare, matches


class CompareTest(unittest.TestCase):
    def test_order(self):
        rising = ["0.0.9", "0.0.10", "0.1.0", "1.0.0-1", "1.0.0-2", "1.0.0-10", "1.0.0-a", "1.0.0-a.1", "1.0.0-a.b", "1.0.0-b",
                  "1.0.0-rc-1", "1.0.0", "1.0.1-a", "1.0.1", "1.2.0", "10.0.0"]
        for i, a in enumerate(rising):
            for j, b in enumerate(rising):
                self.assertEqual(compare(a, b), (i > j) - (i < j), (a, b))

    def test_build_data(self):
        self.assertEqual(compare("1.0.0+a", "1.0.0+b.007"), 0)
        self.assertEqual(compare("1.0.0-x+a", "1.0.0-x"), 0)

    def test_unreadable(self):
        for text in ["1.2", "1.2.3.4", "01.2.3", "1.2.3-", "1.2.3-a..b", "1.2.3-01", "1.2.3+", "v1.2.3", "1.2.x", "", " 1.2.3", "1.2.3-ä", "1.-2.3", "1.2.٣"]:
            with self.assertRaises(ValueError, msg=text):
                compare(text, "1.0.0")


class RangeTest(unittest.TestCase):
    def check(self, range, yes="", no=""):
        for version in yes.split():
            self.assertTrue(matches(version, range), f"{version} in {range}")
        for version in no.split():
            self.assertFalse(matches(version, range), f"{version} in {range}")

    def test_operators(self):
        self.check("1.2.3", "1.2.3 1.2.3+x", "1.2.4 1.2.3-a")
        self.check("=1.2.3", "1.2.3", "1.2.4")
        self.check(">1.2.3", "1.2.4 2.0.0", "1.2.3")
        self.check(">=1.2.3", "1.2.3", "1.2.2")
        self.check("<1.2.3", "1.2.2 0.0.0", "1.2.3")
        self.check("<=1.2.3", "1.2.3", "1.2.4")

    def test_caret(self):
        self.check("^1.2.3", "1.2.3 1.9.0", "1.2.2 2.0.0")
        self.check("^0.2.3", "0.2.3 0.2.9", "0.2.2 0.3.0 1.0.0")
        self.check("^0.0.3", "0.0.3", "0.0.2 0.0.4")
        self.check("^1.2", "1.2.0 1.3.0", "1.1.9 2.0.0")
        self.check("^0.0", "0.0.0 0.0.9", "0.1.0")
        self.check("^0", "0.0.0 0.9.0", "1.0.0")

    def test_tilde(self):
        self.check("~1.2.3", "1.2.3 1.2.9", "1.2.2 1.3.0")
        self.check("~1.2", "1.2.0 1.2.9", "1.3.0")
        self.check("~1", "1.0.0 1.9.9", "2.0.0 0.9.0")

    def test_partial(self):
        self.check("1.2.x", "1.2.0 1.2.9", "1.3.0 1.1.9")
        self.check("1.x", "1.0.0 1.9.0", "2.0.0")
        self.check("1.2", "1.2.7", "1.20.0")
        self.check("1", "1.0.0 1.5.1", "10.0.0")
        self.check("*", "0.0.0 99.0.0", "1.0.0-a")

    def test_and_or(self):
        self.check(">=1.2.0 <2.0.0", "1.2.0 1.9.9", "1.1.0 2.0.0")
        self.check("^1.0.0 || ^3.0.0", "1.5.0 3.0.0", "2.0.0")
        self.check("1.0.0||>=2.0.0   <3.0.0", "1.0.0 2.1.0", "1.0.1 3.0.0")

    def test_pre_releases(self):
        self.check(">=1.0.0", no="2.0.0-rc.1")
        self.check("^2.0.0", no="2.0.0-rc.1 2.1.0-rc.1")
        self.check("^2.0.0-rc.1", "2.0.0-rc.1 2.0.0-rc.2 2.0.0 2.1.0", "2.0.0-beta 2.1.0-rc.1 3.0.0-rc.1")
        self.check("^1.0.0-beta", no="2.0.0-rc.1 2.0.0-beta")
        self.check(">1.0.0-a <1.0.0", "1.0.0-b", "1.0.0-a 1.0.0")
        self.check(">=1.0.0-a || >=2.0.0", "1.0.0-b", "2.0.0-b")
        self.check("~0.0.3-x", "0.0.3-y 0.0.4", "0.0.4-y")

    def test_unreadable(self):
        for text in ["", " ", "||", "1.0.0 ||", ">1.2", ">= 1.2.3", "^", "1.2.3.4", "1.x.3", "x.1", "=>1.0.0", "1.2.x-a", "^1.2-a", "^*", "1.0.0 | 2.0.0"]:
            with self.assertRaises(ValueError, msg=text):
                matches("1.0.0", text)

    def test_best(self):
        self.assertEqual(best(["1.0.0", "1.10.0", "1.9.0", "2.0.0-a", "2.0.0"], "^1.0.0"), "1.10.0")
        self.assertEqual(best(["1.0.0+one", "1.0.0+two"], "1"), "1.0.0+one")
        self.assertIsNone(best(["1.0.0"], "^2.0.0"))
        self.assertIsNone(best([], "*"))
