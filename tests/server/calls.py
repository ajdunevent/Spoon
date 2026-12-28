#!/usr/bin/env python3
"""Gives out tokens for a LiveKit server in development mode, to users that
the Synapse at SPOON_TEST_SERVER vouches for: what lk-jwt-service does.

    calls.py PORT LIVEKIT_URL
"""

import base64
import hashlib
import hmac
import json
import os
import sys
import time
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port, livekit = int(sys.argv[1]), sys.argv[2]
synapse = os.environ["SPOON_TEST_SERVER"]


def part(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def token(identity, room):
    now = int(time.time())
    head = part(json.dumps({"alg": "HS256", "typ": "JWT"}).encode())
    body = part(json.dumps({
        "iss": "devkey", "sub": identity, "nbf": now - 10, "exp": now + 3600,
        "video": {"room": room, "roomJoin": True, "canPublish": True, "canSubscribe": True},
    }).encode())
    sign = hmac.new(b"secret", f"{head}.{body}".encode(), hashlib.sha256).digest()
    return f"{head}.{body}.{part(sign)}"


class Handler(BaseHTTPRequestHandler):
    def answer(self, status, body):
        body = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Access-Control-Allow-Headers", "*")
        self.end_headers()
        self.wfile.write(body)

    def do_OPTIONS(self):
        self.answer(200, {})

    def do_POST(self):
        asked = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path != "/sfu/get":
            return self.answer(404, {"errcode": "M_NOT_FOUND"})
        vouched = urllib.parse.quote(asked["openid_token"]["access_token"])
        url = f"{synapse}/_matrix/federation/v1/openid/userinfo?access_token={vouched}"
        try:
            with urllib.request.urlopen(url) as answer:
                user = json.load(answer)["sub"]
        except OSError as e:
            return self.answer(403, {"errcode": "M_FORBIDDEN", "error": str(e)})
        room = part(hashlib.sha256(asked["room"].encode()).digest())
        self.answer(200, {"url": livekit, "jwt": token(f"{user}:{asked['device_id']}", room)})

    def log_message(self, *args):
        pass


ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
