# ignorerules

Decides which files a tool skips, from a list of patterns, one per line.

    rules = Rules(text)
    rules.ignored("build/out.o")     # a file
    rules.ignored("build", is_dir=True)

Paths are relative, separated by `/`.

1. Empty lines and lines starting with `#` are ignored. Spaces at the end of a
   line do not count.
2. `*` matches any characters except `/`, `?` one character except `/`,
   `[abc]` one of the listed characters (`[a-c]` a range, `[!a]` any other
   character but `/`). Everything else stands for itself.
3. A pattern without `/`, or with one only at its end, matches a name at any
   depth. Any other pattern is matched against the whole path from the top; a
   leading `/` only says that.
4. A `/` at the end makes the pattern match directories only.
5. `**/` at the start matches any number of directories, none included. `/**/`
   in the middle does the same between two parts. `/**` at the end matches
   everything below, but not the directory itself.
6. A pattern starting with `!` takes back an earlier match. The last pattern
   that matches a path decides.
7. Everything inside an ignored directory is ignored. A `!` pattern cannot
   bring back a file whose directory is ignored.
