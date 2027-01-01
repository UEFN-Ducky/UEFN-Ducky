"""The launcher's UI port routes a ported panel method to the Rust backend, and the answer
that comes back is Python's.

The port is `native_launcher/crates/server/examples/ui_port.rs` (build it with
``cargo build -p server --example ui_port``, or point DUCKY_UI_PORT_EXE at one). Python
answers behind it from a small HTTP server in this process that tags its replies, so a
reply without the tag came from Rust.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import threading
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest

from .parity_harness import PythonBackend, plain

_REPO = Path(__file__).resolve().parents[3]
_EXE = "ui_port.exe" if sys.platform == "win32" else "ui_port"
_TAG = "X-Answered-By"

# Read-only calls across the areas: logs, chats, plans, profiles, changes, plugins, setup,
# remote, media, tasks, templates, the question broker.
SAMPLES: list[tuple[str, tuple[Any, ...]]] = [
    ("get_errors", ()),
    ("get_log_counts", ()),
    ("list_generated_images", ()),
    ("list_recent_projects", ()),
    ("starter_setup_status", ()),
    ("get_log", ()),
    ("list_plans", ()),
    ("list_plan_templates", ()),
    ("list_media_makers", ()),
    ("list_tasks", ()),
    ("list_folders", ()),
    ("list_conversations", ()),
    ("list_workflows", ()),
    ("list_agent_profiles", ()),
    ("list_custom_verse_templates", ()),
    ("list_saved_agent_permissions", ()),
    ("get_appearance", ()),
    ("list_workspace_roots", ()),
    ("ui_rpc_pending_questions", ()),
]
# Python's bodies are gone (Rust serves them alone): Rust must answer, Python must not.
RUST_ONLY = {"list_folders", "list_conversations", "list_agent_profiles", "list_custom_verse_templates", "list_saved_agent_permissions",
             "ui_rpc_pending_questions"}


def _ui_port_exe() -> Path | None:
    pinned = os.environ.get("DUCKY_UI_PORT_EXE")
    if pinned:
        return Path(pinned) if Path(pinned).is_file() else None
    built = [p for p in (_REPO / "native_launcher" / "target").glob(f"*/examples/{_EXE}") if p.is_file()]
    return max(built, key=lambda p: p.stat().st_mtime, default=None)


def _python_server(python: PythonBackend) -> ThreadingHTTPServer:
    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:  # noqa: N802 - http.server's name
            method = self.path.split("/__panel_api/", 1)[-1]
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
            status, reply = python.call(method, *body.get("args", []))
            raw = json.dumps(plain(reply)).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header(_TAG, "python")
            self.end_headers()
            self.wfile.write(raw)

        def log_message(self, *_a: Any) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


@pytest.fixture
def ui_port(rust_store, python, tmp_path):
    exe = _ui_port_exe()
    if exe is None:
        pytest.skip("ui_port is not built: run `cargo build -p server --example ui_port` in native_launcher/")
    py_server = _python_server(python)
    proc = subprocess.Popen([str(exe), str(tmp_path)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    assert proc.stdin is not None and proc.stdout is not None
    addr = json.loads(proc.stdout.readline())["addr"]
    for line in (f"python http://127.0.0.1:{py_server.server_address[1]}", f"rust {rust_store.origin}"):
        proc.stdin.write(line + "\n")
        proc.stdin.flush()
        assert proc.stdout.readline().strip() == "ok"
    yield f"http://{addr}"
    proc.stdin.close()
    proc.wait(timeout=10)
    proc.stdout.close()
    py_server.shutdown()
    py_server.server_close()


def _call(origin: str, method: str, args: tuple[Any, ...]) -> tuple[int, Any, str | None]:
    req = urllib.request.Request(
        f"{origin}/__panel_api/{method}",
        data=json.dumps({"args": list(args)}).encode(),
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.status, json.loads(resp.read() or b"null"), resp.headers.get(_TAG)
    except urllib.error.HTTPError as err:
        return err.code, json.loads(err.read() or b"null"), err.headers.get(_TAG)


@pytest.mark.parametrize("method,args", SAMPLES, ids=[m for m, _ in SAMPLES])
def test_a_ported_method_is_answered_by_rust_as_python_would(ui_port, python, method, args) -> None:
    status, reply, tag = _call(ui_port, method, args)
    assert tag is None, f"{method} went to Python"
    theirs = plain(python.call(method, *args))
    if method in RUST_ONLY:
        assert theirs[0] == 404, f"{method} is back in Python: compare it again"
        assert status == 200 and isinstance(reply, dict), (method, status, reply)
        return
    assert [status, reply] == theirs, method


def served_over_http(rust_store) -> list[str]:
    """The methods Rust answers a panel call for: all but the window-only ones, which it
    refuses over HTTP and so stay on Python."""
    status, reaches = rust_store.request("/__rs/api/methods")
    assert status == 200, reaches
    return sorted(name for name, reach in reaches.items() if reach != "window")


def test_the_routing_list_is_every_method_rust_serves(rust_store) -> None:
    """`server/src/rust_methods.txt` routes; out of step, a ported method stays on Python
    (or a window-only one breaks). Rewrite it with DUCKY_BLESS_ROUTES=1."""
    listed_file = _REPO / "native_launcher" / "crates" / "server" / "src" / "rust_methods.txt"
    want = served_over_http(rust_store)
    if os.environ.get("DUCKY_BLESS_ROUTES"):
        listed_file.write_text("\n".join(want) + "\n", encoding="utf-8", newline="\n")
    listed = [line.strip() for line in listed_file.read_text(encoding="utf-8").splitlines() if line.strip()]
    assert listed == want, (
        f"rust_methods.txt is stale: missing {sorted(set(want) - set(listed))}, not served {sorted(set(listed) - set(want))}"
    )


def test_an_unported_method_still_reaches_python(ui_port) -> None:
    # Not in rust_methods.txt (the server's own test keeps the list honest): Python answers.
    _status, _reply, tag = _call(ui_port, "no_such_method_anywhere", ())
    assert tag == "python"
