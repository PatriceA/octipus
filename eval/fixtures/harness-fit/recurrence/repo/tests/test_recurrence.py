import unittest
from datetime import date

from recurrence import occurrences


class RecurrenceTest(unittest.TestCase):
    def test_every_other_week(self):
        got = occurrences(date(2026, 3, 2), 2, "week", until=date(2026, 4, 1))
        self.assertEqual(got, [date(2026, 3, 2), date(2026, 3, 16), date(2026, 3, 30)])

    def test_needs_a_limit(self):
        with self.assertRaises(ValueError):
            occurrences(date(2026, 1, 1), 1, "day")


if __name__ == "__main__":
    unittest.main()
