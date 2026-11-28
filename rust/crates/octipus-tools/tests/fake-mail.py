"""Fake SMTP and IMAP servers for tests/mail_parity.rs.

    python3 fake-mail.py <port-file> <log-file>

Writes "<smtp-port> <imap-port>" to <port-file> once both listen on
127.0.0.1, then appends one JSON line per accepted message to <log-file>:

- {"kind": "smtp", "user", "from", "to": [...], "message"}: a mail sent.
  AUTH (PLAIN or LOGIN) succeeds only with password "secret"; RCPT to an
  address starting with "reject" answers 550, "defer" 451.
- {"kind": "imap-append", "user", "mailbox", "flags", "message"}: a copy
  APPENDed. LOGIN/AUTHENTICATE PLAIN succeed only with password
  "secret-in"; LIST has INBOX and "Gesendet" (\\Sent).

"message" is the parsed message, not its bytes: header names in order with
unfolded, RFC 2047-decoded values (Message-ID's UUID and the Date masked
once their shape is checked) and the decoded body with LF line ends. The
two senders split encoded words and long lines differently; decoded they
must agree. Unknown commands are answered OK. Dies with its parent.
"""

import asyncio
import base64
import email
import email.header
import json
import os
import re
import sys

PORT_FILE, LOG_FILE = sys.argv[1], sys.argv[2]
UUID_ID = re.compile(r"^<[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}@([^>]*)>$")
DATE = re.compile(r"^(Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d\d (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) \d{4} \d\d:\d\d:\d\d \+0000$")


def log(entry):
    with open(LOG_FILE, "a", encoding="utf-8") as f:
        f.write(json.dumps(entry, sort_keys=True, ensure_ascii=False) + "\n")


def parse(data: bytes):
    msg = email.message_from_bytes(data)
    headers = []
    for name, value in msg.items():
        value = re.sub(r"\r?\n(?=[ \t])", "", str(value))
        decoded = str(email.header.make_header(email.header.decode_header(value)))
        if name == "Message-ID":
            m = UUID_ID.match(decoded)
            decoded = f"<uuid@{m.group(1)}>" if m else f"BAD {decoded}"
        elif name == "Date":
            decoded = "<date>" if DATE.match(decoded) else f"BAD {decoded}"
        headers.append([name, decoded])
    payload = msg.get_payload(decode=True) or b""
    body = payload.decode("utf-8", "replace").replace("\r\n", "\n")
    return {"headers": headers, "body": body}


def credentials_plain(arg: str):
    try:
        parts = base64.b64decode(arg).split(b"\0")
        return parts[1].decode(), parts[2].decode()
    except Exception:  # noqa: BLE001 - a malformed blob is a failed login
        return "", ""


async def smtp(reader, writer):
    async def say(line):
        writer.write(line.encode() + b"\r\n")
        await writer.drain()

    async def line():
        raw = await reader.readline()
        if not raw:
            raise ConnectionError
        return raw.decode("utf-8", "replace").rstrip("\r\n")

    user, sender, rcpts = None, None, []
    await say("220 fake.test ESMTP")
    try:
        while True:
            cmd = await line()
            verb = cmd.split(" ", 1)[0].upper()
            if verb in ("EHLO", "HELO"):
                await say("250-fake.test\r\n250-AUTH PLAIN LOGIN\r\n250-8BITMIME\r\n250 SMTPUTF8")
            elif verb == "AUTH":
                parts = cmd.split(" ")
                if parts[1].upper() == "PLAIN":
                    blob = parts[2] if len(parts) > 2 else None
                    if blob is None:
                        await say("334 ")
                        blob = await line()
                    name, password = credentials_plain(blob)
                else:
                    await say("334 VXNlcm5hbWU6")
                    name = base64.b64decode(await line()).decode()
                    await say("334 UGFzc3dvcmQ6")
                    password = base64.b64decode(await line()).decode()
                if password == "secret":
                    user = name
                    await say("235 2.7.0 Authentication successful")
                else:
                    await say("535 5.7.8 Authentication credentials invalid")
            elif verb == "MAIL":
                sender = re.search(r"<([^>]*)>", cmd).group(1)
                rcpts = []
                await say("250 2.1.0 Ok")
            elif verb == "RCPT":
                rcpt = re.search(r"<([^>]*)>", cmd).group(1)
                if rcpt.lower().startswith("reject"):
                    await say("550 5.1.1 Recipient address rejected: User unknown")
                elif rcpt.lower().startswith("defer"):
                    await say("451 4.3.0 Try again later")
                else:
                    rcpts.append(rcpt)
                    await say("250 2.1.5 Ok")
            elif verb == "DATA":
                await say("354 End data with <CR><LF>.<CR><LF>")
                chunks = []
                while True:
                    raw = await reader.readline()
                    if raw in (b".\r\n", b".\n", b""):
                        break
                    chunks.append(raw[1:] if raw.startswith(b"..") else raw)
                log({"kind": "smtp", "user": user, "from": sender, "to": rcpts, "message": parse(b"".join(chunks))})
                await say("250 2.0.0 Ok: queued")
            elif verb == "QUIT":
                await say("221 2.0.0 Bye")
                break
            else:
                await say("250 Ok")
    except (ConnectionError, asyncio.IncompleteReadError):
        pass
    writer.close()


async def imap(reader, writer):
    async def say(line):
        writer.write(line.encode() + b"\r\n")
        await writer.drain()

    user = None
    await say("* OK [CAPABILITY IMAP4rev1 AUTH=PLAIN] fake ready")
    try:
        while True:
            raw = await reader.readline()
            if not raw:
                break
            cmd = raw.decode("utf-8", "replace").rstrip("\r\n")
            if os.environ.get("FAKE_MAIL_TRACE"):
                print("IMAP C:", cmd, file=sys.stderr)
            tag, _, rest = cmd.partition(" ")
            verb, _, args = rest.partition(" ")
            verb = verb.upper()
            if verb == "CAPABILITY":
                await say("* CAPABILITY IMAP4rev1 AUTH=PLAIN")
                await say(f"{tag} OK done")
            elif verb in ("LOGIN", "AUTHENTICATE"):
                if verb == "LOGIN":
                    quoted = re.findall(r'"((?:[^"\\]|\\.)*)"|(\S+)', args)
                    vals = [(a or b).replace('\\"', '"').replace("\\\\", "\\") for a, b in quoted]
                    name, password = vals[0], vals[1]
                else:
                    blob = args.split(" ", 1)[1] if " " in args else None
                    if blob is None:
                        await say("+ ")
                        blob = (await reader.readline()).decode().strip()
                    name, password = credentials_plain(blob)
                if password == "secret-in":
                    user = name
                    await say(f"{tag} OK logged in")
                else:
                    await say(f"{tag} NO [AUTHENTICATIONFAILED] Invalid credentials")
            elif verb in ("LIST", "LSUB", "XLIST") and args == '"" ""':
                # The hierarchy delimiter query.
                await say('* LIST (\\Noselect) "/" ""')
                await say(f"{tag} OK done")
            elif verb in ("LIST", "LSUB", "XLIST"):
                await say('* LIST (\\HasNoChildren) "/" INBOX')
                await say('* LIST (\\HasNoChildren \\Sent) "/" "Gesendet"')
                await say(f"{tag} OK done")
            elif verb == "NAMESPACE":
                await say('* NAMESPACE (("" "/")) NIL NIL')
                await say(f"{tag} OK done")
            elif verb == "APPEND":
                m = re.match(r'^("(?:[^"\\]|\\.)*"|\S+)\s+(?:\(([^)]*)\)\s+)?(?:"[^"]*"\s+)?\{(\d+)\+?\}$', args)
                mailbox = m.group(1).strip('"')
                if not args.endswith("+}"):
                    await say("+ go ahead")
                data = await reader.readexactly(int(m.group(3)))
                await reader.readline()
                flags = sorted((m.group(2) or "").split())
                log({"kind": "imap-append", "user": user, "mailbox": mailbox, "flags": flags, "message": parse(data)})
                await say(f"{tag} OK [APPENDUID 1 1] appended")
            elif verb == "LOGOUT":
                await say("* BYE")
                await say(f"{tag} OK bye")
                break
            else:
                await say(f"{tag} OK done")
    except (ConnectionError, asyncio.IncompleteReadError):
        pass
    writer.close()


async def watch_parent():
    parent = os.getppid()
    while os.getppid() == parent:
        await asyncio.sleep(0.5)
    os._exit(0)


async def main():
    s = await asyncio.start_server(smtp, "127.0.0.1", 0)
    i = await asyncio.start_server(imap, "127.0.0.1", 0)
    ports = f"{s.sockets[0].getsockname()[1]} {i.sockets[0].getsockname()[1]}"
    tmp = PORT_FILE + ".tmp"
    with open(tmp, "w") as f:
        f.write(ports)
    os.replace(tmp, PORT_FILE)
    asyncio.ensure_future(watch_parent())
    async with s, i:
        await asyncio.gather(s.serve_forever(), i.serve_forever())


asyncio.run(main())
