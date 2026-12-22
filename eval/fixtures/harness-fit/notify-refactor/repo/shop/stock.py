from . import notify


def check(items, buyers):
    """Tell every buyer about items that ran low; returns their skus."""
    low = [item for item in items if item["left"] <= item["minimum"]]
    for item in low:
        for buyer in buyers:
            notify.send(buyer, f"{item['sku']} is low\nOnly {item['left']} left.", urgent=item["left"] == 0)
    return [item["sku"] for item in low]
