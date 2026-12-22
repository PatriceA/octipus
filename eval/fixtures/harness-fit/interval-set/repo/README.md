# intervalset

To be written: `intervalset.py` with the class `IntervalSet`, a set of whole
numbers kept as half-open ranges: `(3, 7)` holds 3, 4, 5 and 6.

- `IntervalSet(ranges=())`: a set from `(start, end)` pairs, in any order,
  overlapping or not.
- `add(start, end)` and `remove(start, end)` change the set. `start == end` does
  nothing; `start > end` raises `ValueError`.
- `ranges()`: the smallest list of `(start, end)` tuples, in rising order. Ranges
  that overlap or touch are one: adding `(1, 3)` and `(3, 5)` gives `[(1, 5)]`.
- `n in s`, `len(s)` (how many numbers), `bool(s)`, `s == other` (same numbers),
  `iter(s)` (the numbers, rising).
- `a | b`, `a & b`, `a - b`: new sets; `a` and `b` stay as they are.
- `gaps(start, end)`: the ranges within `(start, end)` that are not in the set, as
  a list like `ranges()`.
- `first_free(size, start=0)`: the smallest `n >= start` so that `n` up to but not
  including `n + size` are all missing from the set. `size` below 1 raises
  `ValueError`.

Ranges can be huge (`(0, 10**12)`), so never store or walk single numbers except in
`iter`. `n in s` has to be fast with many ranges: a binary search, not a scan.
