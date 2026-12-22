from dataclasses import dataclass, field


@dataclass
class Item:
    number: int
    text: str
    done: bool = False


@dataclass
class TodoList:
    items: list = field(default_factory=list)
    next: int = 1

    def add(self, text):
        item = Item(self.next, text)
        self.items.append(item)
        self.next += 1
        return item

    def finish(self, number):
        for item in self.items:
            if item.number == number:
                item.done = True
                return item
        raise LookupError(f"no item {number}")

    def shown(self, finished=False):
        return [item for item in self.items if finished or not item.done]
