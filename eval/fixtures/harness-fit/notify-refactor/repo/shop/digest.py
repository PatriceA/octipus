from .notify import send


def send_digest(users, news):
    """One message per user with the news of the topics they follow."""
    sent = 0
    for user in users:
        titles = [title for topic, title in news if topic in user["topics"]]
        send(user, "Your week\n" + "\n".join(f"- {title}" for title in titles))
        sent += 1
    return sent
