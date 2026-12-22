from .notify import Message, send


def check(items, buyers):
    """Tell every buyer about items that ran low; returns their skus."""
    low = [item for item in items if item["left"] <= item["minimum"]]
    for item in low:
        sku, left = item["sku"], item["left"]
        for buyer in buyers:
            send(Message(buyer, f"{sku} is low", f"Only {left} left.", urgent=left == 0, key=f"stock-{sku}"))
    return [item["sku"] for item in low]
