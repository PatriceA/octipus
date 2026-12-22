# metrics

Counters that a program raises and a collector reads as text.

    registry = Registry()
    requests = registry.counter("requests_total", "Requests served.", ["path"])
    requests.labels(path="/").inc()
    print(registry.text())

prints

    # HELP requests_total Requests served.
    # TYPE requests_total counter
    requests_total{path="/"} 1

Metrics appear in the order they were created, the label sets of a metric sorted by
their values. The text ends with a line break; a metric without values prints only
its two comment lines.

`registry.py` holds the registry, `counter.py` the counter, `render.py` the text.

## To be added

**Gauge.** `registry.gauge(name, help, labels=())`, type `gauge`, with `set(value)`,
`inc(amount=1)` and `dec(amount=1)`. It may go below zero.

**Histogram.** `registry.histogram(name, help, labels=(), buckets=...)`, type
`histogram`, with `observe(value)`. `buckets` are upper limits, a value equal to
the limit included. They must be given, not be empty and rise strictly, else
`ValueError`. The label name `le` is refused with `ValueError`. For every label set
it prints, in this order,

    took_bucket{path="/",le="0.5"} 1
    took_bucket{path="/",le="+Inf"} 3
    took_sum{path="/"} 4.5
    took_count{path="/"} 3

Each bucket counts all values up to its limit, so the counts never fall, and the
`+Inf` bucket equals the count.

Like the counter, both can be used directly (`gauge.set(1)`, `histogram.observe(1)`)
when they have no labels.

**Text.** In a label value `\` becomes `\\`, `"` becomes `\"` and a line break
`\n`; in the help text only `\` and the line break are replaced. A whole number
prints without a decimal point, whatever its type: `1.0` as `1`, also in `le`.
