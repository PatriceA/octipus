import ast
import unittest

import calc
from calc import CalcError, evaluate


class ValueTest(unittest.TestCase):
    def check(self, cases, variables=None):
        for text, expected in cases:
            got = evaluate(text, variables)
            self.assertEqual((got, type(got)), (expected, type(expected)), text)

    def test_numbers(self):
        self.check([("12", 12), ("0.5", 0.5), (".5", 0.5), ("2e-3", 0.002), (" 7 ", 7)])

    def test_order_of_operators(self):
        self.check([
            ("2 + 3 * 4 - 5", 9), ("10 - 4 - 3", 3), ("7 % 4 * 2", 6), ("8 / 2 / 2", 2.0), ("6 / 3", 2.0),
            ("-7 % 3", 2), ("2^3^2", 512), ("-2^2", -4), ("2^-1", 0.5), ("(-2)^2", 4), ("2*-3", -6),
            ("--3", 3), ("-+-3", 3), ("2 - -3", 5), ("-2 * 3", -6), ("2^2*3", 12), ("2^-2^2", 0.0625),
        ])

    def test_comparisons(self):
        self.check([("1 < 2", 1), ("2 <= 1", 0), ("1 + 1 == 2", 1), ("1 != 1", 0), ("3 >= 3", 1), ("(1 < 2) + 1", 2), ("1>2", 0)])

    def test_choice(self):
        self.check([
            ("1 ? 2 : 3", 2), ("0 ? 2 : 3", 3), ("0 ? 1 : 0 ? 2 : 3", 3), ("1 < 2 ? 10 : 20", 10),
            ("1 ? 0 ? 1 : 2 : 3", 2), ("1 ? 5 : 1 / 0", 5), ("0 ? 1 / 0 : 5", 5), ("(1 ? 2 : 3) + 1", 3),
        ])

    def test_the_other_side_is_still_read(self):
        with self.assertRaises(CalcError):
            evaluate("1 ? 5 : (2")

    def test_functions_and_variables(self):
        self.check([
            ("min(3, 1, 2)", 1), ("max(4)", 4), ("abs(-3)", 3), ("sqrt(9)", 3.0), ("round(2.6)", 3),
            ("max(1, min(5, 3)) * 2", 6), ("min + 1", 8), ("x_1 * x_1", 2.25), ("abs (0 - 1)", 1),
        ], {"min": 7, "x_1": 1.5})


class MistakeTest(unittest.TestCase):
    def test_positions(self):
        cases = [
            ("", 0), ("1 +", 3), ("1 + ", 4), ("(1 + 2", 6), ("1 2", 2), ("1 + )", 4), ("2 * (3 + )", 9),
            ("a + 1", 0), ("1 + foo(2)", 4), ("1 $ 2", 2), ("1 < 2 < 3", 6), ("min()", 0), ("2 + abs(1, 2)", 4),
            ("1 ? 2", 5), ("1 / 0", 2), ("5 + 7 % 0", 6), ("1 + sqrt(-1)", 4), ("0 ^ -1", 2), ("1.2.3", 3), ("max(1,)", 6),
            ("1 = 2", 2), ("*", 0),
        ]
        for text, position in cases:
            with self.assertRaises(CalcError, msg=text) as caught:
                evaluate(text)
            self.assertEqual(caught.exception.position, position, text)

    def test_nothing_forbidden_is_used(self):
        with open(calc.__file__, encoding="utf-8") as file:
            tree = ast.parse(file.read())
        # A method may be called eval; so may a function or a variable of the
        # module, which then stands for itself and not for the builtin.
        methods = {id(part) for node in ast.walk(tree) if isinstance(node, ast.ClassDef) for part in node.body}
        own, read, modules = set(), set(), set()
        for node in ast.walk(tree):
            if isinstance(node, (ast.FunctionDef, ast.ClassDef)) and id(node) not in methods:
                own.add(node.name)
            elif isinstance(node, ast.arg):
                own.add(node.arg)
            elif isinstance(node, ast.Name):
                (read if isinstance(node.ctx, ast.Load) else own).add(node.id)
            elif isinstance(node, ast.Import):
                modules.update(alias.name for alias in node.names)
            elif isinstance(node, ast.ImportFrom):
                modules.add(node.module)
        self.assertEqual((read - own) & {"eval", "exec", "compile", "__import__"}, set())
        self.assertEqual(modules & {"ast", "builtins"}, set())
