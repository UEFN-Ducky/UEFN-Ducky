"""The fixture's database: orders in SQLite on the named volume, served on the private network.

`db.py --seed FILE` loads (or restores) orders into the volume and exits. Stdlib only, so it
runs on the plain and the shell-free (distroless) image alike.
"""
import hashlib
import json
import os
import sqlite3
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DB = os.environ.get("DB_PATH", "/data/orders.db")


def conn():
    c = sqlite3.connect(DB)
    c.execute("CREATE TABLE IF NOT EXISTS orders (id INTEGER PRIMARY KEY, item TEXT NOT NULL, qty INTEGER NOT NULL, unit_cents INTEGER NOT NULL)")
    return c


def data_hash(c):
    # The lines support.rs `data_hash` hashes: "id|item|qty|unit_cents\n", ordered by id.
    h = hashlib.sha256()
    for row in c.execute("SELECT id, item, qty, unit_cents FROM orders ORDER BY id"):
        h.update(("%d|%s|%d|%d\n" % row).encode())
    return "sha256:" + h.hexdigest()


class H(BaseHTTPRequestHandler):
    def reply(self, code, body):
        raw = json.dumps(body, sort_keys=True).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        with conn() as c:
            if self.path == "/healthz":
                return self.reply(200, {"ok": True})
            if self.path == "/hash":
                return self.reply(200, {"hash": data_hash(c)})
            if self.path.startswith("/orders/") and self.path[8:].isdigit():
                row = c.execute("SELECT id, item, qty, unit_cents FROM orders WHERE id = ?", (int(self.path[8:]),)).fetchone()
                if row is not None:
                    return self.reply(200, dict(zip(("id", "item", "qty", "unit_cents"), row)))
        self.reply(404, {"error": "not found"})

    def log_message(self, *_):
        pass


if __name__ == "__main__":
    if sys.argv[1:2] == ["--seed"]:
        with open(sys.argv[2]) as f, conn() as c:
            c.executemany("INSERT OR REPLACE INTO orders VALUES (:id, :item, :qty, :unit_cents)", json.load(f))
            print(data_hash(c))
    else:
        ThreadingHTTPServer(("0.0.0.0", 7000), H).serve_forever()
