import unittest

from ignorerules import Rules


class SpecTest(unittest.TestCase):
    def check(self, text, ignored=(), kept=()):
        rules = Rules(text)
        for path in ignored:
            self.assertTrue(rules.ignored(path.rstrip("/"), is_dir=path.endswith("/")), f"{text!r} should ignore {path}")
        for path in kept:
            self.assertFalse(rules.ignored(path.rstrip("/"), is_dir=path.endswith("/")), f"{text!r} should keep {path}")

    def test_the_whole_name_has_to_match(self):
        self.check("*.o", ["a.o"], ["a.old", "a.o.txt"])
        self.check("log", ["log", "a/log"], ["login", "blog", "a/blog"])

    def test_other_characters_stand_for_themselves(self):
        self.check("a.b+c", ["a.b+c"], ["axb+c", "a.bbc"])
        self.check("x(1)", ["x(1)"], ["x1"])

    def test_one_character(self):
        self.check("a?c", ["abc", "d/a.c"], ["ac", "abbc"])
        self.check("a?c/x", ["abc/x"], ["a/c/x"])

    def test_character_lists(self):
        self.check("file[0-9a]", ["file3", "filea"], ["fileb", "file"])
        self.check("file[!0-9]", ["filea"], ["file3"])
        self.check("d/a[!b]c", ["d/axc"], ["d/abc", "d/a/c"])

    def test_spaces_at_the_end(self):
        self.check("a.txt   ", ["a.txt"])
        self.check(" lead", [" lead"], ["lead"])

    def test_directories_only(self):
        self.check("build/", ["build/", "x/build/"], ["build", "x/build"])

    def test_a_slash_inside_means_from_the_top(self):
        self.check("docs/*.txt", ["docs/a.txt"], ["x/docs/a.txt", "docs/x/a.txt"])

    def test_leading_double_star(self):
        self.check("**/cache/x", ["cache/x", "a/cache/x", "a/b/cache/x"], ["mycache/x", "a/mycache/x"])

    def test_double_star_between(self):
        self.check("a/**/b", ["a/b", "a/x/b", "a/x/y/b"], ["ab", "a/xb", "x/a/b"])

    def test_double_star_at_the_end(self):
        self.check("logs/**", ["logs/a", "logs/a/b", "logs/a/"], ["logs/", "logs"])

    def test_the_last_match_decides(self):
        self.check("*.log\n!keep.log", ["a.log"], ["keep.log", "x/keep.log"])
        self.check("!keep.log\n*.log", ["keep.log"])
        self.check("*.log\n!keep.log\nkeep.log", ["keep.log"])

    def test_everything_in_an_ignored_directory(self):
        self.check("build/", ["build/a", "build/x/y", "src/build/a"], ["src/a"])
        self.check("node", ["node/a/b.js"])
        self.check("build/\n!build/keep.txt", ["build/keep.txt"])

    def test_taking_back_what_is_below(self):
        self.check("logs/*\n!logs/keep.txt", ["logs/a"], ["logs/keep.txt", "logs/"])
        self.check("logs/*\n!logs/sub/\nlogs/sub/*.tmp", ["logs/a", "logs/sub/a.tmp"], ["logs/sub/", "logs/sub/a"])
