import unittest

from versions import best, compare, matches


class VersionsTest(unittest.TestCase):
    def test_first_steps(self):
        self.assertEqual(compare("1.10.0", "1.9.0"), 1)
        self.assertTrue(matches("1.4.2", "^1.2.0"))
        self.assertFalse(matches("2.0.0", "^1.2.0"))
        self.assertEqual(best(["1.0.0", "1.3.0", "2.0.0"], "~1.3.0 || ^1.0.0"), "1.3.0")


if __name__ == "__main__":
    unittest.main()
