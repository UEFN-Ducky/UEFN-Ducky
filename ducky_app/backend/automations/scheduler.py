"""Panel-process cron/interval loop for workflows. No-ops when the panel is not running.

A shared workflow fires only on PCs where someone switched on "Run on this PC".
"""

from __future__ import annotations

import logging
import os
import threading
import time
from datetime import datetime

from backend.automations import shared
from backend.automations.runner import is_running, run_workflow
from backend.automations.store import all_workflows, runs_here

_log = logging.getLogger("automations")
_LOCK = threading.Lock()
_THREAD: threading.Thread | None = None
_STOP = threading.Event()
_TICK_S = 15.0
_RUNNING: dict[str, threading.Thread] = {}


def start_scheduler() -> None:
    global _THREAD
    with _LOCK:
        if _THREAD is not None and _THREAD.is_alive():
            return
        _STOP.clear()
        _THREAD = threading.Thread(target=_loop, daemon=True, name="workflow-scheduler")
        _THREAD.start()


def python_schedules(named: str | None) -> bool:
    """Python's scheduler only when ``DUCKY_WORKFLOW_SCHEDULER=python``: the Rust backend's
    runs by default (``lib.rs::rust_schedules``), and two would start each workflow twice."""
    return (named or "").strip() == "python"


def start_scheduler_if_named() -> None:
    """The app-start hook: :func:`start_scheduler` when this backend is the named one."""
    if python_schedules(os.environ.get("DUCKY_WORKFLOW_SCHEDULER")):
        start_scheduler()


def stop_scheduler() -> None:
    _STOP.set()


def cron_due(expr: str, now: datetime, last_run: float) -> bool:
    parts = (expr or "").split()
    if len(parts) != 5:
        return False
    if last_run and int(now.timestamp()) // 60 == int(last_run) // 60:
        return False
    minute, hour, dom, month, dow = parts
    py_dow = (now.weekday() + 1) % 7  # cron 0 = Sunday
    if dom.strip() != "*" and dow.strip() != "*":
        # Standard cron: with both day fields set, either day may match ("1 * 1" = the 1st and Mondays).
        day = _field_match(dom, now.day) or _field_match(dow, py_dow)
    else:
        day = _field_match(dom, now.day) and _field_match(dow, py_dow)
    return _field_match(minute, now.minute) and _field_match(hour, now.hour) and day and _field_match(month, now.month)


def interval_due(seconds: float, last_run: float, now: float) -> bool:
    if seconds <= 0:
        return False
    if last_run <= 0:
        return True
    return (now - last_run) >= seconds


def due_within(seconds: float, now: float | None = None) -> list[str]:
    """Names of workflows whose schedule starts them on this PC within ``seconds``."""
    now = time.time() if now is None else now
    names: list[str] = []
    for wf in all_workflows():
        if not wf.get("enabled") or not runs_here(wf):
            continue
        last = float(wf.get("last_run") or 0.0)
        for node in (wf.get("graph") or {}).get("nodes") or []:
            if not isinstance(node, dict) or str(node.get("type") or "") != "start.cron":
                continue
            cfg = node.get("config") if isinstance(node.get("config"), dict) else {}
            interval = float(cfg.get("interval_seconds") or 0)
            cron = str(cfg.get("cron") or "").strip()
            soon = False
            if interval > 0:
                soon = (last + interval if last > 0 else now) - now <= seconds
            elif cron:
                soon = any(
                    cron_due(cron, datetime.fromtimestamp(now + step * 60), last)
                    for step in range(int(seconds // 60) + 1)
                )
            if soon:
                names.append(str(wf.get("name") or wf.get("id") or "a workflow"))
            break
    return names


def _loop() -> None:
    while not _STOP.wait(_TICK_S):
        try:
            _tick()
        except Exception:
            _log.exception("workflow scheduler tick failed")


def _start(wid: str, starter_id: str) -> threading.Thread | None:
    """A due workflow runs on its own thread, so a long one (an hour-long daily play
    test) never holds up the others; one that is still running isn't started again."""
    alive = _RUNNING.get(wid)
    if (alive is not None and alive.is_alive()) or is_running(wid):
        return None
    thread = threading.Thread(target=_run, args=(wid, starter_id), daemon=True, name=f"workflow-{wid[:12]}")
    _RUNNING[wid] = thread
    thread.start()
    return thread


def _run(wid: str, starter_id: str) -> None:
    try:
        run_workflow(wid, starter_id=starter_id)
    except Exception:
        _log.exception("scheduled workflow %s failed", wid)


def _tick() -> list[threading.Thread]:
    """Start every workflow whose schedule is due; returns the runs it started."""
    started: list[threading.Thread] = []
    now = time.time()
    now_dt = datetime.now()
    workflows = all_workflows()
    shared.background(workflows, now)
    for wf in workflows:
        try:
            thread = _due_start(wf, now, now_dt)
        except Exception:  # one bad workflow (a broken config value) never stops the others
            _log.exception("schedule check failed for workflow %s", wf.get("id"))
            continue
        if thread is not None:
            started.append(thread)
    return started


def _due_start(wf: dict, now: float, now_dt: datetime) -> threading.Thread | None:
    """Start ``wf`` when one of its schedules is due; the run's thread, else None."""
    if not wf.get("enabled") or not runs_here(wf):
        return None
    last = float(wf.get("last_run") or 0.0)
    for node in (wf.get("graph") or {}).get("nodes") or []:
        if not isinstance(node, dict) or str(node.get("type") or "") != "start.cron":
            continue
        cfg = node.get("config") if isinstance(node.get("config"), dict) else {}
        interval = float(cfg.get("interval_seconds") or 0)
        cron = str(cfg.get("cron") or "").strip()
        due = False
        if interval > 0:
            due = interval_due(interval, last, now)
        elif cron:
            due = cron_due(cron, now_dt, last)
        if due:
            return _start(str(wf["id"]), str(node.get("id") or ""))
    return None


def _field_match(pat: str, value: int) -> bool:
    token = (pat or "").strip()
    if token == "*":
        return True
    if token.startswith("*/"):
        try:
            step = int(token[2:])
        except ValueError:
            return False
        return step > 0 and value % step == 0
    if "," in token:
        return any(_field_match(p, value) for p in token.split(","))
    if "-" in token:
        a, _, b = token.partition("-")
        try:
            return int(a) <= value <= int(b)
        except ValueError:
            return False
    try:
        return int(token) == value
    except ValueError:
        return False
