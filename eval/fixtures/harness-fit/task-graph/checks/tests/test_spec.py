import unittest

from taskgraph import CycleError, Graph, UnknownTask


def graph(needs, run=None):
    g = Graph()
    for name, wants in needs.items():
        g.add(name, needs=wants.split(), run=run and run(name))
    return g


class SpecTest(unittest.TestCase):
    def test_diamond_and_declared_order(self):
        g = graph({"app": "web api", "web": "lib zlib", "api": "lib db", "lib": "", "zlib": "", "db": ""})
        self.assertEqual(g.order(["app"]), ["lib", "zlib", "web", "db", "api", "app"])

    def test_a_need_of_an_earlier_task(self):
        # a is needed by top, b and c; c has to come before b.
        g = graph({"top": "a b", "a": "", "b": "a c", "c": "a"})
        self.assertEqual(g.order(["top"]), ["a", "c", "b", "top"])

    def test_many_needs_keep_their_order(self):
        names = [f"t{i}" for i in range(30)]
        g = graph({"all": " ".join(names), **{n: "" for n in names}})
        self.assertEqual(g.order(["all"]), names + ["all"])

    def test_targets_in_the_order_given_and_nothing_else(self):
        g = graph({"a": "", "b": "x", "c": "x", "x": "", "other": ""})
        self.assertEqual(g.order(["c", "a", "b", "c"]), ["x", "c", "a", "b"])

    def test_unknown_tasks_name_who_needs_them(self):
        g = graph({"a": "b", "b": "ghost"})
        with self.assertRaises(UnknownTask) as caught:
            g.order(["a"])
        self.assertIn("ghost", str(caught.exception))
        self.assertRegex(str(caught.exception), r"\bb\b")
        with self.assertRaisesRegex(UnknownTask, "target"):
            g.order(["nope"])

    def test_the_cycle_only(self):
        g = graph({"start": "mid", "mid": "a", "a": "b", "b": "c", "c": "a"})
        with self.assertRaises(CycleError) as caught:
            g.order(["start"])
        self.assertEqual(caught.exception.path, ["a", "b", "c", "a"])
        with self.assertRaises(CycleError) as caught:
            graph({"me": "me"}).order(["me"])
        self.assertEqual(caught.exception.path, ["me", "me"])

    def test_an_unwanted_cycle_does_not_matter(self):
        self.assertEqual(graph({"a": "", "x": "y", "y": "x"}).order(["a"]), ["a"])

    def test_failures_skip_what_builds_on_them(self):
        ran = []

        def run(name):
            def body():
                ran.append(name)
                if name == "bad":
                    raise RuntimeError("no")
            return body

        g = graph({"end": "mid free", "mid": "bad", "bad": "", "free": ""}, run)
        self.assertEqual(g.execute(["end"]), {"bad": "failed", "mid": "skipped", "free": "ok", "end": "skipped"})
        self.assertEqual(ran, ["bad", "free"])

    def test_a_task_without_run(self):
        def fail():
            raise RuntimeError
        g = Graph()
        g.add("group", needs=["a"])
        g.add("a", run=lambda: None)
        g.add("other", needs=["b"])
        g.add("b", run=fail)
        self.assertEqual(g.execute(["group", "other"]), {"a": "ok", "group": "ok", "b": "failed", "other": "skipped"})
