import argparse

from . import storage
from .model import PRIORITIES


def _parser():
    parser = argparse.ArgumentParser(prog="todo")
    parser.add_argument("--file", default="todo.json")
    commands = parser.add_subparsers(dest="command", required=True)
    add = commands.add_parser("add")
    add.add_argument("text")
    add.add_argument("--priority", choices=PRIORITIES, default="normal")
    show = commands.add_parser("list")
    show.add_argument("--all", action="store_true")
    show.add_argument("--priority", choices=PRIORITIES)
    done = commands.add_parser("done")
    done.add_argument("number", type=int)
    prio = commands.add_parser("prio")
    prio.add_argument("number", type=int)
    prio.add_argument("priority", choices=PRIORITIES)
    return parser


def _line(item):
    line = f"{item.number} x {item.text}" if item.done else f"{item.number}  {item.text}"
    return line if item.priority == "normal" else f"{line} ({item.priority})"


def main(argv, out):
    args = _parser().parse_args(argv)
    try:
        todo = storage.load(args.file)
        if args.command == "add":
            item = todo.add(args.text, args.priority)
            print(f"added {item.number}", file=out)
        elif args.command == "done":
            todo.finish(args.number)
            print(f"done {args.number}", file=out)
        elif args.command == "prio":
            todo.find(args.number).priority = args.priority
            print(f"{args.number} is {args.priority}", file=out)
        else:
            for item in todo.shown(args.all, args.priority):
                print(_line(item), file=out)
            return 0
        storage.save(args.file, todo)
    except (LookupError, ValueError) as error:
        print(f"error: {error}", file=out)
        return 1
    return 0
