"""Plugins with background work nobody calls (a bot gateway, a heartbeat, a watcher) keep the
plugin host running: the Rust side stops a host idle 10 minutes (``Sidecar::stop_if_idle``)
unless its ``status`` says ``busy`` (``sidecar._status``).

A plugin holds the host with ``api.keep_alive`` or ``"background": true``, and without either:
any live thread whose target is plugin code, and any unfinished asyncio task on a loop the host
runs whose coroutine is plugin code, holds it too (so released plugins need no change)."""

from __future__ import annotations

import os
import re
import sys
import threading
import weakref
from typing import Any

_LOCK = threading.Lock()
_HELD: dict[str, str] = {}  # plugin id -> why
_PACKAGES: dict[str, str] = {}  # backend module name -> plugin id
_ROOTS: dict[str, str] = {}  # plugin folder (normcase, with a trailing separator) -> plugin id
_LOOPS: "weakref.WeakSet[Any]" = weakref.WeakSet()  # loops the host runs plugin work on
_COMPILED = re.compile(r"_v\d+$")  # loader.compiled_module_name


def hold(plugin_id: str, reason: str) -> None:
    with _LOCK:
        _HELD[plugin_id] = reason or "background work"


def release(plugin_id: str) -> None:
    with _LOCK:
        _HELD.pop(plugin_id, None)


def note_plugin(plugin_id: str, module: str, root: Any) -> None:
    """``loader._load_one``: whose code ``module`` (and files under ``root``) are."""
    with _LOCK:
        _PACKAGES[module] = plugin_id
        _ROOTS[os.path.join(os.path.normcase(os.path.abspath(str(root))), "")] = plugin_id


def watch_loop(loop: Any) -> None:
    """A loop the host runs plugin work on: its plugin tasks hold the host."""
    _LOOPS.add(loop)


def _owner(module: str, filename: str) -> str:
    top = _COMPILED.sub("", (module or "").split(".")[0])
    if top in _PACKAGES:
        return _PACKAGES[top]
    path = os.path.normcase(os.path.abspath(filename)) if filename else ""
    return next((pid for root, pid in _ROOTS.items() if path.startswith(root)), "")


def _code_owner(fn: Any) -> str:
    while hasattr(fn, "func"):  # functools.partial
        fn = fn.func
    fn = getattr(fn, "__func__", fn)  # a bound method
    code = getattr(fn, "__code__", None)
    return _owner(getattr(fn, "__module__", "") or "", getattr(code, "co_filename", "") or "")


def _thread_holds() -> list[dict[str, str]]:
    rows = []
    for thread in threading.enumerate():
        target = getattr(thread, "_target", None) or (type(thread).run if type(thread).run is not threading.Thread.run else None)
        pid = _code_owner(target) if target is not None else ""
        if pid and thread.is_alive():
            rows.append({"plugin": pid, "reason": f"thread {thread.name}"})
    return rows


def _task_holds() -> list[dict[str, str]]:
    import asyncio

    loops = set(_LOOPS)
    server = sys.modules.get("backend.bridge.shared_mcp")
    if getattr(server, "_loop", None) is not None:
        loops.add(server._loop)
    rows = []
    for loop in loops:
        if loop.is_closed():
            continue
        try:
            tasks = list(asyncio.all_tasks(loop))
        except RuntimeError:  # the loop's thread changed its task set meanwhile: next check
            continue
        for task in tasks:
            code = getattr(task.get_coro(), "cr_code", None)
            pid = _owner(getattr(task.get_coro(), "__module__", "") or "", getattr(code, "co_filename", "") or "") if code else ""
            if pid and not task.done():
                rows.append({"plugin": pid, "reason": f"task {task.get_name()}"})
    return rows


def holders() -> list[dict[str, str]]:
    """Who keeps the host running now: plugins' holds, their live threads and tasks, and the
    Python workflow scheduler. ponytail: a thread pool's workers aren't traced to a plugin."""
    with _LOCK:
        rows = [{"plugin": pid, "reason": why} for pid, why in sorted(_HELD.items())]
    rows += _thread_holds() + _task_holds()
    scheduler = sys.modules.get("backend.automations.scheduler")
    thread = getattr(scheduler, "_THREAD", None)
    if thread is not None and thread.is_alive():
        rows.append({"plugin": "", "reason": "workflow schedules"})
    return rows
