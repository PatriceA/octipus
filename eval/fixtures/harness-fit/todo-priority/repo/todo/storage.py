import json
import os
from dataclasses import asdict

from .model import Item, TodoList

VERSION = 1


def load(path):
    if not os.path.exists(path):
        return TodoList()
    with open(path, encoding="utf-8") as file:
        data = json.load(file)
    if data["version"] > VERSION:
        raise ValueError(f"{path} was written by a newer version")
    return TodoList([Item(**item) for item in data["items"]], data["next"])


def save(path, todo):
    data = {"version": VERSION, "next": todo.next, "items": [asdict(item) for item in todo.items]}
    with open(path, "w", encoding="utf-8") as file:
        json.dump(data, file, indent=2, ensure_ascii=False)
