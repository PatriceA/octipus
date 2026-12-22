from dataclasses import dataclass

ACTIONS = ["view", "comment", "edit", "admin"]


@dataclass
class Rule:
    who: str
    where: str
    action: str
    effect: str  # "allow" or "deny"

    def matches(self, who, places, action):
        if self.who not in who:
            return False
        if not any(place.startswith(self.where) for place in places):
            return False
        return ACTIONS.index(self.action) >= ACTIONS.index(action)
