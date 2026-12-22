import unittest
from decimal import Decimal

from billing import Invoice, Line


class InvoiceTest(unittest.TestCase):
    def test_plain_invoice(self):
        invoice = Invoice([Line("work", Decimal(2), 5000)])
        self.assertEqual(invoice.net, 10000)
        self.assertEqual(invoice.taxes(), {Decimal("0.19"): 1900})
        self.assertEqual(invoice.total, 11900)

    def test_half_a_cent_goes_up(self):
        self.assertEqual(Line("parts", Decimal("2.5"), 1).net, 3)


if __name__ == "__main__":
    unittest.main()
