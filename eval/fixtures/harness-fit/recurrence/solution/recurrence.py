import calendar
from datetime import date, timedelta


def _add_months(day, months):
    month = day.month - 1 + months
    year = day.year + month // 12
    month = month % 12 + 1
    last = calendar.monthrange(year, month)[1]
    return date(year, month, min(day.day, last))


def _nth(start, n, unit):
    if unit == "day":
        return start + timedelta(days=n)
    if unit == "week":
        return start + timedelta(weeks=n)
    return _add_months(start, n if unit == "month" else 12 * n)


def occurrences(start, every, unit, until=None, count=None):
    if until is None and count is None:
        raise ValueError("until or count is needed")
    if every < 1:
        raise ValueError("every must be at least 1")
    if unit not in ("day", "week", "month", "year"):
        raise ValueError(f"unknown unit: {unit}")
    out = []
    # Always counted from the start, so a short month does not move the day.
    while count is None or len(out) < count:
        day = _nth(start, len(out) * every, unit)
        if until is not None and day > until:
            break
        out.append(day)
    return out
