import unittest
from decimal import Decimal

from billing import Invoice, Line

D = Decimal


class SpecTest(unittest.TestCase):
    def test_lines_round_half_away_from_zero(self):
        for quantity, cents in [("0.5", 1), ("1.5", 2), ("2.5", 3), ("2.4", 2), ("-0.5", -1), ("-2.5", -3)]:
            self.assertEqual(Line("x", D(quantity), 1).net, cents, quantity)

    def test_tax_is_rounded_once_per_rate(self):
        invoice = Invoice([Line("a", D(1), 3), Line("b", D(1), 3), Line("c", D(1), 3)])
        self.assertEqual(invoice.taxes(), {D("0.19"): 2})
        self.assertEqual(invoice.total, 11)

    def test_rates_are_kept_apart(self):
        invoice = Invoice([Line("a", D(1), 50, D("0.07")), Line("b", D(1), 50), Line("c", D(1), 100, D("0.07"))])
        self.assertEqual(invoice.taxes(), {D("0.07"): 11, D("0.19"): 10})

    def test_left_over_cents_go_to_the_largest_fractions(self):
        # Shares of 10: 1.0, 2.94..., 6.05... -> the second line gets the cent.
        invoice = Invoice([Line("a", D(1), 17), Line("b", D(1), 50), Line("c", D(1), 103)], discount=10)
        self.assertEqual(invoice.discounted_nets(), [16, 47, 97])

    def test_ties_go_to_the_earlier_line(self):
        invoice = Invoice([Line(str(i), D(1), 100) for i in range(3)], discount=100)
        self.assertEqual(invoice.discounted_nets(), [66, 67, 67])

    def test_the_shares_add_up(self):
        for discount in range(1, 200, 7):
            invoice = Invoice([Line("a", D(1), 33), Line("b", D(3), 41), Line("c", D("1.5"), 77)], discount=discount)
            self.assertEqual(sum(invoice.discounted_nets()), invoice.net - discount)

    def test_a_credit_note_is_the_exact_negative(self):
        lines = [("2.5", 1, "0.19"), ("1.5", 333, "0.07"), ("1", 50, "0.19")]
        invoice = Invoice([Line("x", D(q), p, D(r)) for q, p, r in lines])
        credit = Invoice([Line("x", -D(q), p, D(r)) for q, p, r in lines])
        self.assertEqual(credit.total, -invoice.total)

    def test_impossible_discounts_are_refused(self):
        line = Line("a", D(1), 100)
        for invoice in [Invoice([line], 101), Invoice([line], -1), Invoice([Line("a", D(-1), 100)], 5), Invoice([], 5)]:
            with self.assertRaises(ValueError):
                invoice.discounted_nets()
