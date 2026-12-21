#!/usr/bin/env python3
"""Fake Google APIs for tests/google_workspace_parity.rs.

    fake-google.py <port-file> <log-file>

Both sides send `https://<host>/<path>` to `<fake>/<host>/<path>`. Answers
by markers in the (percent-decoded) request path:

- `err404` 404 with a JSON error, `errtext` 500 with a text body,
  `errempty` 401 with no body, `e204` 204, `e200empty` 200 with no body,
  `enull` 200 `null`, `ebom` 200 JSON after a UTF-8 BOM, `redir` 302 to
  `/target`;
- Gmail `/messages?...` lists (marker in `q` or `pageToken`): `none` (no
  `messages`), `emptyarr` (`[]`), `strval` (a string), `objval` (an
  object), `zeroval` (`0`), `nullmsg` (`[null]`), `mixed` (one detail
  fails), `special` (odd details), `badone` (one detail is `null`),
  `nptnull` (`nextPageToken: null`), `listnull` (the list is `null`),
  `one-<detail id>` (just that message), else
  `min(maxResults, 3)` messages and `nextPageToken` when the page is full;
- Gmail `/messages/<id>?format=metadata...`: `m-null`, `m-fail` (500),
  `m-hstr`, `m-hobj`, `m-hnullitem`, `m-hname5`, `m-nameless`,
  `m-namenull`, `m-odd` (truthy non-string values, duplicate names), else
  full metadata;
- anything else echoes `{ok, method, path, body}`.

Every request is appended to the log as one JSON line (method, raw path,
Authorization, Content-Type, body text). Deleted with src/ in phase 6
unless the fixture keeps it.
"""
import json, re, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import unquote

port_file, log_file = sys.argv[1], sys.argv[2]
GMAIL = "/gmail.googleapis.com/gmail/v1/users/me/messages"

DETAILS = {
    "m-null": None,
    "m-hstr": {"id": "m-hstr", "payload": {"headers": "From"}},
    "m-hobj": {"id": "m-hobj", "payload": {"headers": {"name": "From"}}},
    "m-hnullitem": {"id": "m-hnullitem", "payload": {"headers": [None]}},
    "m-hname5": {"id": "m-hname5", "payload": {"headers": [{"name": 5, "value": "x"}]}},
    "m-nameless": {"id": "m-nameless", "payload": {"headers": [{"value": "x"}]}},
    "m-namenull": {"id": "m-namenull", "payload": {"headers": [{"name": None}]}},
    "m-odd": {"id": 7, "snippet": None, "labelIds": "INBOX", "payload": {"headers": [
        {"name": "FROM", "value": "first@x"}, {"name": "from", "value": "second@x"},
        {"name": "To", "value": 0}, {"name": "Subject", "value": {"k": 1}},
        {"name": "Date", "value": [1, 2.5]}, {"name": "X-Ünïcode", "value": "u"}]}},
}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, status, body=b"", ctype="application/json", headers=()):
        raw = body if isinstance(body, bytes) else json.dumps(body, ensure_ascii=False).encode()
        self.send_response(status)
        if raw or status != 204:
            self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(raw)))
        for k, v in headers:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(raw)

    def handle_any(self, method):
        n = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(n).decode("utf-8", "replace") if n else None
        with open(log_file, "a") as f:
            f.write(json.dumps({
                "method": method, "path": self.path,
                "auth": self.headers.get("authorization"),
                "ctype": self.headers.get("content-type"),
                "body": body,
            }) + "\n")
        p = self.path
        if "err404" in p:
            return self.reply(404, {"error": {"code": 404, "message": "nope", "n": 1.0, "ü": "x"}})
        if "errtext" in p:
            return self.reply(500, b"boom", "text/plain")
        if "errempty" in p:
            return self.reply(401, b"")
        if "e204" in p:
            return self.reply(204)
        if "e200empty" in p:
            return self.reply(200, b"")
        if "enull" in p:
            return self.reply(200, b"null")
        if "ebom" in p:
            return self.reply(200, b"\xef\xbb\xbf{\"bom\": 1e2}")
        if "redir" in p:
            return self.reply(302, b"", "text/plain", [("location", "/target")])
        m = re.match(re.escape(GMAIL) + r"/([^/?]*)\?format=metadata", p)
        if m and method == "GET":
            mid = unquote(m.group(1))
            if mid == "m-fail":
                return self.reply(500, {"error": "detail"})
            if mid in DETAILS:
                return self.reply(200, DETAILS[mid])
            return self.reply(200, {
                "id": mid, "threadId": "t-" + mid, "snippet": "hi " + mid, "labelIds": ["INBOX", "UNREAD"],
                "payload": {"headers": [
                    {"name": "From", "value": "Ann <a@x.de>"}, {"name": "To", "value": "b@y.de"},
                    {"name": "Subject", "value": "S " + mid}, {"name": "Date", "value": "Thu, 1 Jan 2026"}]},
            })
        if p.startswith(GMAIL + "?"):
            q = unquote(p)
            top = re.search(r"maxResults=([^&]*)", q)
            try:
                count = min(int(float(top.group(1))), 3)
            except (ValueError, AttributeError):
                count = 3
            one = re.search(r"one-(m-[a-z0-9]+)", q)
            if one:
                return self.reply(200, {"messages": [{"id": one.group(1), "threadId": "t1"}]})
            for marker, answer in [
                ("listnull", None), ("none", {"resultSizeEstimate": 0}), ("emptyarr", {"messages": []}),
                ("strval", {"messages": "abc"}), ("objval", {"messages": {"a": 1}}),
                ("zeroval", {"messages": 0}), ("nullmsg", {"messages": [None]}),
                ("mixed", {"messages": [{"id": "m-a", "threadId": "t-a"}, {"id": "m-fail", "threadId": "t-f"}, {"threadId": "no id"}, 5], "nextPageToken": "npt-m"}),
                ("special", {"messages": [{"id": k} for k in DETAILS]}),
                ("badone", {"messages": [{"id": "m-ok"}, {"id": "m-null"}]}),
                ("nptnull", {"messages": [{"id": "m-1"}], "nextPageToken": None}),
            ]:
                if marker in q:
                    return self.reply(200, answer)
            msgs = [{"id": "m%d" % i, "threadId": "t%d" % i} for i in range(max(count, 0))]
            out = {"messages": msgs, "resultSizeEstimate": len(msgs)}
            if count > 0 and top and str(count) == top.group(1):
                out["nextPageToken"] = "npt-%d" % count
            return self.reply(200, out)
        try:
            parsed = json.loads(body) if body else None
        except ValueError:
            parsed = body
        return self.reply(200, {"ok": True, "method": method, "path": p, "body": parsed})

    def do_GET(self):
        self.handle_any("GET")

    def do_POST(self):
        self.handle_any("POST")

    def do_PUT(self):
        self.handle_any("PUT")

    def do_PATCH(self):
        self.handle_any("PATCH")

    def do_DELETE(self):
        self.handle_any("DELETE")


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(port_file + ".tmp", "w") as f:
    f.write(str(server.server_address[1]))
import os
os.rename(port_file + ".tmp", port_file)
server.serve_forever()
