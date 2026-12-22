from dataclasses import dataclass

from . import channels

SMS_LIMIT = 160
_delivered = set()


@dataclass(frozen=True)
class Message:
    to: dict
    subject: str
    body: str
    urgent: bool = False
    key: str = None


def send(message):
    """Deliver `message` through its recipient's channel; whether it went out."""
    if not isinstance(message, Message):
        raise TypeError("send takes a Message")
    seen = (message.to["email"], message.key)
    if message.key is not None and seen in _delivered:
        return False
    try:
        delivered = _deliver(message)
    except ConnectionError:
        return False
    if delivered and message.key is not None:
        _delivered.add(seen)
    return delivered


def _deliver(message):
    to = message.to
    if to["channel"] == "email":
        subject = "[urgent] " + message.subject if message.urgent else message.subject
        channels.email(to["email"], subject, message.body)
        return True
    if to["channel"] == "sms" and message.urgent:
        text = f"{message.subject}: {message.body}" if message.body else message.subject
        channels.sms(to["phone"], text if len(text) <= SMS_LIMIT else text[:SMS_LIMIT - 3] + "...")
        return True
    return False
