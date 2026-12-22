# kvshell

A key-value store that is driven by text commands.

    shell = Shell()
    shell.run("SET color blue")   # -> "OK"
    shell.run("GET color")        # -> "blue"

`run(line)` returns the answer as a string.

| Command | Answer |
|---|---|
| `SET key value` | `OK`. The value is the rest of the line, spaces included |
| `GET key` | the value, or `(nil)` |
| `DEL key` | `1` when the key existed, else `0` |
| `COUNT value` | how many keys hold exactly this value |
| `KEYS` | all keys in alphabetical order, separated by a space; `(empty)` for none |

Not built yet:

| Command | Answer |
|---|---|
| `BEGIN` | `OK`. Opens a transaction, inside another one too |
| `COMMIT` | `OK`. Closes the innermost transaction. Its changes become part of the one around it; without one they are final |
| `ROLLBACK` | `OK`. Closes the innermost transaction and undoes everything done since its `BEGIN`, what inner transactions committed included |
| `DEPTH` | the number of open transactions |
| `CHANGES` | the keys whose value now differs from before the outermost open `BEGIN` (created, deleted or changed), listed as in `KEYS` |

`COMMIT` and `ROLLBACK` without an open transaction answer `ERR no transaction`.
Other commands see the changes of the open transactions at once. The cost of a
transaction depends on what it changes, not on the size of the store.

Command names are read in any case. A command with missing or extra words answers
`ERR usage: ...`, an unknown one `ERR unknown command`.

`store.py` holds the data, `shell.py` reads the commands. `COUNT` is asked often:
it must not look at every key.
