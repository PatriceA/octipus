from .notify import Message, send


def reset_password(user, code):
    send(Message(user, "Your new password", "Use this code: " + code, urgent=True))


def welcome(user):
    send(Message(user, f"Welcome, {user['name']}", ""))


def close(user, reason=""):
    send(Message(user, "Your account is closed", f"Reason:\n{reason}" if reason else ""))
