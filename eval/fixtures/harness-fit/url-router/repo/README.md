# router

Maps a method and a path to a handler.

    router = Router()
    router.add("GET", "/users/<id>", show_user, name="user")
    match = router.match("GET", "/users/7")
    match.handler, match.params      # show_user, {"id": "7"}

`match` raises `NotFound` when no route fits. The query string is not part of the
path.

## Version 2, to be built

**Parameters.** `<name>` takes one part of the path, `<int:name>` one part made of
the digits 0-9 and gives an `int`, `<path:name>` one or more parts and is only
allowed at the end. An empty part never fits a parameter. Any other kind, a
`path` that is not last, or the same name twice raises `ValueError` in `add`.

**Which route wins.** The order of the `add` calls does not matter. The routes that
fit are compared part by part from the left; at the first difference a fixed text
beats `int`, `int` beats a plain parameter, and that beats `path`. Only routes for
the asked method compete.

**Wrong method.** When routes fit the path, but none for the method, `match` raises
`MethodNotAllowed` (exported by the package, not a kind of `NotFound`) with
`allowed`, the sorted list of the methods that would fit.

**Slashes** count: `/a/`, `//a` and `/a` are three different paths.

**Escapes.** The path arrives percent-encoded. It is split first and each part is
decoded after that, so `%2F` is part of a value. Fixed texts in a route are
written decoded.

**Back to a URL.** `url_for(name, **params)` builds the percent-encoded path of a
named route; in a `path` parameter the slashes stay. An unknown name raises
`KeyError`; missing, extra or unfitting parameters (such as `id="x"` for an `int`,
or an empty text) raise `ValueError`. Using a name twice raises `ValueError` in
`add`.
