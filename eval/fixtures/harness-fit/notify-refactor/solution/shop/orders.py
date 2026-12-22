from .notify import Message, send

TEXTS = {
    "paid": ("Order {id} is paid", "We are packing it now."),
    "shipped": ("Order {id} is on its way", "Tracking number: {tracking}"),
    "cancelled": ("Order {id} was cancelled", ""),
}


def set_status(order, status, tracking=None):
    order["status"] = status
    if status in TEXTS:
        subject, body = (text.format(id=order["id"], tracking=tracking) for text in TEXTS[status])
        key = f"order-{order['id']}-{status}"
        send(Message(order["customer"], subject, body, urgent=status == "cancelled", key=key))
