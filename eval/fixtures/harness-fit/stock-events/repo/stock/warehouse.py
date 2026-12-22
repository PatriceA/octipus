SNAPSHOT_EVERY = 5


class Warehouse:
    def __init__(self, store, stream):
        self._store = store
        self._stream = stream
        self._version = 0
        self._pending = []
        self._state = {"on_hand": {}, "orders": {}}

    @classmethod
    def load(cls, store, stream):
        warehouse = cls(store, stream)
        snapshot = store.snapshot(stream)
        if snapshot:
            warehouse._version, warehouse._state = snapshot
        for number, event in store.read(stream, after=warehouse._version):
            warehouse._apply(event)
            warehouse._version = number
        return warehouse

    def available(self, sku):
        reserved = sum(items.get(sku, 0) for items in self._state["orders"].values())
        return self._state["on_hand"].get(sku, 0) - reserved

    def receive(self, sku, amount):
        self._record({"type": "received", "sku": sku, "amount": amount})

    def reserve(self, sku, amount, order):
        self._record({"type": "reserved", "sku": sku, "amount": amount, "order": order})
        if self.available(sku) < 0:
            raise ValueError(f"only {self.available(sku) + amount} of {sku} available")

    def cancel(self, order):
        self._record({"type": "cancelled", "order": order})

    def ship(self, order):
        self._record({"type": "shipped", "order": order})

    def save(self):
        self._version = self._store.append(self._stream, self._pending, self._version)
        self._pending = []
        if self._version % SNAPSHOT_EVERY == 0:
            self._store.save_snapshot(self._stream, self._version, self._state)

    def _record(self, event):
        self._pending.append(event)
        self._apply(event)

    def _apply(self, event):
        on_hand, orders = self._state["on_hand"], self._state["orders"]
        if event["type"] == "received":
            on_hand[event["sku"]] = on_hand.get(event["sku"], 0) + event["amount"]
        elif event["type"] == "reserved":
            orders.setdefault(event["order"], {})[event["sku"]] = event["amount"]
        elif event["type"] == "cancelled":
            orders.pop(event["order"], None)
        elif event["type"] == "shipped":
            for sku, amount in orders.pop(event["order"], {}).items():
                on_hand[sku] -= amount
