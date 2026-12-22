import unittest

from metrics import Registry


class MetricsTest(unittest.TestCase):
    def test_counters(self):
        registry = Registry()
        hits = registry.counter("hits", "Hits.", ["path"])
        hits.labels(path="/b").inc()
        hits.labels(path="/a").inc(2)
        registry.counter("errors", "Errors.").inc()
        self.assertEqual(registry.text(), "\n".join([
            "# HELP hits Hits.", "# TYPE hits counter", 'hits{path="/a"} 2', 'hits{path="/b"} 1',
            "# HELP errors Errors.", "# TYPE errors counter", "errors 1", "",
        ]))


if __name__ == "__main__":
    unittest.main()
