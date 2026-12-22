import os
import tempfile
import unittest

from layerconf import ConfigError, load


class LoadTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = os.path.join(folder.name, "app.conf")

    def write(self, text):
        with open(self.path, "w", encoding="utf-8") as file:
            file.write(text)

    def test_sections_and_origin(self):
        self.write("name = demo\n\n[server]\nport = 1\nport = 8080\n")
        settings = load(self.path)
        self.assertEqual((settings["name"], settings["server.port"]), ("demo", "8080"))
        self.assertEqual(settings.origin("server.port"), f"{self.path}:5")

    def test_mistakes_name_the_line(self):
        self.write("a = 1\nwhat\n")
        with self.assertRaisesRegex(ConfigError, "app.conf:2: "):
            load(self.path)


if __name__ == "__main__":
    unittest.main()
