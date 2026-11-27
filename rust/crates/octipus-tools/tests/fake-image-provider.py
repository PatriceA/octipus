#!/usr/bin/env python3
"""Fake image provider for tests/imagegen_parity.rs.

    fake-image-provider.py <port-file> <log-file>

Serves the wires the image lane speaks: OpenAI Images (`/v1/...` and the
LiteLLM proxy `/litellm/...`), OpenRouter chat modality (`/api/v1/...`) and
Gemini (`/v1beta/models/...`), plus `GET /files/<name>` for URL answers.
Answers are chosen by words in the prompt. Every request is appended to the
log as one JSON line (method, path, the headers that carry keys, and the
parsed JSON or multipart body, file parts as size + SHA-256). Deleted with
src/ in phase 6 together with the Node peer, unless the fixture keeps it.
"""
import base64, hashlib, json, re, sys
from email.parser import BytesParser
from email.policy import HTTP
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PNG = "iVBORw0KGgoAAAANSUhEUgAAAB4AAAAUCAIAAAAVyRqTAAAACXBIWXMAAAPoAAAD6AG1e1JrAAAAKElEQVQ4jWNgWMVAK8QwajTDaIAwjKaQVaNZhmG0DGEYLVRXDalaBgCsNI6A9GegowAAAABJRU5ErkJggg=="
JPEG = "/9j/2wBDAAYEBQYFBAYGBQYHBwYIChAKCgkJChQODwwQFxQYGBcUFhYaHSUfGhsjHBYWICwgIyYnKSopGR8tMC0oMCUoKSj/2wBDAQcHBwoIChMKChMoGhYaKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCj/wAARCAAFAAcDASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAb/xAAUEAEAAAAAAAAAAAAAAAAAAAAA/8QAFQEBAQAAAAAAAAAAAAAAAAAABQf/xAAUEQEAAAAAAAAAAAAAAAAAAAAA/9oADAMBAAIRAxEAPwCWAAqu/9k="
WEBP = "UklGRjoAAABXRUJQVlA4IC4AAACQAQCdASoHAAUAAUAmJaACdLoAA5gA/u7/n/wF090Yt/+4OP+wcf9g4/dMAAAA"
GIF = "R0lGODlhBwAFAIAAAExpccwzMyH5BAUAAAAALAAAAAAHAAUAAAIFjI+puwUAOw=="

port_file, log_file = sys.argv[1], sys.argv[2]
seen = {}


def image_for(prompt):
    for word, data in (("jpeg", JPEG), ("webp", WEBP), ("gif", GIF)):
        if word in prompt:
            return data
    return PNG


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, status, body, ctype="application/json", headers=()):
        raw = body if isinstance(body, bytes) else (json.dumps(body) if ctype == "application/json" else body).encode()
        self.send_response(status)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(raw)))
        for k, v in headers:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(raw)

    def base(self):
        return "http://127.0.0.1:%d" % self.server.server_address[1]

    def do_GET(self):
        with open(log_file, "a") as f:
            f.write(json.dumps({"method": "GET", "path": self.path}) + "\n")
        name = self.path.rsplit("/", 1)[-1]
        if name == "a.png":
            self.reply(200, base64.b64decode(PNG), "image/png")
        elif name == "c.jpg":
            self.reply(200, base64.b64decode(JPEG), "image/jpeg")
        else:
            self.reply(200, b"not an image", "text/plain")

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length", 0)))
        entry = {"method": "POST", "path": self.path, "headers": {k: self.headers[k] for k in ("authorization", "x-goog-api-key", "http-referer", "x-openrouter-title") if self.headers.get(k)}}
        ctype = self.headers.get("content-type", "")
        fields = {}
        if ctype.startswith("multipart/form-data"):
            msg = BytesParser(policy=HTTP).parsebytes(b"content-type: " + ctype.encode() + b"\r\n\r\n" + raw)
            form = []
            for part in msg.iter_parts():
                name = part.get_param("name", header="content-disposition")
                data = part.get_payload(decode=True)
                filename = part.get_filename()
                if filename is None:
                    fields[name] = data.decode()
                    form.append({"name": name, "value": data.decode()})
                else:
                    form.append({"name": name, "filename": filename, "type": part.get_content_type(), "size": len(data), "sha256": hashlib.sha256(data).hexdigest()})
            entry["form"] = form
        else:
            fields = json.loads(raw or b"{}")
            entry["json"] = fields
        with open(log_file, "a") as f:
            f.write(json.dumps(entry) + "\n")
        path = self.path
        if path.endswith("/images/generations") or path.endswith("/images/edits"):
            return self.openai(fields)
        if path.endswith("/chat/completions"):
            return self.chat(fields)
        if path.endswith(":predict"):
            return self.predict(fields)
        if path.endswith(":generateContent"):
            return self.generate_content(fields)
        self.reply(404, {"error": {"message": "no route " + path}})

    def openai(self, body):
        prompt = body.get("prompt", "")
        n = int(body.get("n", 1))
        if "fail400" in prompt:
            return self.reply(400, {"error": {"message": "Your prompt was rejected", "type": "invalid_request_error"}})
        if "failtext" in prompt:
            return self.reply(502, "upstream down", "text/plain")
        if "retry" in prompt and not seen.get(prompt):
            seen[prompt] = True
            return self.reply(500, {"error": {"message": "try again"}}, headers=[("retry-after-ms", "5")])
        if "empty" in prompt:
            return self.reply(200, {"data": []})
        if "url" in prompt:
            other = "http://127.0.0.2:%d" % self.server.server_address[1]
            return self.reply(200, {"data": [{"url": self.base() + "/files/a.png"}, {"url": other + "/files/b.png"}, {"url": self.base() + "/files/notimage"}, {"url": self.base() + "/files/c.jpg"}]})
        data = [{"b64_json": image_for(prompt)} for _ in range(n)]
        if "revise" in prompt:
            data[0]["revised_prompt"] = "revised: " + prompt
        self.reply(200, {"created": 1, "data": data})

    def chat(self, body):
        content = body["messages"][0]["content"]
        prompt = content[0]["text"]
        if "fail400" in prompt:
            return self.reply(400, {"error": {"message": "No endpoints found", "code": 400}})
        message = {"role": "assistant", "content": "  chat says hi  " if "talk" in prompt else ""}
        if "empty" not in prompt:
            message["images"] = [{"type": "image_url", "image_url": {"url": "data:image/png;base64," + PNG}}, {"image_url": {"url": "https://not-a-data-url"}}]
        answer = {"choices": [{"message": message}]}
        if "nocost" not in prompt:
            answer["usage"] = {"cost": 0.0125}
        self.reply(200, answer)

    def predict(self, body):
        prompt = body["instances"][0]["prompt"]
        if "fail400" in prompt:
            return self.reply(400, {"error": {"message": "Imagen refused", "status": "INVALID_ARGUMENT"}})
        if "failcode" in prompt:
            return self.reply(503, {"error": {"code": 503}})
        if "filtered" in prompt:
            return self.reply(200, {"predictions": [{"raiFilteredReason": "x"}]})
        n = body["parameters"]["sampleCount"]
        self.reply(200, {"predictions": [{"bytesBase64Encoded": image_for(prompt), "mimeType": "image/png"} for _ in range(n)]})

    def generate_content(self, body):
        prompt = body["contents"][0]["parts"][0]["text"]
        shaped = "imageConfig" in body.get("generationConfig", {})
        if "noshape" in prompt and shaped:
            return self.reply(400, {"error": {"message": "imageConfig is not supported for this model"}})
        if "fail400" in prompt:
            return self.reply(400, {"error": {"message": "Gemini refused"}})
        if "filtered" in prompt:
            return self.reply(200, {"candidates": [{"content": {"parts": [{"text": "I cannot draw that"}]}}]})
        parts = [{"text": "  gemini text  "}, {"inlineData": {"mimeType": "image/jpeg", "data": JPEG}}]
        if "snake" in prompt:
            parts = [{"inline_data": {"mime_type": "image/webp", "data": WEBP}}]
        self.reply(200, {"candidates": [{"content": {"parts": parts}}]})


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(port_file, "w") as f:
    f.write(str(server.server_address[1]))
server.serve_forever()
