import os
import tempfile
import unittest

from layerconf import ConfigError, load


class SpecTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(folder.name)

    def write(self, files):
        for name, text in files.items():
            os.makedirs(os.path.dirname(name) or ".", exist_ok=True)
            with open(name, "w", encoding="utf-8") as file:
                file.write(text)

    def fails(self, start):
        with self.assertRaises(ConfigError) as caught:
            load("app.conf")
        self.assertTrue(str(caught.exception).startswith(start), str(caught.exception))

    def test_include_reads_at_that_point(self):
        self.write({"app.conf": "a = 1\nb = 1\ninclude more.conf\nb = 3\n", "more.conf": "a = 2\nb = 2\nc = 2\n"})
        settings = load("app.conf")
        self.assertEqual([settings[k] for k in "abc"], ["2", "3", "2"])
        self.assertEqual([settings.origin(k) for k in "abc"], ["more.conf:1", "app.conf:4", "more.conf:3"])

    def test_sections_stay_apart(self):
        self.write({"app.conf": "[one]\ninclude more.conf\nx = 1\n", "more.conf": "x = 2\n[two]\nx = 3\n"})
        settings = load("app.conf")
        self.assertEqual({k: settings[k] for k in settings.keys()}, {"one.x": "1", "x": "2", "two.x": "3"})

    def test_names_are_relative_to_the_including_file(self):
        self.write({
            "app.conf": "include conf/a.conf\n",
            "conf/a.conf": "include deep/b.conf\ninclude ../c.conf\n",
            "conf/deep/b.conf": "b = 1\n",
            "c.conf": "c = 1\n",
        })
        settings = load("app.conf")
        self.assertEqual(settings.origin("b"), os.path.join("conf", "deep", "b.conf") + ":1")
        self.assertEqual(settings.origin("c"), "c.conf:1")

    def test_missing_files(self):
        self.write({"app.conf": "a = 1\ninclude? gone.conf\nb = 2\n"})
        self.assertEqual(load("app.conf")["b"], "2")
        self.write({"app.conf": "a = 1\ninclude gone.conf\n"})
        self.fails("app.conf:2: ")

    def test_circles_of_files(self):
        self.write({"app.conf": "x = 1\ninclude app.conf\n"})
        self.fails("app.conf:2: ")
        self.write({"app.conf": "include d/a.conf\n", "d/a.conf": "\n\ninclude? ../app.conf\n"})
        self.fails(os.path.join("d", "a.conf") + ":3: ")

    def test_the_same_file_twice(self):
        self.write({"app.conf": "include a.conf\ninclude b.conf\ninclude a.conf\n", "a.conf": "x = a\n", "b.conf": "x = b\ninclude a.conf\n"})
        self.assertEqual(load("app.conf")["x"], "a")

    def test_mistakes_in_an_included_file(self):
        self.write({"app.conf": "include a.conf\n", "a.conf": "\nnonsense\n"})
        self.fails("a.conf:2: ")

    def test_references(self):
        self.write({
            "app.conf": "url = http://${server.host}:${server.port}/\ninclude s.conf\nplain = $${x} $5\ntwice = ${url}${url}\n",
            "s.conf": "[server]\nhost = localhost\nport = 80${digit}\ninclude d.conf\n",
            "d.conf": "digit = 9\n",
        })
        settings = load("app.conf")
        self.assertEqual(settings["url"], "http://localhost:809/")
        self.assertEqual(settings["twice"], "http://localhost:809/" * 2)
        self.assertEqual(settings["plain"], "${x} $5")
        self.assertEqual(settings.origin("url"), "app.conf:1")

    def test_a_reference_sees_the_final_value(self):
        self.write({"app.conf": "a = 1\nb = <${a}>\na = 2\n"})
        self.assertEqual(load("app.conf")["b"], "<2>")

    def test_bad_references(self):
        self.write({"app.conf": "ok = 1\nb = ${nope}\n"})
        self.fails("app.conf:2: ")
        self.write({"app.conf": "a = ${a}\n"})
        self.fails("app.conf:1: ")
        self.write({"app.conf": "a = ${b}\nb = ${c}\nc = ${a}\n"})
        self.fails("app.conf:")
        self.write({"app.conf": "a = ${nope}\na = fine\n"})
        self.assertEqual(load("app.conf")["a"], "fine")
