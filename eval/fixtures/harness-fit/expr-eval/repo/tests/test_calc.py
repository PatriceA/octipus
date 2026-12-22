import unittest

from calc import CalcError, evaluate


class CalcTest(unittest.TestCase):
    def test_first_steps(self):
        self.assertEqual(evaluate("1 + 2 * 3"), 7)
        self.assertEqual(evaluate("(1 + 2) * n", {"n": 3}), 9)
        with self.assertRaises(CalcError) as caught:
            evaluate("1 + * 2")
        self.assertEqual(caught.exception.position, 4)


if __name__ == "__main__":
    unittest.main()
