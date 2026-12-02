#!/usr/bin/env python3
"""Fake web for tests/websearch_parity.rs. No live internet is used.

HTTP on 127.0.0.1 and 127.0.0.2 (same port P) serves the SearXNG API and the
pages fetch_page reads; HTTPS on 127.0.0.1 (port T, a throwaway self-signed
certificate) stands in for www.google.com and html.duckduckgo.com. Chromium
reaches those through the CONNECT proxy on port X, which tunnels only these
two names to T and refuses everything else, so nothing leaves the machine.
Prints "P T X" on its first line. GET /__log (HTTP) answers the request log
and empties it. The client headers (Host, User-Agent, Accept-Language) are
logged for the browser's requests only: the schema download is a different
HTTP client in the Node peer.

The query decides what the search fakes answer: "boom" makes SearXNG fail
with 500, "dead" answers no results with unresponsive engines, "none" no
results; "nogoogle" / "noddg" give a results page without results.
"""
import json
import os
import select
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, quote, urlparse

LOG = []
LOCK = threading.Lock()

ARTICLE = """<!doctype html><html><head><title>Article</title></head><body>
<header>Site header</header><nav>Home | About</nav>
<main><h1>Chiemsee guide</h1><p>Dogs are welcome on most beaches of the lake.</p><br><br><br><br>
<p>Ferries run every hour in summer; the island monastery is open daily.</p>
<ul><li>Prien</li><li>Gstadt</li></ul></main>
<footer>Footer text</footer><script>var hidden = 'script text';</script>
</body></html>"""

LONG = "<!doctype html><html><head><title>Long</title></head><body><article>" + "".join(
    f"<p>Paragraph {i} with some words in it, enough to be long.</p>" for i in range(400)
) + "</article></body></html>"

SPA = """<!doctype html><html><head><title>SPA</title></head><body><div id="root"></div>
<script>setTimeout(() => { document.getElementById('root').innerHTML = '<main>Rendered by script after a short delay, long enough to count as content for the extraction check.</main>'; }, 300);</script>
</body></html>"""

BOTWALL = """<!doctype html><html><head><title>Just a moment...</title></head><body>
<p>Checking your browser before accessing the site. Just a moment...</p><p>Please enable JavaScript and cookies to continue.</p>
</body></html>"""


def swagger(ref):
    return ("<!doctype html><html><head><title>API Docs</title></head><body><div id=\"swagger-ui\"></div>"
            f"<script>window.ui = SwaggerUIBundle({{ url: \"{ref}\", dom_id: '#swagger-ui' }});</script></body></html>")


def searxng(q, query):
    if "boom" in q:
        return 500, {"error": "boom"}
    if "dead" in q:
        return 200, {"results": [], "unresponsive_engines": [["bing", "timeout"], ["brave", "CAPTCHA"]]}
    if "none" in q:
        return 200, {"results": []}
    engines = query.get("engines", ["-"])[0]
    categories = query.get("categories", ["-"])[0]
    results = [
        {"title": f"Result {i} for {q} engines={engines} categories={categories}",
         "url": f"https://example.org/{i}", "content": "" if i % 3 == 0 else f"Snippet {i}"}
        for i in range(12)
    ]
    results[5] = {"url": "https://example.org/untitled", "content": 7}
    return 200, {"results": results, "unresponsive_engines": []}


def google(q, query):
    if "nogoogle" in q:
        return "<!doctype html><html><head><title>Google</title></head><body><div id=\"search\"></div></body></html>"
    num = query.get("num", ["?"])[0]
    items = "".join(
        f"<div class=\"g\"><a href=\"https://site.test/g{i}\"><h3>Google {i}: {q} (num={num})</h3></a>"
        f"<span>short</span><span>The snippet of Google result number {i}, long enough to be kept.</span></div>"
        for i in range(4)
    )
    return f"<!doctype html><html><head><title>{q} - Google</title></head><body><div id=\"search\">{items}</div></body></html>"


def duckduckgo(q):
    if "noddg" in q:
        return "<!doctype html><html><head><title>DuckDuckGo</title></head><body><div id=\"links\"></div></body></html>"
    items = "".join(
        f"<div class=\"result\"><a class=\"result__a\" href=\"//duckduckgo.com/l/?uddg={quote(f'https://site.test/d{i}?a=1&b=2', safe='')}&rut=x\"> DDG {i}: {q} </a>"
        f"<a class=\"result__snippet\">DDG snippet {i}</a></div>"
        for i in range(3)
    )
    items += "<div class=\"result\"><a class=\"result__a\" href=\"https://plain.example/\">Plain</a></div>"
    return f"<!doctype html><html><head><title>DuckDuckGo</title></head><body>{items}</body></html>"


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def send(self, status, body, ctype="text/html; charset=utf-8", headers=()):
        data = body.encode()
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        for k, v in headers:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        url = urlparse(self.path)
        if url.path == "/__log":
            with LOCK:
                out = list(LOG)
                LOG.clear()
            return self.send(200, json.dumps(out), "application/json")
        tls = isinstance(self.connection, ssl.SSLSocket)
        host = (self.headers.get("Host") or "").split(":")[0]
        entry = {"addr": self.server.server_address[0], "tls": tls, "path": self.path}
        ua = self.headers.get("User-Agent", "")
        if ua.startswith("Mozilla/"):
            entry.update(host=host, ua=ua, lang=self.headers.get("Accept-Language", ""))
        with LOCK:
            LOG.append(entry)
        query = parse_qs(url.query)
        q = query.get("q", [""])[0]
        if tls and host == "www.google.com" and url.path == "/search":
            return self.send(200, google(q, query))
        if tls and host == "html.duckduckgo.com" and url.path == "/html/":
            return self.send(200, duckduckgo(q))
        if tls:
            return self.send(404, "not found", "text/plain")
        if url.path == "/search":
            status, body = searxng(q, query)
            return self.send(status, json.dumps(body), "application/json")
        pages = {
            "/article": ARTICLE, "/long": LONG, "/spa": SPA, "/botwall": BOTWALL,
            "/empty": "<!doctype html><html><head><title>Empty</title></head><body></body></html>",
            "/swagger": swagger("/openapi.yaml"), "/swagger-missing": swagger("/missing.json"),
            "/swagger-html": swagger("/notschema.json"), "/swagger-private": swagger(query.get("ref", [""])[0]),
        }
        if url.path in pages:
            return self.send(200, pages[url.path])
        if url.path == "/openapi.yaml":
            return self.send(200, "openapi: 3.0.0\ninfo:\n  title: Fixture\npaths: {}\n", "application/yaml")
        if url.path == "/notschema.json":
            return self.send(200, "<html>Sign in</html>")
        if url.path in ("/redirect", "/redirect.yaml"):
            return self.send(302, "", headers=[("Location", query.get("to", ["/"])[0])])
        return self.send(404, "not found", "text/plain")


FAKES = ("www.google.com:443", "html.duckduckgo.com:443")


class TLSServer(ThreadingHTTPServer):
    """The handshake runs in the connection's own thread: done in the accept
    loop, one idle preconnect from Chromium would stall every later one."""
    context = None

    def finish_request(self, request, client_address):
        try:
            request = self.context.wrap_socket(request, server_side=True)
        except (ssl.SSLError, OSError):
            return
        super().finish_request(request, client_address)


class Proxy(BaseHTTPRequestHandler):
    """CONNECT to the two search fakes only; anything else is refused."""
    protocol_version = "HTTP/1.1"
    tls_port = 0

    def log_message(self, *args):
        pass

    def refuse(self):
        with LOCK:
            LOG.append({"proxy": "refused", "target": self.path})
        self.send_response(403)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_CONNECT(self):
        if self.path not in FAKES:
            return self.refuse()
        upstream = socket.create_connection(("127.0.0.1", self.tls_port))
        self.send_response(200, "Connection Established")
        self.end_headers()
        conns = [self.connection, upstream]
        try:
            while True:
                ready, _, _ = select.select(conns, [], [], 30)
                if not ready:
                    break
                for c in ready:
                    data = c.recv(65536)
                    if not data:
                        return
                    (upstream if c is self.connection else self.connection).sendall(data)
        except OSError:
            pass
        finally:
            upstream.close()
            self.close_connection = True

    do_GET = do_POST = do_HEAD = refuse


def main():
    first = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = first.server_address[1]
    second = ThreadingHTTPServer(("127.0.0.2", port), Handler)
    secure = TLSServer(("127.0.0.1", 0), Handler)
    with tempfile.TemporaryDirectory() as tmp:
        cert, key = os.path.join(tmp, "cert.pem"), os.path.join(tmp, "key.pem")
        subprocess.run(
            ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=fixture",
             "-keyout", key, "-out", cert],
            check=True, capture_output=True,
        )
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(cert, key)
    secure.context = context
    Proxy.tls_port = secure.server_address[1]
    proxy = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
    for s in (first, second, secure, proxy):
        threading.Thread(target=s.serve_forever, daemon=True).start()
    print(port, secure.server_address[1], proxy.server_address[1], flush=True)
    sys.stdin.read()


if __name__ == "__main__":
    main()
