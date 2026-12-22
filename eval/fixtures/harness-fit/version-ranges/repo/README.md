# versions

To be written: `versions.py` with three functions for version numbers and the ranges
a package asks for. Anything unreadable raises `ValueError`.

**Versions** are `major.minor.patch`, optionally followed by `-` and pre-release
parts and by `+` and build data: `1.4.0`, `2.0.0-rc.1`, `1.0.0+linux`. Numbers have
no leading zeros. Pre-release parts are separated by `.` and made of letters, digits
and `-`; none is empty, and one made of digits only has no leading zero either. The
same letters are allowed in build data, which never plays a role.

`compare(a, b)` gives -1, 0 or 1.

- The three numbers are compared one after the other as numbers.
- A version with a pre-release is lower than the same one without.
- Pre-releases are compared part by part: digits-only parts as numbers, others by
  their characters, and a digits-only part is lower than any other. If all parts so
  far are equal, the shorter list is lower: `1.0.0-a < 1.0.0-a.1 < 1.0.0-a.b < 1.0.0-b`.

`matches(version, range)` gives `True` or `False`.

| Range | Meaning |
|---|---|
| `1.2.3` or `=1.2.3` | this version (build data aside) |
| `>1.2.3`, `>=1.2.3`, `<1.2.3`, `<=1.2.3` | as compared |
| `^1.2.3` | at least 1.2.3, and no change of the leftmost number that is not zero: below 2.0.0. `^0.2.3` is below 0.3.0, `^0.0.3` below 0.0.4 |
| `~1.2.3` | at least 1.2.3 and below 1.3.0 |
| `1.2.x`, `1.x`, `*`, also `1.2` and `1` | any version that starts like this |
| `^1.2`, `~1` | missing numbers count as 0 for the lower end. `~1` stays below 2.0.0, `^0.0` below 0.1.0 and `^0` below 1.0.0 |
| `>=1.2.0 <2.0.0` | conditions separated by spaces: all must hold |
| `^1.0.0 \|\| ^3.0.0` | alternatives: one must hold. `\|\|` binds weaker than a space |

`<`, `>`, `<=`, `>=` and `=` need a full version. There may be spaces around `||`, but
none between an operator and its version. An empty range, or an empty alternative, is
unreadable.

A version with a pre-release only matches an alternative that itself names a version
with a pre-release and the same three numbers: `2.0.0-rc.1` does not match `>=1.0.0`
or `^2.0.0`, but `2.0.0-rc.2` matches `^2.0.0-rc.1`, and `2.1.0-rc.1` does not. An upper
end made from `^`, `~` or a partial version never lets a pre-release of it in:
`2.0.0-rc.1` does not match `^1.0.0-beta`.

`best(versions, range)` gives the highest of `versions` that matches, as it was
written, or `None`. Of equal ones the first is taken.
