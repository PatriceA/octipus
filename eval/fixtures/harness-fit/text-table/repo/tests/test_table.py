import unittest

from texttable import format_table


class TableTest(unittest.TestCase):
    def test_the_example(self):
        rows = [{"name": "bolt", "price": 1.5}, {"name": "washer", "price": 12}]
        self.assertEqual(format_table(rows, [("name", "Name"), ("price", "Price")]), "\n".join([
            "Name    Price", "------  -----", "bolt      1.5", "washer     12",
        ]))


if __name__ == "__main__":
    unittest.main()
