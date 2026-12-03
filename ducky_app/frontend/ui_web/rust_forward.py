"""The Python window (Mac, Linux, and Windows' fallback window) hands the panel methods
Ducky-Backend serves to Ducky-Backend, as the Windows launcher's UI port does.

:func:`start` runs Ducky-Backend beside this app with the same app data and reads its hello
line; :func:`install` puts a forwarder on the PanelApi for each of its methods. A method is
forwarded when the launcher's port would route it to Rust: ``rust_methods.txt`` plus the
``/__panel_api/`` entries of ``RUST_PATHS`` (``native_launcher/crates/server/src``), less the
turn and update calls when ``DUCKY_AGENT_RUNNER`` / ``DUCKY_UPDATER`` say ``python``.
Window-only methods (Reach::Window, never served over HTTP) stay on Python.

The events those methods publish (streamed text, tool cards, plan ticks, questions) reach
this page through :func:`relay_events`: it long-polls Ducky-Backend's ``/__panel_events``
and hands each one to this process's page push, as Python's own ``/__panel_event`` does.

ponytail: a question a Python tool asks (Python's ``/__panel_rpc``) is answered through the
forwarded ``ui_rpc_respond``, which only Ducky-Backend's broker knows; Rust-run turns ask
Rust's broker, so those come through. Split ``ui_rpc_respond`` by request id if Python
tools still ask questions here.
"""

from __future__ import annotations

import atexit
import json
import os
import re
import subprocess
import threading
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Callable

NATIVE_CHILD_ENV = "UEFN_DUCKY_NATIVE_CHILD"
_HERE = Path(__file__).resolve().parent
# The build ships the two route files here (build/unified.spec); a source checkout reads them in place.
_BUNDLED = _HERE / "rust_routes"
_SOURCE = _HERE.parents[2] / "native_launcher" / "crates" / "server" / "src"
_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))

_lock = threading.Lock()
_origin = ""
_names: frozenset[str] = frozenset()
_proc: subprocess.Popen[str] | None = None
_relay_stop = threading.Event()
# A long poll waits up to 20 s (push.rs POLL_WAIT); a dead connection gives up after this.
_POLL_TIMEOUT_S = 60


def _const(text: str, name: str) -> list[str]:
    """The ``/__panel_api/<method>`` entries of the Rust ``const <name>: &[&str]`` list."""
    m = re.search(rf"pub const {name}: &\[&str\] = &\[(.*?)\];", text, re.S)
    return re.findall(r'"/__panel_api/(\w+)"', m.group(1)) if m else []


def _python_runs(var: str) -> bool:
    return os.environ.get(var, "").strip().lower() == "python"


def method_names(folder: Path, window_methods: Any = ()) -> frozenset[str]:
    """The panel methods the launcher's port sends to Ducky-Backend, from its route files."""
    lib = (folder / "lib.rs").read_text(encoding="utf-8")
    names = set(
        (folder / "rust_methods.txt").read_text(encoding="utf-8").split()
    ) | set(_const(lib, "RUST_PATHS"))
    if _python_runs("DUCKY_AGENT_RUNNER"):
        names -= set(_const(lib, "TURN_PATHS"))
    if _python_runs("DUCKY_UPDATER"):
        names -= set(_const(lib, "UPDATE_PATHS"))
    return frozenset(names - set(window_methods))


def routes_folder() -> Path:
    return _BUNDLED if (_BUNDLED / "rust_methods.txt").is_file() else _SOURCE


def use(origin: str, names: frozenset[str]) -> None:
    """Forward ``names`` to the backend at ``origin`` (``""``: forward nothing)."""
    global _origin, _names
    with _lock:
        _origin, _names = origin.rstrip("/"), names if origin else frozenset()


def serves(name: str) -> bool:
    return name in _names


def start() -> bool:
    """Start Ducky-Backend for this window; True when its methods are forwarded. Never under
    the Windows launcher (it runs its own and routes the page itself), and only where an
    installed app or ``DUCKY_BACKEND_EXE`` has one."""
    global _proc
    if os.environ.get(NATIVE_CHILD_ENV) == "1":
        return False
    with _lock:
        if _proc is not None:
            return bool(_origin)
    from backend.store.db import rust_migrator

    exe = rust_migrator()
    if exe is None:
        return False
    try:
        proc = subprocess.Popen(
            [str(exe)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            text=True, encoding="utf-8", errors="replace", creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )  # fmt: skip
    except OSError:
        return False
    try:
        # ponytail: waits for the hello with no limit; the backend says it right after it binds.
        hello = json.loads(proc.stdout.readline() or "{}") if proc.stdout else {}
        names = method_names(routes_folder(), hello.get("window_methods") or ())
    except (OSError, ValueError):
        hello, names = {}, frozenset()
    if hello.get("t") != "hello" or not hello.get("origin") or not names:
        proc.kill()
        return False
    with _lock:
        _proc = proc
    # Its stdout answers stdin calls (none are sent): read it so the pipe never fills.
    threading.Thread(
        target=lambda: proc.stdout and proc.stdout.read(),
        daemon=True,
        name="ducky-backend-out",
    ).start()
    atexit.register(stop)
    use(str(hello["origin"]), names)
    _relay_stop.clear()
    threading.Thread(
        target=relay_events,
        args=(str(hello["origin"]),),
        daemon=True,
        name="ducky-backend-events",
    ).start()
    return True


def _page_push() -> Callable[[dict[str, Any]], Any] | None:
    from frontend.ui_web.agent_turns.push import get_panel_push

    return get_panel_push()


def relay_events(
    origin: str,
    push: Callable[[], Callable[[dict[str, Any]], Any] | None] = _page_push,
    stop: threading.Event = _relay_stop,
    backoff_s: float = 1.0,
) -> None:
    """Ducky-Backend's events, in order, onto this process's page push until ``stop``.
    A dropped poll is tried again after ``backoff_s``; a backend whose numbers went back
    (it restarted) is read from its start."""
    since = 0
    while not stop.is_set():
        sink = push()
        if sink is None:  # the page's push is not up yet: read nothing until it is
            stop.wait(backoff_s)
            continue
        try:
            with _OPENER.open(
                f"{origin.rstrip('/')}/__panel_events?since={since}",
                timeout=_POLL_TIMEOUT_S,
            ) as resp:
                page = json.loads(resp.read() or b"{}")
            cursor = int(page.get("cursor") or 0)
        except (OSError, ValueError, TypeError):
            stop.wait(backoff_s)
            continue
        if cursor < since:
            since = 0
            continue
        since = cursor
        for event in page.get("events") or []:
            if isinstance(event, dict) and not stop.is_set():
                sink(event)


def stop() -> None:
    """Close Ducky-Backend's stdin: it ends on its own."""
    global _proc
    with _lock:
        proc, _proc = _proc, None
    _relay_stop.set()
    use("", frozenset())
    if proc is None:
        return
    try:
        if proc.stdin:
            proc.stdin.close()
        proc.wait(timeout=5)
    except (OSError, subprocess.TimeoutExpired):
        proc.kill()


def call(name: str, args: Any) -> Any:
    """One panel call answered by Ducky-Backend: its ``result``; raises when it refused."""
    body = json.dumps({"args": args if args is not None else []}).encode("utf-8")
    req = urllib.request.Request(
        f"{_origin}/__panel_api/{name}",
        data=body,
        method="POST",
        headers={"Content-Type": "application/json"},
    )
    try:
        with _OPENER.open(req) as resp:
            reply = json.loads(resp.read() or b"{}")
    except urllib.error.HTTPError as exc:
        try:
            reply = json.loads(exc.read() or b"{}")
        except ValueError:
            reply = {"ok": False, "error": f"HTTP {exc.code}"}
    if not reply.get("ok"):
        raise RuntimeError(str(reply.get("error") or f"{name} failed"))
    return reply.get("result")


def _forwarder(name: str) -> Any:
    def forward(*args: Any) -> Any:
        return call(name, list(args))

    forward.__name__ = forward.__qualname__ = name
    return forward


def install(api: Any) -> None:
    """Each forwarded method on ``api`` answers from Ducky-Backend (pywebview exposes them)."""
    for name in _names:
        setattr(api, name, _forwarder(name))
