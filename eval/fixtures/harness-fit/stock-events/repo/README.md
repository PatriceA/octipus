# stock

Warehouse stock kept as a list of events.

- `EventStore` (`stock/store.py`) numbers events 1, 2, 3, ... per stream.
  `append(stream, events, expected)` adds them only if the stream's last number
  is `expected` (0 for a new stream), else it raises `Conflict` and adds
  nothing. It returns the new last number. `read(stream, after=0)` returns the
  events with a number greater than `after`, as `(number, event)` pairs.
- `Warehouse` (`stock/warehouse.py`) is the state of one stream:
  `Warehouse.load(store, stream)` rebuilds it, `save()` appends the events
  recorded since the last load or save.
- `receive(sku, amount)`, `reserve(sku, amount, order)`, `cancel(order)` and
  `ship(order)` record events. `available(sku)` is what is on hand minus what is
  reserved. Shipping an order takes its reserved amounts off the stock on hand.
- An order may reserve several times, also the same sku; `ship` and `cancel`
  cover all of it. Shipping or cancelling an order without reservations raises
  `KeyError`, reserving more than is available raises `ValueError`. A refused
  call records nothing.
- Every `SNAPSHOT_EVERY` events, `save()` stores a snapshot, and `load` starts
  from the newest one and reads only the events after it. Snapshots are an
  optimisation: with or without them the state is the same, and changing a
  loaded warehouse never changes a stored snapshot.
- After a `Conflict` the warehouse still holds its unsaved events; nothing of it
  was stored.
