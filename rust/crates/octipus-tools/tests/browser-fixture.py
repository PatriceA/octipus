#!/usr/bin/env python3
"""Fixture pages for tests/browser_parity.rs, on 127.0.0.1 and 127.0.0.2 (same port).

Prints the port on its first line. Every request is logged (listener address,
Host header, path); GET /__log answers the log and empties it. Pages:

  /            controls the scenarios drive (button, inputs, select, scroll,
               hover, keys, drag, late and vanishing elements, a sub-resource
               on ?img=<url>)
  /page2       a second page
  /form        a same-origin login form that echoes the username
  /semantics   Playwright's selector engines and actionability: two cards
               with an "Open" button each, an ARIA button, a button covered
               until 1 s after #arm is clicked, an HTML5 draggable and its
               drop zone, a link to /page2
  /redirect    302 to ?to=<url>
  /late        white until /slow (answered after 1.5 s) turns the page red
               ?fetch=<url> selects a redirect or a failing CORS request
"""
import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

LOG = []
LOCK = threading.Lock()

HOME = """<!doctype html>
<html><head><title>Fixture Home</title>
<style>body { font-family: sans-serif; } #tall { height: 3000px; } .box { width: 80px; height: 40px; border: 1px solid #000; }</style>
</head><body>
<h1 id="greeting">Hello <b>fixture</b>   world</h1>
<p id="log"></p>
<button id="btn" onclick="document.getElementById('log').textContent += 'clicked;'">Press me</button>
<button id="off" disabled>Disabled</button>
<input id="name" value="start" onkeydown="document.getElementById('log').textContent += 'key:' + event.key + (event.shiftKey ? '+shift' : '') + ';'">
<select id="color"><option value="red">Red</option><option value="green">Green</option><option value="blue">Blue Label</option></select>
<div id="hoverme" class="box" onmouseenter="document.getElementById('log').textContent += 'hover;'">hover</div>
<div id="src" class="box" onmousedown="window.dragFrom = 'src'">src</div>
<div id="dst" class="box" onmouseup="document.getElementById('log').textContent += 'drop:' + window.dragFrom + ';'">dst</div>
<div id="gone">vanishing</div>
<a id="link" href="/page2">to page 2</a>
<div id="tall"></div>
<p id="bottom">bottom</p>
<script>
setTimeout(() => { const d = document.createElement('div'); d.id = 'later'; d.textContent = 'late'; document.body.appendChild(d); }, 300);
setTimeout(() => document.getElementById('gone').remove(), 300);
const img = new URLSearchParams(location.search).get('img');
if (img) { const i = new Image(); i.src = img; document.body.appendChild(i); }
</script>
</body></html>"""

PAGE2 = """<!doctype html><html><head><title>Second</title></head><body><p id="p2">second page</p></body></html>"""

LATE = """<!doctype html><html><head><title>Late</title></head><body><p id="late">waiting</p>
<script>
fetch(new URLSearchParams(location.search).get('fetch') || '/slow').then(r => r.text()).catch(() => 'failed').then(t => { document.body.style.background = 'rgb(255, 0, 0)'; document.getElementById('late').textContent = t; });
</script></body></html>"""

FORM = """<!doctype html>
<html><head><title>Login</title></head><body>
<form id="f" action="/login" method="post">
<input id="user" type="text" name="user" oninput="document.getElementById('echo').textContent = 'user=' + this.value">
<input id="pass" type="password" name="pass">
<input id="hidden" type="hidden" name="h">
</form>
<p id="echo"></p>
</body></html>"""


SEMANTICS = """<!doctype html>
<html><head><title>Semantics</title>
<style>.box { width: 80px; height: 40px; border: 1px solid #000; } .wrap { position: relative; display: inline-block; } #cover { position: absolute; inset: 0; }</style>
</head><body>
<p id="log"></p>
<div id="card"><span>Alpha</span> <button onclick="log('alpha')">Open</button></div>
<div id="card2"><span>Beta</span> <button onclick="log('beta')">Open</button></div>
<div role="button" aria-label="Save draft" onclick="log('save')">S</div>
<button id="arm" onclick="log('armed'); setTimeout(() => document.getElementById('cover').remove(), 1000)">Arm</button>
<span class="wrap"><button id="covered" onclick="log('covered')">Covered</button><span id="cover" onclick="log('cover')"></span></span>
<div id="drag" class="box" draggable="true" ondragstart="event.dataTransfer.setData('text/plain', 'payload'); log('dragstart')" ondragend="log('dragend')">drag me</div>
<div id="drop" class="box" ondragenter="log('dragenter')" ondragover="event.preventDefault()" ondrop="event.preventDefault(); log('drop:' + event.dataTransfer.getData('text/plain'))" onmouseup="log('mouseup')">drop here</div>
<a href="/page2">go to page 2</a>
<script>function log(m) { document.getElementById('log').textContent += m + ';'; }</script>
</body></html>"""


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
        with LOCK:
            LOG.append({"addr": self.server.server_address[0], "host": self.headers.get("Host"), "path": self.path})
        q = parse_qs(url.query)
        if url.path == "/":
            return self.send(200, HOME)
        if url.path == "/page2":
            return self.send(200, PAGE2)
        if url.path == "/late":
            return self.send(200, LATE)
        if url.path == "/slow":
            time.sleep(1.5)
            return self.send(200, "loaded", "text/plain")
        if url.path == "/form":
            return self.send(200, FORM)
        if url.path == "/semantics":
            return self.send(200, SEMANTICS)
        if url.path == "/redirect":
            return self.send(302, "", headers=[("Location", q.get("to", ["/"])[0])])
        return self.send(404, "not found", "text/plain")

    do_POST = do_GET


def main():
    first = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = first.server_address[1]
    second = ThreadingHTTPServer(("127.0.0.2", port), Handler)
    for s in (first, second):
        threading.Thread(target=s.serve_forever, daemon=True).start()
    print(port, flush=True)
    sys.stdin.read()


if __name__ == "__main__":
    main()
