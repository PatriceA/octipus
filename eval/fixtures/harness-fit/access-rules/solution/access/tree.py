def places(path):
    """The document and the folders above it, closest first, the root last."""
    parts = path.split("/")
    return ["/".join(parts[:n]) for n in range(len(parts), -1, -1)]
