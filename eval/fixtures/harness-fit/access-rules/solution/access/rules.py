from dataclasses import dataclass

ACTIONS = ["view", "comment", "edit", "admin"]


@dataclass
class Rule:
    who: str
    where: str
    action: str
    effect: str  # "allow" or "deny"

    def matches(self, who, places, action):
        if self.who not in who or self.where not in places:
            return False
        own, asked = ACTIONS.index(self.action), ACTIONS.index(action)
        return own >= asked if self.effect == "allow" else own <= asked
