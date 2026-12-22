# recurrence

`occurrences(start, every, unit, until=None, count=None)` lists the dates of a
repeating event, as `datetime.date`.

- `unit` is `"day"`, `"week"`, `"month"` or `"year"`; `every` is how many units
  lie between two occurrences.
- The first occurrence is `start` itself.
- In a month without the start's day, the event falls on the month's last day.
  It returns to its own day afterwards: monthly from 31 January gives 31
  January, 28 February, 31 March, 30 April.
- Yearly from 29 February works the same way: 28 February in other years.
- `until` is the last day an occurrence may fall on, that day included.
- `count` is the largest number of occurrences. At least one of `until` and
  `count` is needed, else `ValueError`; with both, the first limit reached ends
  the list.
- `every` below 1 or an unknown unit raises `ValueError`.
