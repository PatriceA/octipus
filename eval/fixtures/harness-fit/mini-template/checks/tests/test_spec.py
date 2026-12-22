import unittest

from minitemplate import TemplateError, render


class ElseTest(unittest.TestCase):
    def test_if_else(self):
        text = "{% if a %}yes{% else %}no{% endif %}"
        self.assertEqual([render(text, {"a": 1}), render(text, {"a": 0}), render(text, {})], ["yes", "no", "no"])

    def test_elif(self):
        text = "{% if a %}A{% elif b %}B{% elif c %}C{% else %}D{% endif %}"
        cases = [({"a": 1, "b": 1}, "A"), ({"b": 1, "c": 1}, "B"), ({"c": 1}, "C"), ({}, "D")]
        for values, expected in cases:
            self.assertEqual(render(text, values), expected)

    def test_nested_branches(self):
        text = "{% if a %}{% if b %}1{% else %}2{% endif %}{% else %}{% if b %}3{% else %}4{% endif %}{% endif %}"
        got = [render(text, {"a": a, "b": b}) for a in (1, 0) for b in (1, 0)]
        self.assertEqual(got, ["1", "2", "3", "4"])

    def test_for_else(self):
        text = "{% for x in xs %}{{ x }},{% else %}none{% endfor %}"
        self.assertEqual([render(text, {"xs": [1, 2]}), render(text, {"xs": []}), render(text, {})], ["1,2,", "none", "none"])

    def test_misplaced_branches(self):
        for text in [
            "\n{% else %}",
            "{% if a %}{% else %}\n{% elif b %}{% endif %}",
            "{% if a %}{% else %}\n{% else %}{% endif %}",
            "{% for x in y %}\n{% elif a %}{% endfor %}",
        ]:
            with self.assertRaisesRegex(TemplateError, "^line 2:"):
                render(text, {"a": 1})


class FilterTest(unittest.TestCase):
    def test_single_filters(self):
        values = {"s": "ada l", "n": 3.14159, "l": [3, 1, 2], "e": "", "z": 0}
        cases = [
            ("{{ s|upper }}", "ADA L"), ("{{ s|lower }}", "ada l"), ("{{ l|length }}", "3"),
            ("{{ l|join(\"-\") }}", "3-1-2"), ("{{ n|round(2) }}", "3.14"),
            ("{{ s|default(\"x\") }}", "ada l"), ("{{ e|default(\"x\") }}", "x"),
            ("{{ gone|default(\"x\") }}", "x"), ("{{ z|default(\"x\") }}", "0"),
        ]
        for text, expected in cases:
            self.assertEqual(render(text, values), expected, text)

    def test_chains_and_spaces(self):
        self.assertEqual(render("{{ gone | default( \"a b\" ) | upper }}", {}), "A B")
        self.assertEqual(render("{{ l|join(\", \")|upper }}", {"l": ["a", "b"]}), "A, B")

    def test_pipes_and_brackets_inside_a_string(self):
        self.assertEqual(render("{{ l|join(\" | \") }}", {"l": [1, 2]}), "1 | 2")
        self.assertEqual(render("{{ l|join(\")(\") }}", {"l": [1, 2]}), "1)(2")

    def test_the_result_is_escaped(self):
        self.assertEqual(render("{{ gone|default(\"<b>\") }}", {}), "&lt;b&gt;")
        self.assertEqual(render("{{ l|join(\"&\") }}", {"l": ["<", ">"]}), "&lt;&amp;&gt;")

    def test_missing_values(self):
        for name in ("upper", "lower", "join(\"-\")", "round(1)"):
            self.assertEqual(render("[{{ gone|" + name + " }}]", {}), "[]", name)
        self.assertEqual(render("{{ gone|length }}", {}), "0")

    def test_filters_in_tags(self):
        self.assertEqual(render("{% if l|length %}some{% else %}none{% endif %}", {"l": []}), "none")
        self.assertEqual(render("{% for c in s|upper %}{{ c }}.{% endfor %}", {"s": "ab"}), "A.B.")

    def test_mistakes(self):
        for text in ["\n{{ a|shout }}", "\n{{ a| }}", "\n{{ a|join }}", "\n{{ a|upper(1) }}", "\n{{ a|join(\"x }}"]:
            with self.assertRaisesRegex(TemplateError, "^line 2:"):
                render(text, {"a": "b"})

    def test_a_mistake_in_a_branch_that_is_not_rendered(self):
        with self.assertRaises(TemplateError):
            render("{% if gone %}{{ a|shout }}{% endif %}", {})


class OldTest(unittest.TestCase):
    def test_plain_templates_still_work(self):
        text = "{% for x in xs %}{% if x %}{{ x }}{% endif %}{% endfor %}{{ x }}"
        self.assertEqual(render(text, {"xs": [1, 0, 2], "x": "o"}), "12o")
        with self.assertRaisesRegex(TemplateError, "line 1"):
            render("{% endif %}", {})
