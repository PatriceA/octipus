import unittest

from stock import EventStore, Warehouse


class WarehouseTest(unittest.TestCase):
    def test_reserve_and_ship(self):
        warehouse = Warehouse(EventStore(), "north")
        warehouse.receive("bolt", 10)
        warehouse.reserve("bolt", 4, "o1")
        self.assertEqual(warehouse.available("bolt"), 6)
        warehouse.ship("o1")
        self.assertEqual(warehouse.available("bolt"), 6)

    def test_load_sees_what_was_saved(self):
        store = EventStore()
        warehouse = Warehouse(store, "north")
        warehouse.receive("bolt", 10)
        warehouse.save()
        self.assertEqual(Warehouse.load(store, "north").available("bolt"), 10)


if __name__ == "__main__":
    unittest.main()
