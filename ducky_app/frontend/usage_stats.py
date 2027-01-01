"""Anonymous usage stats: counts of what the plugin host does and what fails.

Every event is checked against :mod:`frontend.usage_events` (names and enum or bucket props
only) and queued in ducky.db. The Rust backend sends the queue to the UEFN Ducky Store
(``api/usage.rs``) and counts what the app itself does (``api/usage_events.rs``).

The ``usage_stats`` setting (on by default) is the one switch: off means nothing is queued.
Every public function here swallows its own errors: stats never break the app.
"""

from __future__ import annotations

import atexit
import json
import re
import threading
import time
from typing import Any

from frontend import usage_events as ev

QUEUE_MAX_ROWS = 5000
QUEUE_MAX_AGE_S = 7 * 86400
ENABLED_CACHE_S = 15.0
# Queued rows reach ducky.db within this long, or at once past PENDING_FLUSH_ROWS.
PENDING_WRITE_S = 2.0
PENDING_FLUSH_ROWS = 200

KIND = "usage_queue"
META_FIRST_MESSAGE = "usage.first_message_done"

_lock = threading.Lock()
_mem_queue: list[dict[str, Any]] = []
# Rows for ducky.db, written by the usage-stats-writer thread (_write_pending), never by the caller.
_pending: list[dict[str, Any]] = []
_has_pending = threading.Event()
_pending_full = threading.Event()
_write_lock = threading.Lock()
_writer: threading.Thread | None = None
_enabled_cache: tuple[float, bool] | None = None
_run_meta: dict[str, dict[str, Any]] = {}
_conv_run: dict[str, str] = {}
# (conv_id, tool) -> whether that chat's last call of that tool failed: tool.call after_fail.
_last_failed: dict[tuple[str, str], bool] = {}


# ----------------------------------------------------------------------------- storage

def _use_db() -> bool:
    try:
        from backend.store.switch import use_db

        return use_db("events")
    except Exception:
        return False


def _meta_get(key: str) -> str | None:
    try:
        from backend.store.repos.kv import meta_get

        return meta_get(key)
    except Exception:
        return None


def _meta_set(key: str, value: str) -> None:
    try:
        from backend.store.repos.kv import meta_set

        meta_set(key, value)
    except Exception:
        pass


# ----------------------------------------------------------------------------- the switch

def enabled() -> bool:
    global _enabled_cache
    now = time.monotonic()
    cached = _enabled_cache
    if cached is not None and now - cached[0] < ENABLED_CACHE_S:
        return cached[1]
    try:
        from frontend.settings import PanelSettings

        on = bool(getattr(PanelSettings.load(), "usage_stats", True))
    except Exception:
        on = False
    _enabled_cache = (now, on)
    return on


# ----------------------------------------------------------------------------- queue

def _enqueue(row: dict[str, Any]) -> None:
    if _use_db():
        # Never a database write here: tool calls queue from the loop every agent shares, and
        # it waited on the process write lock behind chat saves (6-15 s recorded).
        with _lock:
            _pending.append(row)
            if len(_pending) >= PENDING_FLUSH_ROWS:
                _pending_full.set()
        _has_pending.set()
        _start_writer()
        return
    with _lock:
        _mem_queue.append(row)
        if len(_mem_queue) > QUEUE_MAX_ROWS:
            del _mem_queue[: len(_mem_queue) - QUEUE_MAX_ROWS]


def _write_pending() -> None:
    """Queued rows into ducky.db in one transaction; on the writer thread, a reader, or exit."""
    with _write_lock:
        with _lock:
            rows = list(_pending)
            _pending.clear()
        if not rows:
            return
        try:
            from backend.store.repos import events

            events.insert_many(KIND, [{"ts": float(r["ts"]), "source": str(r["name"]), "payload": r} for r in rows])
            if events.count(KIND) > QUEUE_MAX_ROWS:
                events.trim(KIND, older_than=time.time() - QUEUE_MAX_AGE_S, keep=QUEUE_MAX_ROWS)
        except Exception:
            pass


def _writer_loop() -> None:
    while True:
        _has_pending.wait()
        _pending_full.wait(PENDING_WRITE_S)  # gather a batch; 200 rows go at once
        _has_pending.clear()
        _pending_full.clear()
        _write_pending()


def _start_writer() -> None:
    global _writer
    if _writer is not None:
        return
    with _lock:
        if _writer is None:
            _writer = threading.Thread(target=_writer_loop, name="usage-stats-writer", daemon=True)
            _writer.start()


atexit.register(_write_pending)  # rows still queued when the process exits


def queued() -> int:
    if _use_db():
        _write_pending()
        try:
            from backend.store.repos import events

            return events.count(KIND)
        except Exception:
            return 0
    with _lock:
        return len(_mem_queue)


def clear_queue() -> None:
    with _lock:
        _pending.clear()
    if _use_db():
        try:
            from backend.store.repos import events

            events.clear(KIND)
        except Exception:
            pass
    with _lock:
        _mem_queue.clear()


def track(name: str, **props: Any) -> bool:
    """Queue one event. False when stats are off or the event is not on the list."""
    try:
        if not enabled():
            return False
        cleaned = ev.validate(name, props)
        if cleaned is None:
            return False
        _enqueue({"name": name, "props": cleaned, "ts": time.time()})
        return True
    except Exception:
        return False


# ----------------------------------------------------------------------------- chats and tools

def run_begin(run_id: str, conv_id: str, *, coding_agent: str = "", provider: str = "", model: str = "") -> None:
    try:
        if not enabled():
            return
        with _lock:
            _run_meta[run_id] = {
                "provider": ev.provider_of(coding_agent, provider),
                "model_family": ev.model_family(model, provider),
                "started": time.monotonic(),
                "tools": 0,
                "fails": 0,
            }
            _conv_run[conv_id] = run_id
            if len(_run_meta) > 500:
                for stale in list(_run_meta)[:-200]:
                    _run_meta.pop(stale, None)
        if not _meta_get(META_FIRST_MESSAGE):
            _meta_set(META_FIRST_MESSAGE, "1")
            track("setup.first_message", within="later")
    except Exception:
        pass


_LIMIT_WORDS = ("session limit", "usage limit", "rate limit", "rate_limit", "hit your limit", "quota",
                "credit balance", "overloaded")


# A plan limit with its name in the middle: "You've hit your weekly limit · resets Mon 9am".
_NAMED_LIMIT = re.compile(
    r"\b(hit|reached) (your|the) ([\w.-]+ ){0,3}limit\b"
    r"|\b(hour|hourly|daily|weekly|monthly|opus|sonnet|plan) limit reached\b|\blimit\b.{0,12}\bresets\b"
)


def _turn_outcome(reason: str, detail: str = "") -> str:
    """A run's end reason as a chat.turn outcome. A plan limit, a sign-in prompt or a closed app
    is not a failed turn: all three counted as "error" with 0 tool calls (Oct 26 2026)."""
    if reason in ("error", "needs_login") and (any(w in detail.lower() for w in _LIMIT_WORDS) or ev.throttled(detail)
                                              or _NAMED_LIMIT.search(detail.lower())):
        return "limit"
    return {"done": "ok", "error": "error", "timeout": "timeout", "cancelled": "stopped", "stopped": "stopped",
            "needs_login": "login", "interrupted": "interrupted"}.get(reason, "other")


def run_end(run_id: str, reason: str, detail: str = "", error_class: str = "") -> None:
    """``error_class``: the exception's class name, the reason when no rule reads the detail."""
    try:
        with _lock:
            meta = _run_meta.pop(run_id, None)
            for conv, rid in list(_conv_run.items()):
                if rid == run_id:
                    _conv_run.pop(conv, None)
        if meta is None:
            return
        outcome = _turn_outcome(reason, detail)
        # Why a turn failed, as one ERROR_KINDS word (Oct 27 2026: Codex 0 -> 13 errors, 7 within
        # 10 s, and nothing said why). The detail itself never leaves.
        why = {}
        if outcome == "error":
            reason_word = ev.turn_reason(detail)
            if reason_word == "other" and error_class:
                # Nov 22 2026: 87% of failed turns read "other"; the class still says which failure.
                reason_word = ev.error_word(error_class) or reason_word
            why = {"kind": ev.kind_of(detail), "reason": reason_word}
        track(
            "chat.turn",
            provider=meta["provider"],
            model_family=meta["model_family"],
            outcome=outcome,
            duration_s=time.monotonic() - float(meta["started"]),
            tool_calls_n=int(meta["tools"]),
            tool_fails_n=int(meta.get("fails") or 0),
            v=_app_version(),
            **why,
        )
        waits = meta.get("waits")
        if waits:
            track("turn.wait", provider=meta["provider"], first_s=waits.get("first_s"),
                  quiet_s=waits.get("quiet_s"), why=waits.get("why"), v=_app_version())
    except Exception:
        pass


def turn_waits(run_id: str, waits: Any) -> None:
    """What the turn's last event said it waited (StallNotice.waits), kept for run_end."""
    try:
        with _lock:
            meta = _run_meta.get(run_id or "")
            if meta is not None and isinstance(waits, dict):
                meta["waits"] = waits
    except Exception:
        pass


def turn_tool(run_id: str, *, failed: bool = False) -> None:
    """One more tool call in a Claude Code / Codex / Cursor turn (failed=True: one more failed
    call, already counted). Their calls are counted as tool.call by the shared tool server, a
    process with no turns, so every such chat.turn said "0 tool calls" (Oct 22 2026: 86% of
    turns, 20-minute ones included)."""
    try:
        with _lock:
            meta = _run_meta.get(run_id or "")
            if meta is not None:
                key = "fails" if failed else "tools"
                meta[key] = int(meta.get(key) or 0) + 1
    except Exception:
        pass


def fail_of(text: str) -> str:
    """The "fail" word of a tool's JSON answer ({"ok": false, "fail": "exit_nonzero", …}), else ""."""
    s = (text or "").lstrip()
    if not s.startswith("{") or '"fail"' not in s:
        return ""
    try:
        data = json.loads(s)
    except ValueError:
        return ""
    return str(data.get("fail") or "") if isinstance(data, dict) else ""


def tool_done(
    name: str, *, ok: bool, duration_ms: float, conv_id: str = "", args: dict[str, Any] | None = None, fail: str = "",
    said: str = "",
) -> None:
    """fail: why a failed call failed (ev.TOOL_FAILS); a failed call without one is "error".
    said: a refused or failed call's answer, read here for its one NO_KINDS word."""
    try:
        if not enabled():
            return
        fail = "" if ok else (fail or "error")
        with _lock:
            rid = _conv_run.get(conv_id or "")
            meta = _run_meta.get(rid or "")
            if meta is not None:
                meta["tools"] = int(meta["tools"]) + 1
                if fail and fail != "exit_nonzero":
                    meta["fails"] = int(meta.get("fails") or 0) + 1
            after_fail = _last_failed.get((conv_id, name), False) if conv_id else False
            if conv_id:
                _last_failed[(conv_id, name)] = not ok
                if len(_last_failed) > 2000:
                    for stale in list(_last_failed)[:1000]:
                        _last_failed.pop(stale, None)
        props: dict[str, Any] = {"tool": name, "ok": ok, "duration_s": float(duration_ms) / 1000.0}
        if fail:
            props["fail"] = fail
            # why: the three things a failed call can be, so exits and refusals never read as crashes.
            props["why"] = {"exit_nonzero": "exit_code", "refused": "refused"}.get(fail, "error")
            if said and fail in ("refused", "error"):
                props["no"] = ev.no_kind(said)
        if after_fail:
            props["after_fail"] = "yes"
        if name in ev.COMMAND_TOOLS and isinstance(args, dict):
            props["cmd"] = ev.cmd_kind(args.get("command"))
        track("tool.call", **props)
        if name in ("skill_read_subskill", "uefn_skill", "skill_search") and isinstance(args, dict):
            pack = args.get("pack_id") or args.get("pack") or args.get("skill") or args.get("name")
            if pack:
                track("skill.used", skill=pack)
    except Exception:
        pass


def stuck(coding_agent: str, seconds: float, tool: str = "", where: str = "") -> None:
    # v: one heavy PC on an old build told apart from a spread (ans7k2v9d4m1x), as tool.byv does.
    # where: the stage an Epic call waited in at the first check (lease | connect | call | sequence).
    track("agent.stuck", provider=ev.provider_of(coding_agent), after_s=seconds, tool=tool, v=_app_version(),
          **({"where": where} if where else {}))


# ----------------------------------------------------------------------------- reliability

def _app_version() -> str:
    try:
        from frontend import __version__

        return __version__
    except Exception:
        return ""


def error(source: str, message: str = "", at: str = "", kind: str = "") -> None:
    """An error log line: its source tag becomes the code and its message one ERROR_KINDS word;
    the message itself never leaves. ``at``: the Ducky function it came from (a slug)."""
    track("error.code", code=ev.code_of(source), where=ev.where_of(at or source),
          kind=kind or ev.kind_of(message), version=_app_version(), at=at)


def agent_crash(provider: str, error: str = "", first_token: bool | None = None) -> None:
    """A turn of Ducky's own agent that ended in an error. A plan limit is its chat.turn's
    already, and a provider that was slow, down or out of reach is no crash of Ducky's."""
    if _turn_outcome("error", error) == "limit":
        return
    kind = ev.kind_of(error)
    start = "agent_provider_" if kind in ("timeout", "server_error", "offline", "rate_limit") else "agent_crash_"
    # No AI connected yet; only logins allowed and none took it; no list of models (no internet, a refused key).
    start, kind = {"no_model": ("agent_setup_", "not_found"), "logins_only": ("agent_setup_", "auth"),
                   "no_models": ("agent_provider_", "offline")}.get(ev.turn_reason(error), (start, kind))
    token = {} if first_token is None else {"first_token": "y" if first_token else "n"}
    # `at`: the error as one word (http_400, auth, model_not_found...), never its text.
    track("error.code", code=start + (ev.slug(provider) or "other"), where="agent",
          kind="crash" if kind == "other" else kind, version=_app_version(), at=ev.turn_reason(error), **token)


def workflow_done(*, ok: bool, stopped: bool, nodes: int) -> None:
    track("workflow.run", outcome="stopped" if stopped else "ok" if ok else "error", nodes_n=nodes)


def plugin_installed(slug: str) -> None:
    track("plugin.install", plugin_id=slug)


def plugin_removed(plugin_id: str) -> None:
    track("plugin.remove", plugin_id=plugin_id)


def login(agent_id: str, *, ok: bool, reason: str = "other") -> None:
    track("agent.login", provider=ev.provider_of(agent_id), ok=ok, reason=reason)


def popup(kind: str) -> None:
    track("uefn.popup_watchdog", kind=kind)


# What stopped a push or pull before it tried: the tool answer's own keys, else words in its error.
_REVISION_KEYS = (("conflict_markers", "conflict_markers"), ("locked_by_other", "locked"),
                  ("both_changed", "both_changed"), ("conflict_dialog", "conflict_dialog"), ("needs_save", "needs_save"))
_REVISION_WORDS = (("pull them first", "behind"), ("no island open", "no_island"),
                   ("could not read the repository", "repo_read"), ("could not list pending", "repo_read"))
# A push or pull that tried and failed: words in its error (Nov 16-17 2026: every failed push read "other").
_REVISION_FAIL_WORDS = (("check-in failed", "check_in"), ("saving the dirty packages", "save_failed"),
                        ("didn't answer", "timeout"))


def revision(op: str, out: dict[str, Any], took_s: float) -> None:
    """One source-control push or pull, from the tool's answer. The error text never leaves."""
    try:
        if out.get("ok"):
            track("revision.op", op=op, outcome="up_to_date" if out.get("up_to_date") else "ok", took_s=took_s)
            return
        error = str(out.get("error") or "")
        reason = next((r for k, r in _REVISION_KEYS if out.get(k)), "")
        reason = reason or next((r for w, r in _REVISION_WORDS if w in error.lower()), "")
        failed = next((r for w, r in _REVISION_FAIL_WORDS if w in error.lower()), "")
        track("revision.op", op=op, outcome="blocked" if reason else "fail",
              reason=reason or failed or ev.kind_of(error), took_s=took_s)
    except Exception:
        pass


def remote_connect(out: dict[str, Any]) -> None:
    """The PC's answer to one Remote View offer (remote_direct.rtc_connect)."""
    error = str(out.get("error") or "")
    outcome = ("ok" if out.get("answer") else "timeout" if "in time" in error
               else "old_protocol" if "protocol" in error else "bad_offer" if error.startswith("invalid") else "error")
    track("remote.connect", outcome=outcome)


def _remote_keys(name: str) -> set[str]:
    """The keys an ev.EVENTS remote.* spec reads: its props plus bucket source names."""
    spec = ev.EVENTS[name]
    return set(spec) | {rule[2] for rule in spec.values() if rule[0] == "bucket"}


def remote_link(report: dict[str, Any]) -> None:
    """One viewer report: link state/connect time/path, plus optional ``quality``, ``input``,
    ``load`` and ``end`` dicts (each one remote.<key> event). ``client``, ``net`` and
    ``viewer_version`` ride on all of them. Free text (``reason``) never leaves: only the
    spec's keys are passed on and ev.validate keeps listed values only."""
    common = {k: report[k] for k in ev.REMOTE_COMMON if k in report}
    for part in ("quality", "input", "load", "end"):
        sub = report.get(part)
        if isinstance(sub, dict):
            name = f"remote.{part}"
            keys = _remote_keys(name)
            track(name, **{**{k: v for k, v in sub.items() if k in keys}, **common})
    props: dict[str, Any] = {}
    if report.get("state"):
        state = str(report["state"])
        props["link"] = state if state in ("connecting", "live", "reconnecting", "failed") else "other"
    if report.get("candidate"):
        cand = str(report["candidate"])
        props["candidate"] = cand if cand in ("host", "srflx", "prflx", "relay") else "other"
    if "connect_ms" in report:
        props["connect_ms"] = report["connect_ms"]
    if props:
        track("remote.link", **props, **common)
