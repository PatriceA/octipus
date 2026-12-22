import unittest

from access import App


class AccessTest(unittest.TestCase):
    def test_a_folder_rule_covers_its_documents(self):
        app = App.from_dict({
            "groups": {"staff": ["ada"]},
            "rules": [{"who": "group:staff", "where": "handbook", "action": "edit", "effect": "allow"}],
        })
        self.assertTrue(app.may("ada", "edit", "handbook/hr/leave.md"))
        self.assertTrue(app.may("ada", "view", "handbook/hr/leave.md"))
        self.assertFalse(app.may("eve", "view", "handbook/hr/leave.md"))


if __name__ == "__main__":
    unittest.main()
