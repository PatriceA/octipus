import unittest

from stock import SNAPSHOT_EVERY, Conflict, EventStore, Warehouse

EVENTS = [{"type": "received", "sku": sku, "amount": 1} for sku in ("a", "b", "c")]


class StoreTest(unittest.TestCase):
    def test_numbers_start_at_one(self):
        store = EventStore()
        a, b, c = EVENTS
        self.assertEqual(store.append("s", [a, b], 0), 2)
        self.assertEqual(store.append("s", [c], 2), 3)
        self.assertEqual(store.read("s"), [(1, a), (2, b), (3, c)])
        self.assertEqual(store.read("s", after=2), [(3, c)])
        self.assertEqual(store.read("other"), [])

    def test_conflicts_add_nothing(self):
        store = EventStore()
        a, b, c = EVENTS
        store.append("s", [a, b], 0)
        for expected in (0, 1, 3):
            with self.assertRaises(Conflict):
                store.append("s", [c, c], expected)
        self.assertEqual([e for _, e in store.read("s")], [a, b])


class WarehouseTest(unittest.TestCase):
    def setUp(self):
        self.store = EventStore()

    def load(self):
        return Warehouse.load(self.store, "north")

    def filled(self, amount=10):
        warehouse = self.load()
        warehouse.receive("bolt", amount)
        warehouse.save()
        return warehouse

    def test_an_order_may_reserve_twice(self):
        warehouse = self.filled()
        warehouse.reserve("bolt", 2, "o")
        warehouse.reserve("bolt", 3, "o")
        self.assertEqual(warehouse.available("bolt"), 5)
        warehouse.ship("o")
        self.assertEqual(warehouse.available("bolt"), 5)

    def test_refused_calls_record_nothing(self):
        warehouse = self.filled()
        with self.assertRaises(ValueError):
            warehouse.reserve("bolt", 11, "o")
        with self.assertRaises(KeyError):
            warehouse.ship("nope")
        with self.assertRaises(KeyError):
            warehouse.cancel("nope")
        self.assertEqual(warehouse.available("bolt"), 10)
        warehouse.save()
        self.assertEqual(len(self.store.read("north")), 1)
        self.assertEqual(self.load().available("bolt"), 10)

    def test_state_is_the_same_around_a_snapshot(self):
        for extra in range(2 * SNAPSHOT_EVERY + 2):
            self.store = EventStore()
            warehouse = self.filled(100)
            for i in range(extra):
                warehouse.reserve("bolt", 1, f"o{i % 3}")
                warehouse.save()
            self.assertEqual(self.load().available("bolt"), 100 - extra, extra)

    def test_a_save_may_jump_over_the_snapshot_number(self):
        reads = []
        warehouse = self.load()
        for _ in range(SNAPSHOT_EVERY + 2):
            warehouse.receive("bolt", 1)
        warehouse.save()
        self.assertIsNotNone(self.store.snapshot("north"))
        plain = self.store.read
        self.store.read = lambda stream, after=0: reads.append(after) or plain(stream, after)
        self.assertEqual(self.load().available("bolt"), SNAPSHOT_EVERY + 2)
        self.assertGreaterEqual(reads[0], SNAPSHOT_EVERY)

    def test_a_loaded_warehouse_does_not_change_the_snapshot(self):
        warehouse = self.load()
        for _ in range(SNAPSHOT_EVERY):
            warehouse.receive("bolt", 1)
        warehouse.reserve("bolt", 1, "o1")
        warehouse.save()
        warehouse.reserve("bolt", 1, "o1")
        warehouse.receive("bolt", 50)
        other = self.load()
        other.reserve("bolt", 2, "o1")
        other.receive("bolt", 7)
        self.assertEqual(self.load().available("bolt"), SNAPSHOT_EVERY - 1)

    def test_two_writers(self):
        self.filled()
        first, second = self.load(), self.load()
        first.receive("bolt", 1)
        second.receive("bolt", 2)
        first.save()
        with self.assertRaises(Conflict):
            second.save()
        self.assertEqual(second.available("bolt"), 12)
        self.assertEqual(self.load().available("bolt"), 11)
        with self.assertRaises(Conflict):
            second.save()
