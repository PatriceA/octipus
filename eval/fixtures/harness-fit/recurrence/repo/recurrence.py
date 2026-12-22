import calendar
from datetime import date, timedelta


def _add_months(day, months):
    month = day.month - 1 + months
    year = day.year + month // 12
    month = month % 12 + 1
    last = calendar.monthrange(year, month)[1]
    return date(year, month, min(day.day, last))


def _next(day, every, unit):
    if unit == "day":
        return day + timedelta(days=every)
    if unit == "week":
        return day + timedelta(weeks=every)
    if unit == "month":
        return _add_months(day, every)
    return _add_months(day, 12 * every)


def occurrences(start, every, unit, until=None, count=None):
    if until is None and count is None:
        raise ValueError("until or count is needed")
    out = []
    day = start
    while (until is None or day < until) and (count is None or len(out) <= count):
        out.append(day)
        day = _next(day, every, unit)
    return out
