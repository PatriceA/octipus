# contacts import

`contacts.load(text)` turns an exported table into a list of contacts.

## The table format (`contacts/reader.py`)

`read_rows(text, delimiter=",")` returns a list of rows, each a list of strings.

- A field may be wrapped in double quotes. Inside quotes the delimiter, line
  breaks and doubled quotes (`""` means one `"`) are part of the value.
- Spaces around an unquoted value are kept.
- Lines end in `\n` or `\r\n`. A line break inside quotes is kept as it is.
- Empty lines are skipped. A line holding only `""` is a row with one empty
  field.
- The last line may lack its line break.
- A quoted field that never ends raises `ValueError` whose message contains
  `line N`, N being the line (from 1) on which that field started.

## Contacts (`contacts/__init__.py`)

- The first row is the header. Names are matched without regard to case or
  surrounding spaces; `E-Mail` and `Mail` are other names for `email`.
- A contact is a dict with `name`, `email` and `tags`. Columns the header has
  beyond these are ignored; a missing column gives `""` (or `[]` for tags).
- Values are stripped. `tags` is split at `;`, stripped, empty ones dropped.
- A row shorter than the header is filled up with empty values.
- Rows without a name and without an email are skipped.
- Two rows with the same email (ignoring case) are one contact: the first
  non-empty name wins, and the tags are joined in order without duplicates.
  Contacts without an email are never merged.
