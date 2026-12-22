from dataclasses import dataclass, field


PRIORITIES = ["high", "normal", "low"]


@dataclass
class Item:
    number: int
    text: str
    done: bool = False
    priority: str = "normal"


@dataclass
class TodoList:
    items: list = field(default_factory=list)
    next: int = 1

    def add(self, text, priority="normal"):
        item = Item(self.next, text, priority=priority)
        self.items.append(item)
        self.next += 1
        return item

    def find(self, number):
        for item in self.items:
            if item.number == number:
                return item
        raise LookupError(f"no item {number}")

    def finish(self, number):
        self.find(number).done = True

    def shown(self, finished=False, priority=None):
        items = [i for i in self.items if (finished or not i.done) and priority in (None, i.priority)]
        return sorted(items, key=lambda i: (i.done, PRIORITIES.index(i.priority), i.number))
