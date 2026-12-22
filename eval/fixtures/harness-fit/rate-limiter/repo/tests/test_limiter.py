import unittest

from ratelimit import Limiter


class LimiterTest(unittest.TestCase):
    def setUp(self):
        self.now = 100.0
        self.limiter = Limiter(1, 3, lambda: self.now)

    def test_burst_then_one_per_second(self):
        self.assertEqual([self.limiter.allow("a") for _ in range(4)], [True, True, True, False])

    def test_clients_are_apart(self):
        for _ in range(3):
            self.limiter.allow("a")
        self.assertTrue(self.limiter.allow("b"))


if __name__ == "__main__":
    unittest.main()
