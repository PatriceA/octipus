# Notify, version 2

Today every caller calls `send(to, text)`, or `send(to, text, True)` for urgent
ones, and glues the subject into the text as its first line. This changes:

1. `shop/notify.py` gets a frozen dataclass `Message(to, subject, body, urgent=False,
   key=None)`. `send` takes one `Message` and nothing else; anything else raises
   `TypeError`. There is no compatibility path for the old call.
2. All callers build a `Message`. The first line of today's text becomes `subject`,
   what follows the first line break becomes `body` (`""` when there is nothing).
   Recipients, wording and urgency stay as they are.
3. The person's channel (`user["channel"]`) decides how a message is delivered:
   - `email`: `channels.email(address, subject, body)`. An urgent subject starts with
     `[urgent] `.
   - `sms`: `channels.sms(phone, text)`, the text being `subject: body`, or only the
     subject without a body. Longer than 160 characters it is cut to 157 plus `...`.
     Messages that are not urgent are not sent by SMS at all.
   - `none`: nothing is sent, urgent or not.
4. `key` prevents doubles: a second message with the same recipient and the same key
   is not delivered. A key counts only once something was delivered; messages without
   a key are always sent. The callers set these keys: `order-<id>-<status>` in
   `orders.py`, `stock-<sku>` in `stock.py`, none elsewhere.
5. `send` returns `True` when something was delivered, else `False`. When the channel
   raises `ConnectionError`, `send` returns `False`.
6. `digest.py` keeps sending one message per person, but skips people with nothing to
   report.
