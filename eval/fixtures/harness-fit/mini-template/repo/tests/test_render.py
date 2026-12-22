import unittest

from minitemplate import TemplateError, render


class RenderTest(unittest.TestCase):
    def test_values(self):
        self.assertEqual(render("{{ a.b.1 }}/{{ gone.x }}", {"a": {"b": [1, "<2>"]}}), "&lt;2&gt;/")

    def test_blocks(self):
        text = "{% for x in xs %}{% if x.ok %}[{{ x.n }}]{% endif %}{% endfor %}"
        self.assertEqual(render(text, {"xs": [{"ok": 1, "n": 1}, {"ok": 0, "n": 2}, {"ok": 1, "n": 3}]}), "[1][3]")

    def test_errors_name_the_line(self):
        with self.assertRaisesRegex(TemplateError, "line 2: if is never closed"):
            render("a\n{% if x %}b", {})


if __name__ == "__main__":
    unittest.main()
