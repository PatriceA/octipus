# layerconf

Reads settings files.

    settings = load("app.conf")
    settings["server.port"]          # "8080"
    settings.origin("server.port")   # "app.conf:4"

The format, line by line:

- `# ...` and empty lines are skipped.
- `[server]` opens a section; the keys below it are named `server.<key>`.
- `key = value`: spaces around both are dropped. A later value replaces an
  earlier one.
- Anything else raises `ConfigError`, whose text starts with `file:line: `.

`origin` gives the file, as it was named, and the line a value comes from.

## Planned

1. `include other.conf` on a line of its own reads another file at that point. The
   name is relative to the folder of the file that holds the line. Its keys
   are read as if the file stood on its own: it starts without a section, and the
   including file's section goes on after it. Later lines win over earlier ones
   across files.
2. `include? other.conf` does nothing when the file does not exist; `include`
   raises `ConfigError` at its line then.
3. A file that includes itself, directly or through others, raises `ConfigError`
   at the line that closes the circle. Including the same file twice in a row is
   allowed.
4. `origin` names an included file by the folder of the including one joined with
   the name as written (`os.path.join`), normalised with `os.path.normpath`.
5. `${server.host}` in a value stands for that setting's final value, whatever
   the order in the files; `$${` stands for a plain `${`. References may be
   chained. An unknown name or a circle of references raises `ConfigError` at the
   line of the value that holds the reference, when the file is loaded. A value
   that a later line replaces is gone, whatever it refers to.
