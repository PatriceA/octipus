import dataclasses
import itertools
import unittest
from unittest import mock

from shop import accounts, channels, digest, notify, orders, stock

_numbers = itertools.count()


def user(channel="email", **more):
    """A new person each time, so that no key was used before."""
    n = next(_numbers)
    return {"name": "Ada", "email": f"u{n}@example.com", "phone": f"+{n}", "channel": channel, "topics": [], **more}


class ShopTest(unittest.TestCase):
    def setUp(self):
        for name in ("email", "sms"):
            patch = mock.patch.object(channels, name)
            setattr(self, name, patch.start())
            self.addCleanup(patch.stop)

    def mails(self):
        return [call.args[1:] for call in self.email.call_args_list]

    def message(self, to, **more):
        return notify.Message(**{"to": to, "subject": "S", "body": "B", **more})


class SendTest(ShopTest):
    def test_message(self):
        message = notify.Message(user(), "S", "B")
        self.assertEqual((message.urgent, message.key), (False, None))
        with self.assertRaises(dataclasses.FrozenInstanceError):
            message.subject = "T"

    def test_the_old_call_is_gone(self):
        for args in [(user(), "text"), ("text",), (user(), "text", True)]:
            with self.assertRaises(TypeError):
                notify.send(*args)
        self.email.assert_not_called()

    def test_email(self):
        to = user()
        self.assertIs(notify.send(self.message(to)), True)
        self.assertIs(notify.send(self.message(to, urgent=True)), True)
        self.email.assert_any_call(to["email"], "S", "B")
        self.assertEqual(self.mails(), [("S", "B"), ("[urgent] S", "B")])

    def test_sms(self):
        to = user("sms")
        self.assertIs(notify.send(self.message(to)), False)
        self.sms.assert_not_called()
        notify.send(self.message(to, urgent=True))
        notify.send(self.message(to, urgent=True, body=""))
        self.assertEqual([c.args for c in self.sms.call_args_list], [(to["phone"], "S: B"), (to["phone"], "S")])
        self.email.assert_not_called()

    def test_long_sms(self):
        to = user("sms")
        for length in (157, 158):
            notify.send(self.message(to, urgent=True, body="x" * length))
        texts = [c.args[1] for c in self.sms.call_args_list]
        self.assertEqual(texts, ["S: " + "x" * 157, "S: " + "x" * 154 + "..."])

    def test_none(self):
        self.assertIs(notify.send(self.message(user("none"), urgent=True)), False)
        self.email.assert_not_called()
        self.sms.assert_not_called()

    def test_keys(self):
        one, two = user(), user()
        got = [notify.send(self.message(to, key=key)) for to, key in [(one, "a"), (one, "a"), (one, "b"), (two, "a"), (one, None), (one, None)]]
        self.assertEqual(got, [True, False, True, True, True, True])

    def test_a_key_counts_only_after_a_delivery(self):
        to = user()
        self.email.side_effect = ConnectionError("down")
        self.assertIs(notify.send(self.message(to, key="a")), False)
        self.email.side_effect = None
        self.assertIs(notify.send(self.message(to, key="a")), True)
        phone = user("sms")
        self.assertIs(notify.send(self.message(phone, key="a")), False)
        self.assertIs(notify.send(self.message(phone, key="a", urgent=True)), True)


class CallerTest(ShopTest):
    def test_orders(self):
        order = {"id": 7, "customer": user()}
        orders.set_status(order, "packed")
        for status in ("paid", "paid", "shipped", "cancelled"):
            orders.set_status(order, status, tracking="T1")
        self.assertEqual(order["status"], "cancelled")
        self.assertEqual(self.mails(), [
            ("Order 7 is paid", "We are packing it now."),
            ("Order 7 is on its way", "Tracking number: T1"),
            ("[urgent] Order 7 was cancelled", ""),
        ])

    def test_stock(self):
        buyers = [user(), user()]
        items = [{"sku": "nut", "left": 0, "minimum": 2}, {"sku": "cap", "left": 9, "minimum": 2}]
        self.assertEqual(stock.check(items, buyers), ["nut"])
        self.assertEqual(stock.check(items, buyers), ["nut"])
        self.assertEqual(self.mails(), [("[urgent] nut is low", "Only 0 left.")] * 2)

    def test_accounts(self):
        to = user()
        accounts.reset_password(to, "123")
        accounts.reset_password(to, "123")
        accounts.welcome(to)
        accounts.close(to)
        accounts.close(to, "asked")
        self.assertEqual(self.mails(), [
            ("[urgent] Your new password", "Use this code: 123"), ("[urgent] Your new password", "Use this code: 123"),
            ("Welcome, Ada", ""), ("Your account is closed", ""), ("Your account is closed", "Reason:\nasked"),
        ])

    def test_digest(self):
        people = [user(topics=["a", "b"]), user(topics=[]), user(topics=["b"])]
        digest.send_digest(people, [("a", "A1"), ("b", "B1"), ("c", "C1")])
        self.assertEqual(self.mails(), [("Your week", "- A1\n- B1"), ("Your week", "- B1")])
