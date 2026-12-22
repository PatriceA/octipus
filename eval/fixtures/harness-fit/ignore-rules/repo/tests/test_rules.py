import unittest

from ignorerules import Rules


class RulesTest(unittest.TestCase):
    def test_names_at_any_depth(self):
        rules = Rules("*.o\n# a comment\n\n")
        self.assertTrue(rules.ignored("main.o"))
        self.assertTrue(rules.ignored("src/lib/main.o"))
        self.assertFalse(rules.ignored("main.c"))

    def test_from_the_top(self):
        rules = Rules("/todo.txt")
        self.assertTrue(rules.ignored("todo.txt"))
        self.assertFalse(rules.ignored("docs/todo.txt"))


if __name__ == "__main__":
    unittest.main()
