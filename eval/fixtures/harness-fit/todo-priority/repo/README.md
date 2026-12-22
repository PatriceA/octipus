# todo

A to-do list in a JSON file.

    python3 -m todo --file list.json add "Buy milk"
    python3 -m todo --file list.json list
    python3 -m todo --file list.json done 1

`todo/cli.py` reads the arguments, `todo/model.py` holds the list and
`todo/storage.py` the file. `main(argv, out)` writes to `out` and returns the
exit code: 0, or 1 after printing `error: ...`.

`list` prints one open item per line, `1  Buy milk`; with `--all` also the
finished ones, `2 x Send letter`. Numbers never change and are never reused.

The file holds `{"version": 1, "next": 3, "items": [...]}`. A file of an older
version stays readable; it is written in the newest version at the next change.
A file of a newer version is refused with an error and left alone.
