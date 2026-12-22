import unittest

from intervalset import IntervalSet


class IntervalSetTest(unittest.TestCase):
    def test_touching_ranges_are_one(self):
        numbers = IntervalSet([(3, 5), (1, 3)])
        self.assertEqual(numbers.ranges(), [(1, 5)])
        self.assertEqual(len(numbers), 4)


if __name__ == "__main__":
    unittest.main()
