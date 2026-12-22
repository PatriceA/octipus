import unittest
from datetime import date

from recurrence import occurrences


class SpecTest(unittest.TestCase):
    def test_month_end_returns_to_its_day(self):
        got = occurrences(date(2026, 1, 31), 1, "month", count=5)
        self.assertEqual([(d.month, d.day) for d in got], [(1, 31), (2, 28), (3, 31), (4, 30), (5, 31)])

    def test_leap_day(self):
        got = occurrences(date(2024, 2, 29), 1, "year", count=5)
        self.assertEqual([d.isoformat() for d in got], ["2024-02-29", "2025-02-28", "2026-02-28", "2027-02-28", "2028-02-29"])

    def test_across_the_year(self):
        got = occurrences(date(2025, 11, 30), 3, "month", count=3)
        self.assertEqual([d.isoformat() for d in got], ["2025-11-30", "2026-02-28", "2026-05-30"])

    def test_until_is_included(self):
        got = occurrences(date(2026, 1, 1), 1, "day", until=date(2026, 1, 3))
        self.assertEqual(len(got), 3)
        self.assertEqual(occurrences(date(2026, 1, 2), 1, "day", until=date(2026, 1, 1)), [])

    def test_count(self):
        for count in range(4):
            self.assertEqual(len(occurrences(date(2026, 1, 1), 1, "day", count=count)), count)

    def test_the_first_limit_ends_the_list(self):
        start, until = date(2026, 1, 1), date(2026, 1, 10)
        self.assertEqual(len(occurrences(start, 1, "day", until=until, count=4)), 4)
        self.assertEqual(len(occurrences(start, 1, "day", until=until, count=40)), 10)

    def test_bad_arguments(self):
        for every, unit in [(0, "day"), (-1, "week"), (1, "fortnight")]:
            with self.assertRaises(ValueError):
                occurrences(date(2026, 1, 1), every, unit, count=2)
