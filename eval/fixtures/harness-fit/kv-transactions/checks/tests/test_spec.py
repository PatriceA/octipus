import unittest

from kvshell import Shell


class SpecTest(unittest.TestCase):
    def setUp(self):
        self.shell = Shell()

    def check(self, script):
        """Each line is `command => answer`."""
        for line in script.strip().splitlines():
            command, _, expected = line.strip().partition(" => ")
            self.assertEqual(self.shell.run(command), expected, command)

    def test_rollback(self):
        self.check("""
            SET a 1 => OK
            SET b 1 => OK
            BEGIN => OK
            SET a 2 => OK
            DEL b => 1
            SET c 3 => OK
            GET a => 2
            GET b => (nil)
            COUNT 1 => 0
            KEYS => a c
            ROLLBACK => OK
            GET a => 1
            GET b => 1
            GET c => (nil)
            COUNT 1 => 2
            COUNT 2 => 0
            COUNT 3 => 0
            KEYS => a b
        """)

    def test_commit(self):
        self.check("""
            BEGIN => OK
            SET a 1 => OK
            COMMIT => OK
            GET a => 1
            ROLLBACK => ERR no transaction
            COMMIT => ERR no transaction
        """)

    def test_an_inner_commit_belongs_to_the_outer_one(self):
        self.check("""
            SET a 1 => OK
            BEGIN => OK
            SET a 2 => OK
            BEGIN => OK
            SET a 3 => OK
            SET b 3 => OK
            COMMIT => OK
            GET a => 3
            COUNT 3 => 2
            ROLLBACK => OK
            GET a => 1
            GET b => (nil)
            COUNT 1 => 1
            COUNT 3 => 0
            ROLLBACK => ERR no transaction
        """)

    def test_an_inner_rollback_keeps_the_outer_one(self):
        self.check("""
            BEGIN => OK
            SET a 1 => OK
            BEGIN => OK
            DEL a => 1
            SET a 2 => OK
            SET a 3 => OK
            ROLLBACK => OK
            GET a => 1
            COUNT 1 => 1
            COMMIT => OK
            GET a => 1
        """)

    def test_depth_and_changed_keys(self):
        self.check("""
            DEPTH => 0
            CHANGES => (empty)
            SET a 1 => OK
            SET z 1 => OK
            BEGIN => OK
            SET b 1 => OK
            SET a 1 => OK
            DEL z => 1
            BEGIN => OK
            SET c 1 => OK
            DEPTH => 2
            CHANGES => b c z
            DEL b => 1
            CHANGES => c z
            ROLLBACK => OK
            DEPTH => 1
            CHANGES => b z
            COMMIT => OK
            CHANGES => (empty)
        """)

    def test_words(self):
        self.check("""
            begin => OK
            BEGIN now => ERR usage: BEGIN
            COMMIT x => ERR usage: COMMIT
            ROLLBACK x => ERR usage: ROLLBACK
            DEPTH => 1
        """)

    def test_beginning_costs_nothing(self):
        for i in range(20000):
            self.shell.run(f"SET k{i} v{i % 7}")
        for i in range(2000):
            self.shell.run("BEGIN")
            self.shell.run(f"SET k{i} x")
        self.assertEqual(self.shell.run("COUNT x"), "2000")
        for _ in range(2000):
            self.shell.run("ROLLBACK")
        self.assertEqual(self.shell.run("COUNT x"), "0")
        self.assertEqual(self.shell.run("GET k8"), "v1")
