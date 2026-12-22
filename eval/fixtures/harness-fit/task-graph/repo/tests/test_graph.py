import unittest

from taskgraph import Graph


class GraphTest(unittest.TestCase):
    def test_needs_come_first(self):
        graph = Graph()
        graph.add("deploy", needs=["test"])
        graph.add("test", needs=["build"])
        graph.add("build")
        self.assertEqual(graph.order(["deploy"]), ["build", "test", "deploy"])

    def test_runs_the_tasks(self):
        ran = []
        graph = Graph()
        graph.add("b", needs=["a"], run=lambda: ran.append("b"))
        graph.add("a", run=lambda: ran.append("a"))
        self.assertEqual(graph.execute(["b"]), {"a": "ok", "b": "ok"})
        self.assertEqual(ran, ["a", "b"])


if __name__ == "__main__":
    unittest.main()
