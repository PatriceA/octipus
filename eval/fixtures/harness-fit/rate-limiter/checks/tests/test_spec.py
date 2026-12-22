import unittest

from ratelimit import Limiter


class SpecTest(unittest.TestCase):
    def setUp(self):
        self.now = 100.0

    def limiter(self, rate, burst):
        return Limiter(rate, burst, lambda: self.now)

    def test_a_refusal_takes_nothing(self):
        limiter = self.limiter(1, 3)
        self.assertFalse(limiter.allow("a", 4))
        self.assertTrue(limiter.allow("a", 3))
        for _ in range(5):
            self.assertFalse(limiter.allow("a"))
        self.now += 1
        self.assertTrue(limiter.allow("a"))

    def test_asking_often_loses_no_time(self):
        limiter = self.limiter(2, 1)
        self.assertTrue(limiter.allow("a"))
        answers = []
        for _ in range(8):
            self.now += 0.125
            answers.append(limiter.allow("a"))
        self.assertEqual(answers, [False, False, False, True] * 2)

    def test_never_more_than_burst(self):
        limiter = self.limiter(5, 2)
        limiter.allow("a")
        self.now += 1000
        self.assertEqual([limiter.allow("a") for _ in range(3)], [True, True, False])

    def test_wait(self):
        limiter = self.limiter(2, 4)
        self.assertEqual(limiter.wait("a", 4), 0)
        limiter.allow("a", 4)
        self.assertAlmostEqual(limiter.wait("a"), 0.5)
        self.assertAlmostEqual(limiter.wait("a", 3), 1.5)
        self.assertEqual(limiter.wait("a", 5), float("inf"))
        self.now += 1.5
        self.assertEqual(limiter.wait("a", 3), 0)
        self.assertTrue(limiter.allow("a", 3))

    def test_the_clock_jumps_back(self):
        limiter = self.limiter(1, 2)
        limiter.allow("a")
        self.now -= 50
        self.assertTrue(limiter.allow("a"))
        self.assertFalse(limiter.allow("a"))
        self.now += 1
        self.assertTrue(limiter.allow("a"))
        self.assertFalse(limiter.allow("a"))

    def test_prune(self):
        limiter = self.limiter(1, 2)
        limiter.allow("a")
        limiter.allow("b", 2)
        self.assertEqual(limiter.prune(), 0)
        self.now += 1
        self.assertEqual(limiter.prune(), 1)
        self.assertEqual(limiter.prune(), 0)
        self.assertEqual([limiter.allow("a"), limiter.allow("a"), limiter.allow("a")], [True, True, False])
        self.assertEqual([limiter.allow("b"), limiter.allow("b")], [True, False])

    def test_bad_values(self):
        for rate, burst in [(0, 1), (1, 0), (-1, 1)]:
            with self.assertRaises(ValueError):
                self.limiter(rate, burst)
        limiter = self.limiter(1, 1)
        for cost in (0, -1):
            with self.assertRaises(ValueError):
                limiter.allow("a", cost)
            with self.assertRaises(ValueError):
                limiter.wait("a", cost)
