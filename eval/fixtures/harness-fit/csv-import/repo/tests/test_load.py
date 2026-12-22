import unittest

import contacts


class LoadTest(unittest.TestCase):
    def test_simple_table(self):
        text = "name,email,tags\nAda,ada@example.com,math; code\n"
        self.assertEqual(
            contacts.load(text),
            [{"name": "Ada", "email": "ada@example.com", "tags": ["math", "code"]}],
        )

    def test_quoted_delimiter(self):
        text = 'name,email,tags\n"Lovelace, Ada",ada@example.com,x\n'
        self.assertEqual(contacts.load(text)[0]["name"], "Lovelace, Ada")


if __name__ == "__main__":
    unittest.main()
