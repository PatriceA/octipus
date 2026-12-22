import unittest

import router as package
from router import NotFound, Router


class SpecTest(unittest.TestCase):
    def setUp(self):
        self.router = Router()

    def add(self, *paths, method="GET"):
        for path in paths:
            self.router.add(method, path, path)

    def got(self, path, method="GET"):
        match = self.router.match(method, path)
        return match.handler, match.params

    def test_int_parameters(self):
        self.add("/users/<int:id>")
        self.assertEqual(self.got("/users/42"), ("/users/<int:id>", {"id": 42}))
        self.assertEqual(self.got("/users/007")[1], {"id": 7})
        for path in ("/users/x", "/users/-1", "/users/4.2", "/users/٤"):
            with self.assertRaises(NotFound):
                self.router.match("GET", path)

    def test_path_parameters(self):
        self.add("/files/<path:rest>")
        self.assertEqual(self.got("/files/a/b/c.txt")[1], {"rest": "a/b/c.txt"})
        self.assertEqual(self.got("/files/a")[1], {"rest": "a"})
        with self.assertRaises(NotFound):
            self.router.match("GET", "/files")

    def test_an_unknown_kind_is_refused(self):
        for path in ("/x/<float:y>", "/x/<path:y>/z", "/x/<id>/<id>"):
            with self.assertRaises(ValueError):
                self.add(path)

    def test_the_most_exact_route_wins_in_any_order(self):
        paths = ["/a/<path:p>", "/a/<x>", "/a/<int:n>", "/a/new"]
        expected = [("/a/new", "/a/new"), ("/a/5", "/a/<int:n>"), ("/a/other", "/a/<x>"), ("/a/b/c", "/a/<path:p>")]
        for order in (paths, paths[::-1]):
            self.router = Router()
            self.add(*order)
            for path, handler in expected:
                self.assertEqual(self.got(path)[0], handler, order)

    def test_the_first_part_that_differs_decides(self):
        self.add("/<a>/list", "/shop/<b>")
        self.assertEqual(self.got("/shop/list"), ("/shop/<b>", {"b": "list"}))

    def test_a_route_that_does_not_fit_is_no_obstacle(self):
        self.add("/a/new/x", "/a/<y>/z")
        self.assertEqual(self.got("/a/new/z"), ("/a/<y>/z", {"y": "new"}))

    def test_method_not_allowed(self):
        self.add("/a/<x>")
        self.add("/a/<x>", method="DELETE")
        self.add("/a/b", method="POST")
        with self.assertRaises(package.MethodNotAllowed) as caught:
            self.router.match("PUT", "/a/b")
        self.assertEqual(caught.exception.allowed, ["DELETE", "GET", "POST"])
        with self.assertRaises(NotFound):
            self.router.match("PUT", "/c")
        self.assertFalse(issubclass(package.MethodNotAllowed, NotFound))

    def test_the_method_picks_a_less_exact_route(self):
        self.add("/a/b", method="POST")
        self.add("/a/<x>")
        self.assertEqual(self.got("/a/b"), ("/a/<x>", {"x": "b"}))

    def test_slashes(self):
        self.add("/a", "/")
        self.assertEqual(self.got("/")[0], "/")
        for path in ("/a/", "//a", "/a//"):
            with self.assertRaises(NotFound):
                self.router.match("GET", path)

    def test_empty_parts_are_no_values(self):
        self.add("/a/<x>/b", "/f/<path:p>")
        for path in ("/a//b", "/f/"):
            with self.assertRaises(NotFound):
                self.router.match("GET", path)

    def test_escapes(self):
        self.add("/tag/<name>", "/tag/a b")
        self.assertEqual(self.got("/tag/x%2Fy%20z")[1], {"name": "x/y z"})
        self.assertEqual(self.got("/tag/a%20b")[0], "/tag/a b")

    def test_url_for(self):
        self.router.add("GET", "/u/<int:id>/<what>", 1, name="user")
        self.router.add("GET", "/f/<path:p>", 2, name="file")
        self.assertEqual(self.router.url_for("user", id=7, what="a b/ü"), "/u/7/a%20b%2F%C3%BC")
        self.assertEqual(self.router.url_for("file", p="x/y z"), "/f/x/y%20z")
        with self.assertRaises(KeyError):
            self.router.url_for("nope")
        for params in ({"id": 7}, {"id": 7, "what": "x", "more": 1}, {"id": "x", "what": "y"}, {"id": 7, "what": ""}):
            with self.assertRaises(ValueError):
                self.router.url_for("user", **params)

    def test_a_name_is_used_once(self):
        self.router.add("GET", "/a", 1, name="n")
        with self.assertRaises(ValueError):
            self.router.add("GET", "/b", 1, name="n")
