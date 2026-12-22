import unittest

from metrics import Registry


def body(registry):
    return [line for line in registry.text().splitlines() if not line.startswith("#")]


class HistogramTest(unittest.TestCase):
    def setUp(self):
        self.registry = Registry()

    def test_buckets_add_up(self):
        size = self.registry.histogram("size", "Sizes.", buckets=[1, 5, 10])
        for value in (0.5, 1, 1.5, 7, 100):
            size.observe(value)
        self.assertEqual(self.registry.text().splitlines(), [
            "# HELP size Sizes.", "# TYPE size histogram",
            'size_bucket{le="1"} 2', 'size_bucket{le="5"} 3', 'size_bucket{le="10"} 4', 'size_bucket{le="+Inf"} 5',
            "size_sum 110", "size_count 5",
        ])

    def test_labels(self):
        took = self.registry.histogram("took", "Time.", ["path"], buckets=[0.5])
        took.labels(path="/b").observe(1)
        took.labels(path="/a").observe(0.25)
        self.assertEqual(body(self.registry), [
            'took_bucket{path="/a",le="0.5"} 1', 'took_bucket{path="/a",le="+Inf"} 1',
            'took_sum{path="/a"} 0.25', 'took_count{path="/a"} 1',
            'took_bucket{path="/b",le="0.5"} 0', 'took_bucket{path="/b",le="+Inf"} 1',
            'took_sum{path="/b"} 1', 'took_count{path="/b"} 1',
        ])

    def test_bad_buckets_and_labels(self):
        for buckets in ([], [1, 1], [2, 1]):
            with self.assertRaises(ValueError):
                self.registry.histogram("h", "x", buckets=buckets)
        with self.assertRaises(ValueError):
            self.registry.histogram("h", "x", ["le"], buckets=[1])
        self.registry.histogram("h", "x", buckets=[1])

    def test_names_are_shared_between_kinds(self):
        self.registry.counter("a", "x")
        with self.assertRaises(ValueError):
            self.registry.histogram("a", "x", buckets=[1])

    def test_whole_numbers(self):
        h = self.registry.histogram("h", "x", buckets=[1.0, 2.5])
        h.observe(0.5)
        h.observe(0.5)
        self.assertEqual(body(self.registry), ['h_bucket{le="1"} 2', 'h_bucket{le="2.5"} 2', 'h_bucket{le="+Inf"} 2', "h_sum 1", "h_count 2"])


class GaugeTest(unittest.TestCase):
    def test_gauge(self):
        registry = Registry()
        gauge = registry.gauge("temp", "Heat.", ["room"])
        gauge.labels(room="x").set(20.5)
        gauge.labels(room="x").inc(2)
        gauge.labels(room="x").dec()
        gauge.labels(room="y").dec(3)
        self.assertEqual(registry.text().splitlines()[1:], ["# TYPE temp gauge", 'temp{room="x"} 21.5', 'temp{room="y"} -3'])

    def test_without_labels(self):
        registry = Registry()
        gauge = registry.gauge("g", "x")
        gauge.set(5)
        gauge.dec(2)
        gauge.inc()
        self.assertEqual(body(registry), ["g 4"])


class EscapeTest(unittest.TestCase):
    def test_label_values(self):
        registry = Registry()
        registry.counter("c", "x", ["v"]).labels(v='a\\n"b"\n').inc()
        self.assertEqual(body(registry), ['c{v="a\\\\n\\"b\\"\\n"} 1'])

    def test_help(self):
        registry = Registry()
        registry.counter("c", 'one\ntwo \\ "three"')
        self.assertEqual(registry.text().splitlines()[0], '# HELP c one\\ntwo \\\\ "three"')

    def test_counter_with_a_float(self):
        registry = Registry()
        counter = registry.counter("c", "x")
        counter.inc(0.5)
        counter.inc(0.5)
        self.assertEqual(body(registry), ["c 1"])
