import unittest

from ttlcache import Cache


class SpecTest(unittest.TestCase):
    def setUp(self):
        self.now = 0
        self.cache = Cache(2, 10, lambda: self.now)

    def at(self, now):
        self.now = now
        return self.cache

    def test_expires_exactly_at_the_ttl(self):
        self.cache.put("a", 1)
        self.assertEqual(self.at(9).get("a"), 1)
        self.assertEqual(self.at(10).get("a", "gone"), "gone")

    def test_reading_does_not_extend_the_lifetime(self):
        self.cache.put("a", 1)
        self.at(6).get("a")
        self.assertIsNone(self.at(12).get("a"))

    def test_writing_restarts_the_lifetime(self):
        self.cache.put("a", 1)
        self.at(6).put("a", 2)
        self.assertEqual(self.at(12).get("a"), 2)

    def test_overwriting_never_evicts(self):
        self.cache.put("a", 1)
        self.cache.put("b", 2)
        self.cache.put("b", 3)
        self.assertEqual((self.cache.get("a"), self.cache.get("b")), (1, 3))
        self.assertEqual(self.cache.stats()["evictions"], 0)

    def test_overwriting_makes_it_the_most_recent(self):
        self.cache.put("a", 1)
        self.cache.put("b", 2)
        self.cache.put("a", 3)
        self.cache.put("c", 4)
        self.assertEqual((self.cache.get("a"), self.cache.get("b")), (3, None))

    def test_expired_entries_make_room_first(self):
        self.cache.put("old", 1)
        self.at(5).put("young", 2)
        self.at(9).get("old")  # now the least recently used entry is "young"
        self.at(11).put("new", 3)
        self.assertEqual(self.cache.get("young"), 2)
        self.assertEqual(self.cache.stats()["evictions"], 0)
        self.assertEqual(self.cache.stats()["expirations"], 1)

    def test_len_counts_live_entries(self):
        self.cache.put("a", 1)
        self.at(5).put("b", 2)
        self.assertEqual(len(self.cache), 2)
        self.assertEqual(len(self.at(10)), 1)
        self.assertEqual(len(self.at(15)), 0)

    def test_an_expiration_counts_once(self):
        self.cache.put("a", 1)
        self.at(20).get("a")
        self.cache.get("a")
        len(self.cache)
        self.assertEqual(self.cache.stats(), {"hits": 0, "misses": 2, "evictions": 0, "expirations": 1})

    def test_stored_none_is_a_hit(self):
        self.cache.put("a", None)
        self.assertIsNone(self.cache.get("a", "default"))
        self.assertEqual(self.cache.stats()["hits"], 1)
