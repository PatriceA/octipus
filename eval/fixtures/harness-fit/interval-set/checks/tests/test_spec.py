import random
import unittest

from intervalset import IntervalSet


class SpecTest(unittest.TestCase):
    def test_add(self):
        s = IntervalSet()
        for start, end in [(10, 20), (30, 40), (15, 32), (5, 5), (50, 60)]:
            s.add(start, end)
        self.assertEqual(s.ranges(), [(10, 40), (50, 60)])

    def test_remove(self):
        s = IntervalSet([(0, 10), (20, 30)])
        s.remove(3, 5)
        s.remove(8, 22)
        s.remove(29, 100)
        s.remove(1, 1)
        self.assertEqual(s.ranges(), [(0, 3), (5, 8), (22, 29)])

    def test_backwards_ranges(self):
        for call in (lambda: IntervalSet([(2, 1)]), lambda: IntervalSet().add(2, 1), lambda: IntervalSet().remove(2, 1)):
            with self.assertRaises(ValueError):
                call()

    def test_as_a_collection(self):
        s = IntervalSet([(1, 3), (7, 8)])
        self.assertEqual([n in s for n in (0, 1, 2, 3, 7, 8)], [False, True, True, False, True, False])
        self.assertEqual((list(s), len(s), bool(s)), ([1, 2, 7], 3, True))
        self.assertFalse(IntervalSet())
        self.assertEqual(s, IntervalSet([(7, 8), (1, 2), (2, 3)]))
        self.assertNotEqual(s, IntervalSet([(1, 3)]))

    def test_operators_make_new_sets(self):
        a, b = IntervalSet([(0, 10), (20, 30)]), IntervalSet([(5, 25), (40, 41)])
        self.assertEqual((a | b).ranges(), [(0, 30), (40, 41)])
        self.assertEqual((a & b).ranges(), [(5, 10), (20, 25)])
        self.assertEqual((a - b).ranges(), [(0, 5), (25, 30)])
        self.assertEqual((a.ranges(), b.ranges()), ([(0, 10), (20, 30)], [(5, 25), (40, 41)]))
        union = a | b
        union.add(100, 101)
        self.assertNotIn(100, a)

    def test_gaps(self):
        s = IntervalSet([(2, 4), (6, 8)])
        self.assertEqual(s.gaps(0, 10), [(0, 2), (4, 6), (8, 10)])
        self.assertEqual(s.gaps(3, 7), [(4, 6)])
        self.assertEqual(s.gaps(2, 4), [])
        self.assertEqual(IntervalSet().gaps(1, 2), [(1, 2)])

    def test_first_free(self):
        s = IntervalSet([(0, 5), (7, 10), (13, 14)])
        self.assertEqual([s.first_free(n) for n in (1, 2, 3, 4)], [5, 5, 10, 14])
        self.assertEqual(s.first_free(1, start=6), 6)
        self.assertEqual(s.first_free(2, start=6), 10)
        self.assertEqual(s.first_free(3, start=100), 100)
        self.assertEqual(IntervalSet([(0, 2)]).first_free(5, start=-3), 2)
        with self.assertRaises(ValueError):
            s.first_free(0)

    def test_against_a_plain_set(self):
        rng = random.Random(7)
        for _ in range(60):
            s, plain = IntervalSet(), set()
            for _ in range(25):
                start = rng.randrange(60)
                end = start + rng.randrange(12)
                if rng.random() < 0.6:
                    s.add(start, end)
                    plain |= set(range(start, end))
                else:
                    s.remove(start, end)
                    plain -= set(range(start, end))
                self.assertEqual(list(s), sorted(plain))
            ranges = s.ranges()
            self.assertTrue(all(a[1] < b[0] for a, b in zip(ranges, ranges[1:])))

    def test_size(self):
        s = IntervalSet([(0, 10**12)])
        s.remove(5, 6)
        self.assertEqual(len(s.ranges()), 2)
        self.assertIn(10**11, s)
        many = IntervalSet((i * 10, i * 10 + 5) for i in range(20000))
        self.assertEqual(sum(i * 5 in many for i in range(40000)), 20000)
