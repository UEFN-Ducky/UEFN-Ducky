"""The fixture's API: reads orders from `db` by its private service name.

API_VERSION=2 is the second version (compose.api-v2.yaml); FAIL_HEALTH=1 the failing health
variant (compose.unhealthy.yaml). The order body is support.rs `order_json`: sorted, compact.
"""
import json
import os
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DB = os.environ.get("DB_URL", "http://db:7000")
VERSION = int(os.environ.get("API_VERSION", "1"))
FAIL = os.environ.get("FAIL_HEALTH") == "1"


def db_get(path):
    with urllib.request.urlopen(DB + path, timeout=5) as r:
        return json.loads(r.read())


def order(row):
    out = {"api": VERSION, "id": row["id"], "item": row["item"], "qty": row["qty"], "total_cents": row["qty"] * row["unit_cents"]}
    if VERSION >= 2:
        out["currency"] = "USD"
    return out


class H(BaseHTTPRequestHandler):
    def reply(self, code, body):
        raw = json.dumps(body, sort_keys=True, separators=(",", ":")).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        try:
            if self.path == "/healthz":
                return self.reply(500 if FAIL else 200, {"ok": not FAIL})
            if self.path == "/ready":
                return self.reply(200, {"api": VERSION, "data": db_get("/hash")["hash"], "ready": True})
            if self.path.startswith("/orders/"):
                return self.reply(200, order(db_get(self.path)))
        except Exception as e:  # db down or no such order: answer, never hang
            return self.reply(503, {"error": str(e)})
        self.reply(404, {"error": "not found"})

    def log_message(self, *_):
        pass


if __name__ == "__main__":
    ThreadingHTTPServer(("0.0.0.0", 8080), H).serve_forever()
