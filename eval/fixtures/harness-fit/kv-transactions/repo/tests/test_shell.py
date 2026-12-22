import unittest

from kvshell import Shell


class ShellTest(unittest.TestCase):
    def setUp(self):
        self.shell = Shell()

    def test_set_get_del(self):
        self.assertEqual(self.shell.run("SET a one two"), "OK")
        self.assertEqual(self.shell.run("get a"), "one two")
        self.assertEqual(self.shell.run("COUNT one two"), "1")
        self.assertEqual(self.shell.run("DEL a"), "1")
        self.assertEqual(self.shell.run("DEL a"), "0")
        self.assertEqual(self.shell.run("KEYS"), "(empty)")

    def test_mistakes(self):
        self.assertEqual(self.shell.run("SET a"), "ERR usage: SET key value")
        self.assertEqual(self.shell.run("JUMP"), "ERR unknown command")


if __name__ == "__main__":
    unittest.main()
