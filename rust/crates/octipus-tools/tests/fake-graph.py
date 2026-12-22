#!/usr/bin/env python3
"""Fake Microsoft Graph for tests/microsoft365_parity.rs.

    fake-graph.py <port-file> <log-file>

Answers by markers in the request path (after `/v1.0`):

- `err404` 404 with a JSON error, `errtext` 500 with a text body,
  `errempty` 401 with no body, `e204` 204, `e200empty` 200 with no body,
  `ebadjson` 200 with invalid JSON, `enull` 200 `null`, `ebom` 200 JSON
  after a UTF-8 BOM, `redir` 302 to `/v1.0/target`;
- `/me/messages?...$search="<q>"`: `none` (no value), `strval` (a string
  value), `objval` (an object value), `nullmsg` (`[null]`), `mixed` (three
  messages, one whose details fail), else `min($top, 3)` messages;
- `/me/messages/<id>?...`: `m-null` answers `null`, `m-weird` odd field
  types, `m-norec` a null recipient, `m-fail` 500, else full details;
- `/me/drive/items/<id>/content`: `bin` raw bytes, else text;
- anything else echoes `{ok, method, path, body}`.

Every request is appended to the log as one JSON line (method, raw path,
the Authorization and Content-Type headers, the body as text). Deleted with
src/ in phase 6 unless the fixture keeps it.
"""
import json, re, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import unquote

port_file, log_file = sys.argv[1], sys.argv[2]


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, status, body=b"", ctype="application/json", headers=()):
        raw = body if isinstance(body, bytes) else json.dumps(body, ensure_ascii=False).encode()
        self.send_response(status)
        if raw or status not in (204,):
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
            return self.reply(404, {"error": {"code": "ItemNotFound", "message": "nope", "n": 1.0, "ü": "x"}})
        if "errtext" in p:
            return self.reply(500, b"boom", "text/plain")
        if "errempty" in p:
            return self.reply(401, b"")
        if "e204" in p:
            return self.reply(204)
        if "e200empty" in p:
            return self.reply(200, b"")
        if "ebadjson" in p:
            return self.reply(200, b"nope{")
        if "enull" in p:
            return self.reply(200, b"null")
        if "ebom" in p:
            return self.reply(200, b"\xef\xbb\xbf{\"bom\": 1e2}")
        if "redir" in p:
            return self.reply(302, b"", "text/plain", [("location", "/v1.0/target")])
        m = re.match(r"^/v1\.0/me/drive/items/([^/?]*)/content", p)
        if m:
            if m.group(1) == "bin":
                return self.reply(200, b"\xff\xfeA\xc3", "application/octet-stream")
            return self.reply(200, "hello é 😀 ".encode() + m.group(1).encode(), "text/plain; charset=utf-8")
        m = re.match(r"^/v1\.0/me/messages/([^/?]*)\?", p)
        if m and method == "GET":
            mid = unquote(m.group(1))
            if mid == "m-null":
                return self.reply(200, b"null")
            if mid == "m-fail":
                return self.reply(500, {"error": "detail"})
            if mid == "m-weird":
                return self.reply(200, {"id": 7, "from": "str", "subject": 0, "isRead": None, "categories": ""})
            if mid == "m-norec":
                return self.reply(200, {"id": mid, "toRecipients": [None]})
            return self.reply(200, {
                "id": mid, "subject": "S " + mid,
                "from": {"emailAddress": {"address": "a@x.de", "name": "Ann"}},
                "toRecipients": [{"emailAddress": {"address": "b@y.de"}}, {"emailAddress": {}}],
                "receivedDateTime": "2026-01-01T00:00:00Z", "isRead": False,
                "bodyPreview": "hi", "categories": ["red"],
            })
        if p.startswith("/v1.0/me/messages?"):
            q = unquote(p)
            top = re.search(r"\$top=([^&]*)", q)
            try:
                count = min(int(float(top.group(1))), 3)
            except (ValueError, AttributeError):
                count = 3
            if "none" in q:
                return self.reply(200, {"@odata.context": "x"})
            if "strval" in q:
                return self.reply(200, {"value": "abc"})
            if "objval" in q:
                return self.reply(200, {"value": {"a": 1}})
            if "nullmsg" in q:
                return self.reply(200, {"value": [None]})
            if "mixed" in q:
                return self.reply(200, {"value": [{"id": "m-a", "subject": "A"}, {"id": "m-fail", "subject": "F"}, {"subject": "no id"}]})
            if "special" in q:
                return self.reply(200, {"value": [{"id": "m-null"}, {"id": "m-weird"}, {"id": "m-norec"}]})
            return self.reply(200, {"value": [{"id": "m%d" % i, "subject": "S%d" % i} for i in range(count)]})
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
