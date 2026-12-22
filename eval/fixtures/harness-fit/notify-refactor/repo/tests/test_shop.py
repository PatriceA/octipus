import unittest
from unittest import mock

from shop import accounts, channels

ADA = {"name": "Ada", "email": "ada@example.com", "phone": "+1", "channel": "email", "topics": ["tools"]}


class ShopTest(unittest.TestCase):
    def test_welcome(self):
        with mock.patch.object(channels, "email") as email:
            accounts.welcome(ADA)
        email.assert_called_once_with("ada@example.com", "Welcome, Ada", "")


if __name__ == "__main__":
    unittest.main()
