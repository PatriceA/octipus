import unittest

from router import NotFound, Router


class RouterTest(unittest.TestCase):
    def test_parameters(self):
        router = Router()
        router.add("GET", "/users/<id>/posts", "posts")
        match = router.match("GET", "/users/7/posts")
        self.assertEqual((match.handler, match.params), ("posts", {"id": "7"}))
        with self.assertRaises(NotFound):
            router.match("GET", "/users/7")


if __name__ == "__main__":
    unittest.main()
