# ratelimit

A token bucket per client. `Limiter(rate, burst, clock)` gives each client
`rate` tokens per second, up to `burst` saved up. A client starts with a full
bucket. `clock()` returns seconds as a float and may be called often.

- `allow(client, cost=1)`: takes `cost` tokens and returns `True`, or takes
  nothing and returns `False` when fewer are left.
- `wait(client, cost=1)`: the seconds until `allow` with this cost would
  succeed, `0` when it would now. It takes nothing. A cost above `burst` can
  never succeed: `float("inf")`.
- Tokens arrive continuously: at 2 per second, one is there after half a second,
  however often the client asked in between.
- The clock may jump back (it is the computer's clock). A jump back gives no
  tokens and takes none; time counts again from the new value.
- `prune()` forgets clients whose bucket is full again and returns how many.
  Forgetting one changes nothing it can see.
- A `rate` or `burst` that is not positive, and a `cost` that is not positive,
  raise `ValueError`.
