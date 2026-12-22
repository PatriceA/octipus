from bisect import bisect_left, bisect_right


class IntervalSet:
    def __init__(self, ranges=()):
        # Sorted, disjoint and not touching.
        self._starts = []
        self._ends = []
        for start, end in sorted(self._checked(*r) for r in ranges):
            if start == end:
                continue
            if self._ends and start <= self._ends[-1]:
                self._ends[-1] = max(self._ends[-1], end)
            else:
                self._starts.append(start)
                self._ends.append(end)

    @staticmethod
    def _checked(start, end):
        if start > end:
            raise ValueError(f"({start}, {end}) runs backwards")
        return start, end

    def add(self, start, end):
        self._checked(start, end)
        if start == end:
            return
        low = bisect_left(self._ends, start)
        high = bisect_right(self._starts, end)
        if low < high:
            start, end = min(start, self._starts[low]), max(end, self._ends[high - 1])
        self._starts[low:high] = [start]
        self._ends[low:high] = [end]

    def remove(self, start, end):
        self._checked(start, end)
        if start == end:
            return
        low = bisect_right(self._ends, start)
        high = bisect_left(self._starts, end)
        if low >= high:
            return
        rest = [(self._starts[low], start), (end, self._ends[high - 1])]
        rest = [r for r in rest if r[0] < r[1]]
        self._starts[low:high] = [r[0] for r in rest]
        self._ends[low:high] = [r[1] for r in rest]

    def ranges(self):
        return list(zip(self._starts, self._ends))

    def __contains__(self, n):
        at = bisect_right(self._starts, n) - 1
        return at >= 0 and n < self._ends[at]

    def __len__(self):
        return sum(self._ends) - sum(self._starts)

    def __bool__(self):
        return bool(self._starts)

    def __eq__(self, other):
        return isinstance(other, IntervalSet) and self.ranges() == other.ranges()

    __hash__ = None

    def __iter__(self):
        for start, end in self.ranges():
            yield from range(start, end)

    def __or__(self, other):
        return IntervalSet(self.ranges() + other.ranges())

    def __sub__(self, other):
        out = IntervalSet(self.ranges())
        for start, end in other.ranges():
            out.remove(start, end)
        return out

    def __and__(self, other):
        return self - (self - other)

    def gaps(self, start, end):
        return (IntervalSet([(start, end)]) - self).ranges()

    def first_free(self, size, start=0):
        if size < 1:
            raise ValueError("size must be at least 1")
        for low, high in self.ranges():
            if high > start and low < start + size:
                start = high
        return start
