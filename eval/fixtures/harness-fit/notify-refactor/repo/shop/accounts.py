from .notify import send as tell


def reset_password(user, code):
    tell(user, "Your new password\nUse this code: " + code, True)


def welcome(user):
    tell(user, f"Welcome, {user['name']}")


def close(user, reason=""):
    lines = ["Your account is closed"]
    if reason:
        lines += ["Reason:", reason]
    tell(user, "\n".join(lines))
