import unittest

from access import App


def app(*rules, groups=None, owners=None):
    names = ["who", "where", "action", "effect"]
    return App.from_dict({
        "groups": groups or {},
        "owners": owners or {},
        "rules": [dict(zip(names, rule.split("|"))) for rule in rules],
    })


class WhoTest(unittest.TestCase):
    def test_nested_groups_at_any_depth(self):
        groups = {"d": ["group:c"], "c": ["group:b"], "b": ["group:a"], "a": ["ada"], "e": ["group:d"]}
        for name in groups:
            self.assertTrue(app(f"group:{name}||view|allow", groups=groups).may("ada", "view", "x"), name)

    def test_groups_that_contain_each_other(self):
        groups = {"a": ["ada", "group:b"], "b": ["group:a", "bob"]}
        for user in ("ada", "bob"):
            for name in groups:
                self.assertTrue(app(f"group:{name}||view|allow", groups=groups).may(user, "view", "x"))
        self.assertFalse(app("group:a||view|allow", groups=groups).may("eve", "view", "x"))


class WhereTest(unittest.TestCase):
    def test_the_root_folder(self):
        self.assertTrue(app("everyone||view|allow").may("ada", "view", "a/b/c.md"))

    def test_names_that_begin_alike(self):
        rule = "everyone|hand|view|allow"
        self.assertFalse(app(rule).may("ada", "view", "handbook/a.md"))
        self.assertFalse(app(rule).may("ada", "view", "x/hand"))
        self.assertTrue(app(rule).may("ada", "view", "hand/a.md"))

    def test_one_document(self):
        rule = "user:ada|a/b.md|edit|allow"
        self.assertTrue(app(rule).may("ada", "edit", "a/b.md"))
        self.assertFalse(app(rule).may("ada", "edit", "a/c.md"))


class WhatTest(unittest.TestCase):
    def test_allow_reaches_down_and_deny_up(self):
        for action, expected in [("view", True), ("comment", False), ("edit", False), ("admin", False)]:
            rules = ["everyone|a|admin|allow", "everyone|a/b|comment|deny"]
            self.assertEqual(app(*rules).may("ada", action, "a/b/c"), expected, action)
        for action, expected in [("view", True), ("comment", True), ("edit", False), ("admin", False)]:
            self.assertEqual(app("everyone||comment|allow").may("ada", action, "a"), expected, action)


class WinnerTest(unittest.TestCase):
    def test_the_closest_place_wins_over_the_person(self):
        rules = ["user:ada|a|view|allow", "everyone|a/b|view|deny"]
        self.assertFalse(app(*rules).may("ada", "view", "a/b/c"))
        self.assertTrue(app(*rules).may("ada", "view", "a/x"))

    def test_the_person_wins_on_the_same_place(self):
        groups = {"g": ["ada"]}
        rules = ["everyone|a|view|allow", "group:g|a|view|deny", "user:ada|a|view|allow"]
        self.assertTrue(app(*rules, groups=groups).may("ada", "view", "a/b"))
        self.assertFalse(app(*rules[:2], groups=groups).may("ada", "view", "a/b"))

    def test_deny_wins_a_tie_in_any_order(self):
        groups = {"g": ["ada"], "h": ["ada"]}
        rules = ["group:g|a|edit|allow", "group:h|a|view|deny"]
        for order in (rules, rules[::-1]):
            self.assertFalse(app(*order, groups=groups).may("ada", "view", "a/b"))

    def test_rules_about_other_actions_do_not_count(self):
        rules = ["everyone||edit|allow", "everyone|a/b|admin|deny", "everyone|a|view|allow"]
        self.assertTrue(app(*rules).may("ada", "edit", "a/b"))

    def test_owners(self):
        owners = {"a/b": "ada"}
        self.assertTrue(app(owners=owners).may("ada", "admin", "a/b"))
        self.assertTrue(app("user:ada||view|deny", owners=owners).may("ada", "admin", "a/b"))
        self.assertFalse(app(owners=owners).may("bob", "view", "a/b"))
        self.assertFalse(app(owners=owners).may("ada", "view", "a/c"))
