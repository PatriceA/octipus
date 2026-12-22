from .notify import send

TEXTS = {
    "paid": "Order {id} is paid\nWe are packing it now.",
    "shipped": "Order {id} is on its way\nTracking number: {tracking}",
    "cancelled": "Order {id} was cancelled",
}


def set_status(order, status, tracking=None):
    order["status"] = status
    if status in TEXTS:
        text = TEXTS[status].format(id=order["id"], tracking=tracking)
        send(order["customer"], text, status == "cancelled")
