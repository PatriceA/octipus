# texttable

To be written: `texttable.py` with `format_table(rows, columns, max_width=None)`,
which returns a table as text.

    format_table(
        [{"name": "bolt", "price": 1.5}, {"name": "washer", "price": 12}],
        [("name", "Name"), ("price", "Price")],
    )

returns

    Name    Price
    ------  -----
    bolt      1.5
    washer     12

- `columns` are `(key, title)` pairs and fix the order. Other keys in a row are
  ignored; a missing key and `None` give an empty cell. Other values are shown as
  `str(value)`.
- Columns are as wide as their widest cell or title and separated by two spaces. The
  second line has as many `-` as the column is wide.
- A column whose filled cells are all numbers (`int` or `float`, but not `bool`) is
  aligned right, its title too. All others are aligned left. A column without any
  filled cell is aligned left.
- No line has spaces at its end. The text has no line break at its end.
- `max_width` limits the width of every column. A longer text, titles included, is
  wrapped at spaces into several lines within its cell; a word longer than the limit
  is cut into pieces of that width. A new word starts on a new line when it does not
  fit behind the last one, a space between them counted. The row is as high as its
  highest cell; the others are filled with empty lines below.
- Line breaks in a value start a new line in the cell, with or without `max_width`.
- Without rows only the title and the `-` lines are returned.
