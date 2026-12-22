class Pattern:
    """A path such as `/users/<id>/posts`."""

    def __init__(self, path):
        self.path = path
        self.parts = path.strip("/").split("/")

    def match(self, path):
        """The parameters as a dict, or None when `path` does not fit."""
        given = path.strip("/").split("/")
        if len(given) != len(self.parts):
            return None
        params = {}
        for part, value in zip(self.parts, given):
            if part.startswith("<"):
                params[part[1:-1]] = value
            elif part != value:
                return None
        return params
