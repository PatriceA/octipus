class Groups:
    def __init__(self, members):
        self._members = members

    def of(self, user):
        """The names of all groups `user` is in."""
        found = []
        wanted = [user]
        while wanted:
            member = wanted.pop()
            for name, members in self._members.items():
                if member in members and name not in found:
                    found.append(name)
                    wanted.append(f"group:{name}")
        return found
