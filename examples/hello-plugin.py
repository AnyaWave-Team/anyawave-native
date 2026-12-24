#!/usr/bin/env python3
"""A small AnyaWave remote plugin (protocol aw-plugin/1), standard library only. See docs/plugin-protocol.md.

    python3 examples/hello-plugin.py          # listens on 127.0.0.1:9100
    AW_REMOTE_PLUGINS='{"name":"hello","url":"http://127.0.0.1:9100","token":"change-me",
                        "prefixes":["hello:"],"events":["TrackStart","TrackEnd"]}'   # for the server

Then load "hello:some song". The token here (HELLO_TOKEN) must be the same as in the manifest.
"""
import hmac
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOKEN = os.environ.get("HELLO_TOKEN", "change-me")
MAX_BODY = 1_000_000
events_seen = 0


class Handler(BaseHTTPRequestHandler):
    timeout = 10

    def reply(self, status, body=None):
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        if not 0 <= n <= MAX_BODY:
            raise ValueError("body too large")
        return json.loads(self.rfile.read(n) or b"{}")

    def allowed(self):
        got = self.headers.get("Authorization", "")
        return hmac.compare_digest(got.encode(), TOKEN.encode())

    def do_GET(self):
        if not self.allowed():
            return self.reply(401, {"error": "bad token"})
        if self.path == "/rest/status":
            return self.reply(200, {"events": events_seen})
        self.reply(404, {"error": "not found"})

    def do_POST(self):
        global events_seen
        if not self.allowed():
            return self.reply(401, {"error": "bad token"})
        try:
            data = self.body()
        except ValueError:
            return self.reply(400, {"error": "bad body"})
        if self.path == "/load":
            query = data.get("identifier", "").removeprefix("hello:").strip()
            if not query:
                return self.reply(200, {"type": "empty"})
            # no "audioUrl": the server finds the audio from title / author when the track is played
            return self.reply(200, {"type": "track", "track": {"title": query, "author": "hello plugin"}})
        if self.path == "/events":
            events_seen += 1
            print(data.get("event", {}).get("type"), flush=True)
            return self.reply(204)
        self.reply(404, {"error": "not found"})


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", int(os.environ.get("HELLO_PORT", "9100"))), Handler).serve_forever()
