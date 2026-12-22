from . import channels


def send(to, text, urgent=False):
    """Mail `text` to the user `to`; its first line is the subject."""
    subject, _, body = text.partition("\n")
    if urgent:
        subject = "[urgent] " + subject
    channels.email(to["email"], subject, body)
