#!/usr/bin/env python3
"""Fake vision provider and image server for tests/vision_parity.rs.

    fake-vision-provider.py <port-file> <log-file>

POST <any prefix>/chat/completions answers an OpenAI-compatible chat
completion chosen by words in the prompt (empty, think, nochoices, fail,
reasoning). GET /img/<name> serves source images: red.png, missing (404),
declared-big (declares 25 MB + 1, sends nothing), chunked-big (25 MB + 1
chunked, no length) and text. Each request is one JSON line in the log;
an image data URL is logged as its type and pixel size, because Node
(sharp) and Rust (image) encode the same picture to different bytes.
"""
import base64, json, struct, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PNG = "iVBORw0KGgoAAAANSUhEUgAAAB4AAAAUCAIAAAAVyRqTAAAACXBIWXMAAAPoAAAD6AG1e1JrAAAAKElEQVQ4jWNgWMVAK8QwajTDaIAwjKaQVaNZhmG0DGEYLVRXDalaBgCsNI6A9GegowAAAABJRU5ErkJggg=="
BIG = 25 * 1024 * 1024 + 1
port_file, log_file = sys.argv[1], sys.argv[2]


def dims(data):
    if data[:4] == b"\x89PNG":
        return list(struct.unpack(">II", data[16:24]))
    i = 2
    while i + 9 < len(data):
        marker, size = data[i + 1], struct.unpack(">H", data[i + 2:i + 4])[0]
        if marker in (0xC0, 0xC1, 0xC2):
            h, w = struct.unpack(">HH", data[i + 5:i + 9])
            return [w, h]
        i += 2 + size
    return None


def image_part(url):
    head, _, b64 = url.partition(",")
    return {"type": head, "size": dims(base64.b64decode(b64))}


def log(entry):
    with open(log_file, "a") as f:
        f.write(json.dumps(entry) + "\n")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply(self, status, body, ctype="application/json"):
        raw = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        log({"method": "GET", "path": self.path, "accept": self.headers.get("accept")})
        name = self.path.rsplit("/", 1)[-1]
        if name == "red.png":
            self.reply(200, base64.b64decode(PNG), "image/png")
        elif name == "declared-big":
            self.send_response(200)
            self.send_header("content-type", "image/png")
            self.send_header("content-length", str(BIG))
            self.send_header("connection", "close")
            self.end_headers()
            self.close_connection = True
        elif name == "chunked-big":
            self.send_response(200)
            self.send_header("content-type", "image/png")
            self.send_header("transfer-encoding", "chunked")
            self.send_header("connection", "close")
            self.end_headers()
            chunk = b"\x89PNG" + b"\0" * (1024 * 1024 - 4)
            try:
                for _ in range(26):
                    self.wfile.write(b"%x\r\n%s\r\n" % (len(chunk), chunk))
                self.wfile.write(b"0\r\n\r\n")
            except (BrokenPipeError, ConnectionResetError):
                pass
            self.close_connection = True
        elif name == "text":
            self.reply(200, b"not an image", "text/plain")
        else:
            self.reply(404, b"missing", "text/plain")

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))))
        for message in body.get("messages", []):
            for part in message.get("content", []):
                if part.get("type") == "image_url":
                    part["image_url"] = image_part(part["image_url"]["url"])
        headers = {k: self.headers[k] for k in ("authorization", "http-referer", "x-title") if self.headers.get(k)}
        log({"method": "POST", "path": self.path, "headers": headers, "body": body})
        prompt = body["messages"][0]["content"][0]["text"]
        usage = {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        message = {"role": "assistant", "content": "A red square."}
        if "fail" in prompt:
            return self.reply(400, {"error": {"message": "bad image"}})
        if "nochoices" in prompt:
            return self.reply(200, {"id": "chatcmpl-0", "model": body["model"], "choices": [], "usage": usage})
        if "empty" in prompt:
            message["content"] = "   "
        elif "think" in prompt:
            message["content"] = "<think>hidden\nplan</think>  A red square, thought through. "
        elif "reasoning" in prompt:
            message = {"role": "assistant", "content": None, "reasoning": "Seen in reasoning."}
        self.reply(200, {"id": "chatcmpl-1", "model": body["model"] + "-served", "choices": [{"index": 0, "message": message, "finish_reason": "stop"}], "usage": usage})


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(port_file, "w") as f:
    f.write(str(server.server_address[1]))
server.serve_forever()
