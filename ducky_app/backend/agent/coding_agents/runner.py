"""Run a BYOA coding-agent turn for a conversation.

Adapters stream events live. If the plugin opts into resume, core only
passes and stores a session_id — how resume works is the plugin's job.
"""

from __future__ import annotations

import json
import logging
import os
import threading
import time
import uuid
from pathlib import Path
from typing import Any, Callable

from backend.agent.coding_agents.base import (
    CodingAgentLaunchResult,
    coding_mode_launch_kwargs,
    get_adapter,
    normalize_coding_agent,
    normalize_coding_mode,
)
from backend.agent.coding_agents.mcp_inject import (
    bootstrap_system_prompt,
    launch_env,
    memory_hint,
    write_prompt_file,
    write_uefn_mcp_config,
)
from backend.agent.coding_agents.settings_helpers import coding_agent_cfg
from frontend.chat_store import Conversation
from frontend.settings import PanelSettings, apply_workspace_env

PushFn = Callable[[dict[str, Any]], None]
_log = logging.getLogger(__name__)

_HISTORY_PREFIX_MAX_CHARS = 6000


def _register_stop(adapter: Any, conv_id: str, run_id: str, push: PushFn) -> None:
    """Stop asks the adapter first (``request_stop(conv_id)``, plugin-owned) and kills after
    proc_exec.STOP_GRACE_S; adapters without it keep the immediate kill."""
    request_stop = getattr(adapter, "request_stop", None)
    if not callable(request_stop):
        return
    from backend.agent.coding_agents import proc_exec

    def ask() -> object:
        push({"type": "status", "text": "Stopping…", "conv_id": conv_id, "run_id": run_id})
        return request_stop(conv_id)

    proc_exec.set_stop_requester(conv_id, ask)


def _register_messages(adapter: Any, conv_id: str) -> None:
    """The person's mid-turn messages go to an adapter that takes them
    (``send_user_message(conv_id, steer_id, text)``, plugin-owned) as real user messages; it
    answers with a ``user_steered`` event once the agent read one. The others get them in a
    tool result, which some models take for a prompt injection and ignore (Dec 22 2026)."""
    send = getattr(adapter, "send_user_message", None)
    if not callable(send):
        return
    from backend.agent.coding_agents import proc_exec

    proc_exec.set_message_sender(conv_id, lambda steer_id, text: send(conv_id, steer_id, text))


def _register_helpers(adapter: Any, conv_id: str) -> None:
    """The person can end one quick helper of an adapter that has them
    (``stop_helper(conv_id, helper_id)``, plugin-owned); its ``helper`` events tell each one's steps."""
    stop = getattr(adapter, "stop_helper", None)
    if not callable(stop):
        return
    from backend.agent.coding_agents import proc_exec

    proc_exec.set_helper_stopper(conv_id, lambda helper_id: stop(conv_id, helper_id))


def permission_note(conv_id: str) -> str:
    """A line before this turn's message when the person turned on Allow everything for the
    chat: a team lead that didn't know kept asking them to approve commands already allowed."""
    try:
        from backend.tools.panel.permission_prompt import allows_everything

        if not allows_everything(str(conv_id or "")):
            return ""
    except Exception:
        return ""
    return (
        "[ducky:permissions] Allow everything is on for this chat: commands and file changes run "
        "without approval cards. Never ask the person to approve a command.\n\n"
    )


def inject_bootstrap_if_stale(
    conv: Any,
    prompt_text: str,
    system_prompt: str,
    *,
    app_version: str,
    session_id: str = "",
    agent_id: str = "",
) -> str:
    """Prepend the live EXE bootstrap once per version on coding-agent resume.

    Claude Code gets ``system_prompt`` on every launch (--append-system-prompt-file), so a
    paste only doubles it, and the copy stays in the thread: 36 pastes of ~9.5K tokens were
    re-read on every later call (Nov 17 2026 token audit). Claude chats are only stamped.

    Cursor / Codex / Grok only send ``system_prompt`` on the first turn. After
    an EXE update, paste the current bootstrap onto the user prompt and stamp
    ``rules_app_version`` so old chats pick up rules, skill packs, and tools.
    New sessions already get ``system_prompt`` from the adapter — stamp only.
    """
    stamped = str(getattr(conv, "rules_app_version", "") or "")
    if stamped == str(app_version):
        return prompt_text
    conv.rules_app_version = str(app_version)
    if not (session_id or "").strip() or agent_id == "claude_code":
        return prompt_text
    body = (system_prompt or "").strip()
    if not body:
        return prompt_text
    return (
        "## Ducky bootstrap updated (this EXE)\n"
        f"{body}\n\n"
        f"{prompt_text}"
    )


def _team_cache_env(agent_id: str, conv_id: str) -> dict[str, str]:
    if agent_id != "claude_code":
        return {}
    from backend.agent.coding_agents.session_refresh import team_cache_env

    return team_cache_env(conv_id)


def _thinking_env(agent_id: str, thinking_effort: str) -> dict[str, str]:
    """Host effort plus optional plugin ``register_coding_agent(thinking_env=…)``."""
    from backend.agent.thinking_effort import normalize_thinking_effort

    out: dict[str, str] = {
        "DUCKY_THINKING_EFFORT": normalize_thinking_effort(thinking_effort),
    }
    try:
        from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration

        fn = (get_coding_agent_registration(agent_id) or {}).get("thinking_env")
        if callable(fn):
            extra = fn(thinking_effort)
            if isinstance(extra, dict):
                out.update({str(k): str(v) for k, v in extra.items()})
    except Exception:
        pass
    return out


def _account_env(agent_id: str, conv_id: str = "") -> dict[str, str]:
    """Env that runs the CLI as the picked account; {} for its own login or on any error."""
    try:
        from backend.agent.accounts import coding_agent_account_env

        return coding_agent_account_env(agent_id, conv_id)
    except Exception:
        return {}


def _normalize_launch_model(agent_id: str, model: str) -> str:
    mid = (model or "").strip()
    try:
        from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration

        fn = (get_coding_agent_registration(agent_id) or {}).get("normalize_model")
        if callable(fn):
            return str(fn(mid) or "").strip()
    except Exception:
        pass
    return "" if mid.lower() == "default" else mid


def read_session_id(conv: Conversation, agent_id: str) -> str:
    """Upstream session id persisted as '<agent>:<sid>'; ignore other agents' ids."""
    raw = (getattr(conv, "upstream_session_id", "") or "").strip()
    if not raw or ":" not in raw:
        return ""
    prefix, sid = raw.split(":", 1)
    return sid.strip() if prefix == agent_id else ""


def store_session_id(conv: Conversation, agent_id: str, session_id: str) -> None:
    conv.upstream_session_id = f"{agent_id}:{session_id.strip()}" if session_id.strip() else ""


def claude_project_slug(project_root: str) -> str:
    """Claude Code's ~/.claude/projects folder name for a working directory."""
    return "".join("-" if ch in ":\\/ " else ch for ch in (project_root or "").strip())


def claude_session_log(project_root: str, session_id: str) -> Path:
    sid = (session_id or "").strip()
    return Path.home() / ".claude" / "projects" / claude_project_slug(project_root) / f"{sid}.jsonl"


def uefn_mcp_pending_in_log(path: Path) -> bool:
    """True when the saved Claude log still lists the uefn server as pending or failed."""
    if not path.is_file():
        return False
    try:  # the tail only: a long chat's log with pictures in it reaches 500+ MB
        with path.open("rb") as fh:
            fh.seek(max(0, fh.seek(0, os.SEEK_END) - 400_000))
            raw = fh.read()
    except OSError:
        return False
    text = raw.decode("utf-8", errors="ignore")
    pending: list[Any] | None = None
    failed: list[Any] | None = None
    for line in text.splitlines():
        if "pendingMcpServers" not in line and "failedMcpServers" not in line:
            continue
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        att = row.get("attachment") if isinstance(row.get("attachment"), dict) else row
        if not isinstance(att, dict):
            continue
        if "pendingMcpServers" in att or "failedMcpServers" in att:
            pending = list(att.get("pendingMcpServers") or [])
            failed = list(att.get("failedMcpServers") or [])
    names = [str(item) for item in (pending or [])] + [str(item) for item in (failed or [])]
    return "uefn" in names


def last_turn_called_uefn(conv: Any) -> bool:
    messages = getattr(conv, "messages", None) or []
    for msg in reversed(list(messages)):
        if not isinstance(msg, dict) or msg.get("role") != "assistant":
            continue
        return "mcp__uefn__" in json.dumps(msg.get("blocks") or [], ensure_ascii=False)
    return False


def drop_dead_claude_session(conv: Conversation, agent_id: str, project_root: str) -> str:
    """Drop --resume when the last turn never reached uefn and the log still says so.

    Claude keeps pendingMcpServers for the life of that session id. A fresh
    launch is the only way the next turn gets mcp__uefn__ tool names.
    """
    session_id = read_session_id(conv, agent_id)
    if agent_id != "claude_code" or not session_id:
        return session_id
    if last_turn_called_uefn(conv):
        return session_id
    if uefn_mcp_pending_in_log(claude_session_log(project_root, session_id)):
        store_session_id(conv, agent_id, "")
        return ""
    return session_id


def record_coding_agent_usage(
    conv: Conversation,
    agent_id: str,
    selected_model: str,
    result: Any,
    push: PushFn | None = None,
) -> None:
    """Log the CLI run into the Settings ledger + (when known) conv.token_usage.

    Always writes a ledger row so cancelled / errored / empty-usage launches
    still appear. Provider is the coding-agent id (claude_code/codex/cursor).
    ``cost_usd`` is authoritative when the CLI reported one.
    """
    usage = getattr(result, "usage", None) if result is not None else None
    if not isinstance(usage, dict):
        usage = {}
    from frontend.ui_web.provider_usage_log import log_call
    from frontend.ui_web.token_usage import record_api_call, token_usage_report

    previous_stats = getattr(conv, "coding_agent_stats", None) or {}
    cursor = previous_stats.get("usage_cursor")
    cumulative_thread = str(usage.get("cumulative_thread") or "")
    if cumulative_thread:
        totals = {"thread_id": cumulative_thread,
                  "input": int(usage.get("input_tokens") or 0),
                  "cached": int(usage.get("cache_read_tokens") or 0),
                  "output": int(usage.get("output_tokens") or 0)}
        keys = ("input", "cached", "output")
        if not isinstance(cursor, dict) or cursor.get("thread_id") != cumulative_thread or any(
            totals[k] < int(cursor.get(k) or 0) for k in keys
        ):
            cursor = {}
        usage = {**usage,
                 "input_tokens": totals["input"] - int(cursor.get("input") or 0),
                 "cache_read_tokens": totals["cached"] - int(cursor.get("cached") or 0),
                 "output_tokens": totals["output"] - int(cursor.get("output") or 0)}
        cursor = totals
        # Save even a zero delta, without changing historical token records.
        conv.coding_agent_stats = {**previous_stats, "usage_cursor": cursor}

    model = str(usage.get("model") or selected_model or "").strip()
    cost = usage.get("cost_usd")
    cost_usd = float(cost) if isinstance(cost, (int, float)) else None
    # Claude Code's total_cost_usd is the session's running total: a resumed session reports
    # every earlier turn again (Oct 22 2026: an Opus lead's six turns cost $1.87 and were booked
    # as $8.62). Keep what this turn added; a new session, or a total that went down, starts over.
    cost_cursor = previous_stats.get("cost_cursor")
    session = str(getattr(result, "upstream_session_id", "") or "").strip() if result is not None else ""
    if agent_id == "claude_code" and cost_usd is not None and session:
        if isinstance(cost_cursor, dict) and cost_cursor.get("session") == session and \
                cost_usd >= float(cost_cursor.get("total") or 0.0):
            turn_cost = cost_usd - float(cost_cursor.get("total") or 0.0)
        else:
            turn_cost = cost_usd
        cost_cursor = {"session": session, "total": cost_usd}
        cost_usd = round(turn_cost, 6)
    inp = int(usage.get("input_tokens") or 0)
    out = int(usage.get("output_tokens") or 0)
    cache_read = int(usage.get("cache_read_tokens") or 0)
    cache_write = int(usage.get("cache_write_tokens") or 0)
    has_usage = bool(inp or out or cache_read or cache_write)
    try:
        log_call(
            provider=agent_id,
            model=model,
            input_tokens=inp if has_usage or cumulative_thread else 1,
            output_tokens=out,
            cache_read_tokens=cache_read,
            cache_write_tokens=cache_write,
            cost_usd=cost_usd,
            conv_id=str(getattr(conv, "id", "") or ""),
            agent=str(getattr(conv, "coding_agent", "") or agent_id),
            ducky_label=str(
                getattr(conv, "ducky_name", "") or getattr(conv, "title", "") or ""
            ),
        )
    except Exception:
        pass
    if not has_usage:
        return
    record_api_call(
        conv,
        input_tokens=inp,
        output_tokens=out,
        cache_read_tokens=cache_read,
        cache_write_tokens=cache_write,
        provider=agent_id,
        model=model,
        cost_usd=cost_usd,
    )
    stats: dict[str, Any] = {
        "coding_agent": agent_id,
        "model": model,
        "context_tokens": int(usage.get("context_tokens") or 0),
        "num_turns": int(usage.get("num_turns") or 0),
        "cost_usd": cost_usd,
        "updated": time.time(),
    }
    limit = int(usage.get("context_limit") or 0)
    if limit > 0:
        stats["context_limit"] = limit
    expires = usage.get("cache_expires_at")
    if isinstance(expires, (int, float)) and expires > 0:
        stats["cache_expires_at"] = float(expires)
    if isinstance(cursor, dict):
        stats["usage_cursor"] = cursor
    if isinstance(cost_cursor, dict):
        stats["cost_cursor"] = cost_cursor
    conv.coding_agent_stats = stats
    if push is not None:
        report = token_usage_report(conv)
        push(
            {
                "type": "usage",
                "conv_id": conv.id,
                "input_tokens": report["total_input"],
                "output_tokens": report["total_output"],
                "total_tokens": report["total_tokens"],
                "total_cache_read": report.get("total_cache_read", 0),
                "total_cache_write": report.get("total_cache_write", 0),
                "cache_hit_rate": report.get("cache_hit_rate", 0),
                "call_count": report["call_count"],
                "calls": report["calls"],
            }
        )


def collect_image_paths(conv: Conversation, project_root: str | None = None) -> list[str]:
    """Absolute paths of images (and video frames) on the chat's latest user message.

    Uploaded images are persisted under conversations/<id>/attachments/ with a
    relative ``path``; resolve them so the coding agent can actually see them.
    """
    messages = list(getattr(conv, "messages", None) or [])
    last_user = next((m for m in reversed(messages) if m.get("role") == "user"), None)
    if not isinstance(last_user, dict):
        return []
    attachments = last_user.get("attachments")
    if not isinstance(attachments, list) or not attachments:
        return []
    from frontend.ui_web.chats.store import get_conversations_dir

    conv_dir = get_conversations_dir(project_root) / conv.id
    out: list[str] = []
    for att in attachments:
        if not isinstance(att, dict):
            continue
        if att.get("kind") == "image":
            rels = [att.get("path")]
        elif att.get("kind") == "video":
            rels = [f.get("path") for f in att.get("frames") or [] if isinstance(f, dict)]
        else:
            continue
        base = conv_dir.resolve()
        for rel in rels:
            rel = str(rel or "").strip()
            if not rel:
                continue
            full = (conv_dir / rel).resolve()
            # Only the chat's own files: a `..` path would hand any picture on the PC to the agent.
            if full.is_relative_to(base) and full.is_file():
                out.append(str(full))
    return out


def build_history_prefix(conv: Conversation, *, max_chars: int = _HISTORY_PREFIX_MAX_CHARS) -> str:
    """Bounded transcript prefix for adapters that cannot resume an upstream session."""
    from backend.agent.a2a_format import flatten_transcript

    history = [m for m in conv.messages[:-1] if isinstance(m, dict)]
    if not history:
        return ""
    flat = flatten_transcript(history, max_chars=max_chars)
    if not flat.strip():
        return ""
    return (
        "Earlier turns of this conversation (you have no session memory — read this first):\n"
        f"{flat}\n\n--- current request ---\n"
    )


def checkpoint_coding_turn(
    conv: Conversation,
    *,
    agent_id: str,
    run_id: str,
    blocks: list[dict[str, Any]] | None = None,
    reply: str = "",
    error: str = "",
    project_root: str | None = None,
    requested_mode: str = "",
    effective_mode: str = "",
    live: Any = None,
) -> None:
    """Write the in-flight assistant to disk. Survives taskkill /F (no shutdown hooks).
    *live*: the run's encoder (``LiveReply``, or its ``at_end()`` for the turn's last save);
    *blocks* are this save's own copies then."""
    try:
        from frontend.ui_web.chats.saves import upsert_in_flight_assistant

        text = (reply or "").strip()
        msg: dict[str, Any] = {
            "role": "assistant",
            "content": text,
            "text": text,
            "ts": time.time(),
            "coding_agent": agent_id,
            "run_id": run_id,
            "incomplete": True,
            "requested_mode": requested_mode,
            "effective_mode": effective_mode,
        }
        if blocks:
            msg["blocks"] = blocks if live is not None else [dict(b) if isinstance(b, dict) else b for b in blocks]
        if error:
            msg["error"] = error
        how = {} if live is None else {"live": live}
        upsert_in_flight_assistant(conv, msg, run_id=run_id, project_root=project_root, **how)
        _notify_saved(conv.id)
    except Exception:
        pass


# Set by the agent host (frontend/agent_host/turns.py): after each save of a turn it runs,
# it tells the app ``saved {conv_id, final}`` so a chat on screen reloads.
on_saved: Callable[[str, bool], None] | None = None


def _notify_saved(conv_id: str, final: bool = False) -> None:
    hook = on_saved
    if hook is not None:
        try:
            hook(conv_id, final)
        except Exception:  # noqa: BLE001 - a lost notice only delays a reload
            pass


_CHECKPOINT_EVERY_S = 0.8
# The next save waits this many times what the last one took, so saving stays under 5% of a
# turn's time however slow the disk or crowded the write lock is.
_CHECKPOINT_COST_TIMES = 20.0
# A running reply's row names every finished block, so it grows with the reply (some 90 KB at 600
# steps), and a save puts about three times its size on the disk (the new pages, the old ones
# cleared, SQLite's copy into ducky.db). A turn writes this much of its row a second at most: 12
# turns of 600 steps wrote 2.5 MB/s together without this limit, 1.9 with it (Dec 27 2026).
_CHECKPOINT_ROW_BYTES_S = 32 * 1024
_CHECKPOINT_MAX_S = 10.0


def _owned(value: Any) -> Any:
    """*value* with its own dicts and lists around the same strings: whoever else holds the
    event can't change a block that is already encoded."""
    if type(value) is dict:
        return {k: _owned(v) for k, v in value.items()}
    if type(value) is list:
        return [_owned(v) for v in value]
    return value


class _TurnCheckpoint:
    """Rebuild persisted blocks from live push events; save them at most every
    ``_CHECKPOINT_EVERY_S`` (longer when a save is slow or its row big, :meth:`_every`) while tools run,
    with one trailing save after a burst. ``_live`` encodes each block once, so a save costs
    the same however long the reply is."""

    def __init__(
        self,
        conv: Conversation,
        agent_id: str,
        run_id: str,
        *,
        project_root: str | None = None,
        requested_mode: str = "",
        effective_mode: str = "",
    ) -> None:
        self.conv = conv
        self.agent_id = agent_id
        self.run_id = run_id
        self.project_root = project_root
        self.requested_mode = requested_mode
        self.effective_mode = effective_mode
        self.blocks: list[dict[str, Any]] = []
        from backend.store.repos.live_reply import LiveReply

        self._live = LiveReply()
        self._last = 0.0
        # The lock guards the blocks and the timer, held only to change or copy them: the
        # thread reading the agent's output takes it for every event. A save writes a copy
        # outside it, one at a time (``_save_lock``), so a slow write never backs up the
        # agent's pipe. Dec 11 2026: each save of a very long chat held this lock for
        # seconds, and the agent's tool calls came back in bursts up to a minute apart.
        self._lock = threading.RLock()
        self._save_lock = threading.Lock()
        self._copies = 0  # copies of the blocks taken for a save, numbered in order
        self._saved = 0  # the newest copy written: an older one never lands after it
        self._timer: threading.Timer | None = None
        self._closed = False

    def wrap(self, push: PushFn) -> PushFn:
        def wrapped(ev: dict[str, Any]) -> None:
            with self._lock:
                self._ingest(ev if isinstance(ev, dict) else {})
            push(ev)

        return wrapped

    def close(self) -> None:
        """The turn's own final save follows: no trailing checkpoint may land after it."""
        with self._lock:
            self._closed = True
            if self._timer is not None:
                self._timer.cancel()
                self._timer = None
        with self._save_lock:  # a save under way ends first; a later one sees _closed
            pass

    def _every(self) -> float:
        """Seconds between two saves: by what the last one took, waiting for the write lock
        included, and by the size of the row it wrote (``saves._write_run_row`` measures both)."""
        cost = float(getattr(self.conv, "_save_cost_s", 0.0) or 0.0)
        row = int(getattr(self.conv, "_save_row_bytes", 0) or 0)
        return min(_CHECKPOINT_MAX_S, max(_CHECKPOINT_EVERY_S, _CHECKPOINT_COST_TIMES * cost, row / _CHECKPOINT_ROW_BYTES_S))

    def _flush_soon(self) -> None:
        """Save on the timer thread, at most once per window, with the blocks as they are
        when it fires (latest wins). The thread reading the agent's output never waits
        on the database or DPAPI."""
        if self._timer is None and not self._closed:
            wait = max(0.0, self._every() - (time.monotonic() - self._last))
            self._timer = threading.Timer(wait, self._trailing)
            self._timer.daemon = True
            self._timer.start()

    def _trailing(self) -> None:
        # flush() clears the timer in the same hold of the lock that copies the blocks: an
        # event between the two would start a second save of the same blocks.
        self.flush(force=True)

    def seed(self) -> None:
        checkpoint_coding_turn(
            self.conv,
            agent_id=self.agent_id,
            run_id=self.run_id,
            blocks=[],
            requested_mode=self.requested_mode,
            effective_mode=self.effective_mode,
            project_root=self.project_root,
        )

    def flush(self, *, error: str = "", force: bool = True) -> None:
        with self._lock:
            now = time.monotonic()
            if self._closed or (not force and now - self._last < self._every()):
                return
            self._last = now
            if self._timer is not None:
                self._timer.cancel()
                self._timer = None
            self._copies += 1
            copy = self._copies
            blocks = [dict(b) if isinstance(b, dict) else b for b in self.blocks]
        with self._save_lock:
            if self._closed or copy < self._saved:
                return
            self._saved = copy
            checkpoint_coding_turn(
                self.conv,
                agent_id=self.agent_id,
                run_id=self.run_id,
                blocks=blocks,
                requested_mode=self.requested_mode,
                effective_mode=self.effective_mode,
                error=error,
                project_root=self.project_root,
                live=self.last_save() if error else self._live,  # a failed turn's row is its last
            )

    def last_save(self) -> Any:
        """The ``live`` of the turn's last save, which writes only what is not stored yet."""
        return self._live.at_end()

    @staticmethod
    def _thinking_duration_ms(ev: dict[str, Any]) -> int:
        for key in ("duration_ms", "durationMs"):
            raw = ev.get(key)
            if raw is None:
                continue
            try:
                ms = int(raw)
            except (TypeError, ValueError):
                continue
            if ms > 0:
                return ms
        return 0

    def _ingest(self, ev: dict[str, Any]) -> None:
        t = ev.get("type")
        text = ev.get("text") if isinstance(ev.get("text"), str) else ""
        if t == "thinking":
            duration = self._thinking_duration_ms(ev)
            if text:
                if self.blocks and self.blocks[-1].get("type") == "thinking":
                    self.blocks[-1]["text"] = (self.blocks[-1].get("text") or "") + text
                    if duration > 0:
                        self.blocks[-1]["duration_ms"] = duration
                else:
                    block: dict[str, Any] = {"type": "thinking", "text": text}
                    if duration > 0:
                        block["duration_ms"] = duration
                    self.blocks.append(block)
            elif duration > 0 and self.blocks and self.blocks[-1].get("type") == "thinking":
                self.blocks[-1]["duration_ms"] = duration
            # ponytail: keep tokens in RAM. Disk flush during generate stalls Ollama/MCP.
        elif t == "user_steered" and text:
            # The person's message, handed over with the last tool's result (steer.py).
            after = next((b.get("id") for b in reversed(self.blocks) if b.get("type") == "tool_call"), "")
            self.blocks.append({"type": "user", "text": text, "after": str(after or "")})
            # Saved at once, here: rare, and the Rust twin (cli/runner/checkpoint.rs) does the same.
            self.flush(force=True)
        elif t == "helper" and isinstance(ev.get("helper"), dict) and isinstance(ev.get("tool"), dict):
            # A quick helper started, made a step or ended: one call of the turn, which carries it.
            tool = ev["tool"]
            call_id, status = str(tool.get("id") or ""), str(tool.get("status") or "pending")
            block = next((b for b in self.blocks if b.get("type") == "tool_call" and b.get("id") == call_id), None)
            if block is None:
                block = {"type": "tool_call", "id": call_id, "name": str(tool.get("name") or "tool"),
                         "arguments": _owned(tool.get("arguments")) if isinstance(tool.get("arguments"), dict) else {}}
                self.blocks.append(block)
            block["status"] = status
            block["duration_ms"] = int(tool.get("durationMs") or 0)
            block["result"] = {"ok": status == "success", "data": str(tool.get("result") or ""), "hint": ""}
            block["helper"] = _owned(ev["helper"])
            self._flush_soon()
        elif t in ("text_delta", "text") and text:
            if self.blocks and self.blocks[-1].get("type") == "text":
                self.blocks[-1]["text"] = (self.blocks[-1].get("text") or "") + text
            else:
                self.blocks.append({"type": "text", "text": text})
        elif t == "tool":
            tool = ev.get("tool") if isinstance(ev.get("tool"), dict) else {}
            try:
                from frontend import usage_stats

                # The tool server (another process) counts each call; the turn's own count is here.
                usage_stats.turn_tool(self.run_id)
            except Exception:
                pass
            self.blocks.append(
                {
                    "type": "tool_call",
                    "id": str(tool.get("id") or f"{tool.get('name') or 'tool'}:{len(self.blocks)}"),
                    "name": str(tool.get("name") or "tool"),
                    "arguments": _owned(tool.get("arguments")) if isinstance(tool.get("arguments"), dict) else {},
                    "status": "pending",
                    "result": {"ok": False, "data": "", "hint": ""},
                }
            )
            self._flush_soon()
        elif t == "tool_done":
            tool = ev.get("tool") if isinstance(ev.get("tool"), dict) else {}
            name = str(tool.get("name") or "")
            call_id = str(tool.get("id") or "")
            status = str(tool.get("status") or ("error" if ev.get("success") is False else "success"))
            result_text = tool.get("result") if isinstance(tool.get("result"), str) else ""
            found = False
            for b in reversed(self.blocks):
                if (
                    b.get("type") == "tool_call"
                    and b.get("status") == "pending"
                    and (b.get("id") == call_id if call_id else not name or b.get("name") == name)
                ):
                    b["status"] = status
                    b["duration_ms"] = int(tool.get("durationMs") or 0)
                    b["result"] = {
                        "ok": status in ("success", "done"),
                        "data": result_text,
                        "hint": str(tool.get("hint") or ""),
                    }
                    if isinstance(tool.get("fileEdit"), dict):
                        b["file_edit"] = _owned(tool["fileEdit"])
                    if isinstance(tool.get("fileEdits"), list):
                        b["file_edits"] = _owned(tool["fileEdits"])
                    found = True
                    break
            if not found:
                self.blocks.append(
                    {
                        "type": "tool_call",
                        "id": call_id or name or f"tool:{len(self.blocks)}",
                        "name": name or "tool",
                        "arguments": _owned(tool.get("arguments")) if isinstance(tool.get("arguments"), dict) else {},
                        "status": status,
                        "duration_ms": int(tool.get("durationMs") or 0),
                        "result": {
                            "ok": status in ("success", "done"),
                            "data": result_text,
                            "hint": str(tool.get("hint") or ""),
                        },
                        **(
                            {"file_edit": _owned(tool["fileEdit"])}
                            if isinstance(tool.get("fileEdit"), dict)
                            else {}
                        ),
                        **({"file_edits": _owned(tool["fileEdits"])} if isinstance(tool.get("fileEdits"), list) else {}),
                    }
                )
            self._flush_soon()


def _emit_assistant(
    conv: Conversation,
    *,
    agent_id: str,
    reply: str,
    push: PushFn,
    run_id: str,
    ok: bool = True,
    error: str = "",
    terminal_session_id: str = "",
    status: str = "done",
    streamed: bool = False,
    blocks: list[dict[str, Any]] | None = None,
    requested_mode: str = "",
    effective_mode: str = "",
    images_since: float = 0.0,
    live: Any = None,
) -> dict[str, Any]:
    """The turn's last save and its closing events. *live*: ``_TurnCheckpoint.last_save()``."""
    from frontend.ui_web.chats.saves import save_conversation, upsert_in_flight_assistant

    mode_metadata = {"requested_mode": requested_mode, "effective_mode": effective_mode}
    original_push = push

    def push(event: dict[str, Any]) -> None:
        original_push({**event, **mode_metadata})

    text = (reply or "").strip()
    if not text and not blocks and not ok:
        text = (
            f"{agent_id} finished with no captured reply."
            + (f"\n\n{error}" if error else "")
        )
    if not streamed:
        chunk = 80
        for i in range(0, len(text), chunk):
            push({"type": "text_delta", "text": text[i : i + chunk], "conv_id": conv.id, "run_id": run_id})
    msg: dict[str, Any] = {
        "role": "assistant",
        "content": text,
        "text": text,
        "ts": time.time(),
        "coding_agent": agent_id,
        "run_id": run_id,
        "terminal_session_id": terminal_session_id or "",
        **mode_metadata,
    }
    # Interleaved thinking/text/tool_call steps in the embedded agent's format,
    # so the turn's tool steps survive a panel reload (load_messages rebuilds
    # the rows from these, exactly like embedded-ducky turns).
    if blocks:
        msg["blocks"] = [
            {**block, "status": "cancelled",
             "result": {"ok": False, "data": "", "hint": "Run ended before this tool returned."}}
            if block.get("type") == "tool_call" and block.get("status") in ("pending", "running")
            else dict(block)
            for block in blocks
        ]
    if images_since:
        # Pictures the agent made this turn (Ducky image tools, Codex's own) show inline.
        try:
            from frontend.ui_web.generated_images import turn_attachments

            pictures = turn_attachments(conv.id, images_since)
        except Exception:
            pictures = []
        if pictures:
            msg["attachments"] = pictures
    if not ok:
        msg["incomplete"] = True
        if error:
            msg["error"] = error
    upsert_in_flight_assistant(conv, msg, run_id=run_id, **({} if live is None else {"live": live}))
    if terminal_session_id:
        conv.terminal_session_id = terminal_session_id
    # Written before the app hears "final": in an agent host the app reads the database
    # itself, and a queued reply left it the last checkpoint, shown as "Interrupted".
    save_conversation(conv, wait=True)
    _notify_saved(conv.id, final=True)
    from frontend.ui_web.agent_turns.state import close_changeset_run

    if ok:
        push({"type": "assistant_done", "conv_id": conv.id, "run_id": run_id})
        push({"type": "agent_stopped", "reason": "done", "conv_id": conv.id, "run_id": run_id})
        close_changeset_run(run_id, "done")
        # Same as embedded path: private DM with a group member → hub note.
        try:
            from frontend.ui_web.group_orchestrator import announce_private_member_talk

            announce_private_member_talk(conv.id, push=push)
        except Exception:
            pass
    else:
        push(
            {
                "type": "error",
                "text": error or f"{agent_id} failed",
                "conv_id": conv.id,
                "run_id": run_id,
                "kept_partial": True,
            }
        )
        stop_reason = status if status in ("needs_login", "timeout", "cancelled") else "error"
        push(
            {
                "type": "agent_stopped",
                "reason": stop_reason,
                "detail": error or f"{agent_id} {stop_reason}",
                "conv_id": conv.id,
                "run_id": run_id,
            }
        )
        close_changeset_run(run_id, stop_reason)
    return {
        "ok": ok,
        "run_id": run_id,
        "reply": text,
        "terminal_session_id": terminal_session_id,
        "error": error,
        "status": status,
        **mode_metadata,
    }


_CLI_NAMES = {"claude_code": "claude", "claude": "claude", "codex": "codex",
              "gemini": "gemini", "gemini_cli": "gemini"}


def linux_cli(agent_id: str, cli_path: str, env: dict[str, str]) -> str:
    """Linux and macOS: put the login PATH (nvm, ~/.local/bin, ~/.npm-global, Homebrew) in ``env`` and
    resolve the agent's CLI on it, so a desktop-launched app finds ``claude``/``codex``/``gemini``."""
    from backend.mcp_plugins.login_path import login_path, which

    env["PATH"] = login_path(env.get("PATH"))
    if cli_path:
        return cli_path
    return which(_CLI_NAMES.get(agent_id, agent_id), env["PATH"])


def _agent_host_env() -> dict[str, str]:
    """In an agent host: the env with which the ``uefn`` server asks this host for steer and
    question checks (D20); {} outside one."""
    from frontend.agent_host import steer_host

    return steer_host.mcp_env()


def _add_agent_host_env(mcp_path: Any) -> None:
    """Add :func:`_agent_host_env` to a written config. Turns pass it to
    ``write_uefn_mcp_config`` instead, which writes the file once."""
    env = _agent_host_env()
    if not env:
        return
    data = json.loads(Path(mcp_path).read_text(encoding="utf-8"))
    uefn = (data.get("mcpServers") or {}).get("uefn")
    if isinstance(uefn, dict):
        uefn["env"] = {**(uefn.get("env") or {}), **env}
        Path(mcp_path).write_text(json.dumps(data), encoding="utf-8")


def merge_steered_blocks(final: list[dict[str, Any]], live: list[dict[str, Any]]) -> None:
    """Put the person's mid-turn messages into the adapter's final blocks, after the tool
    call that handed them over (the adapter's own blocks never carry them)."""
    for block in live:
        if block.get("type") != "user":
            continue
        after = block.get("after") or ""
        at = next((i + 1 for i, b in enumerate(final)
                   if after and b.get("type") == "tool_call" and b.get("id") == after), len(final))
        while at < len(final) and final[at].get("type") == "user":
            at += 1
        final.insert(at, dict(block))


def _has_user_blocks(blocks: list[dict[str, Any]]) -> bool:
    """The adapter put the person's mid-turn messages in its blocks itself."""
    return any(block.get("type") == "user" for block in blocks)


def run_coding_agent_message(
    conv: Conversation,
    user_text: str,
    *,
    model: str,
    push: PushFn,
    run_id: str = "",
    timeout_s: float = 0.0,
    cancel: threading.Event | None = None,
    mode: str = "agent",
    compact_first: bool = False,
    cold_start: bool = False,
) -> dict[str, Any]:
    from backend.workspace.ai_ignore import current_policy, protection_lock
    from frontend.ui_web.live_agent_runs import add_live_run_id, discard_live_run_id
    rid = run_id or str(uuid.uuid4())
    try:
        mode = normalize_coding_mode(mode)
    except ValueError as exc:
        error = str(exc)
        metadata = {"requested_mode": str(mode), "effective_mode": "", "run_id": rid}
        push({"type": "error", "text": error, "conv_id": conv.id, **metadata})
        push({"type": "agent_stopped", "reason": "error", "detail": error, "conv_id": conv.id, **metadata})
        return {"ok": False, "error": error, **metadata}
    original_push = push

    def push(event: dict[str, Any]) -> None:
        original_push({"effective_mode": "", **event, "requested_mode": mode})

    with protection_lock:
        if current_policy().strict:
            error = ("AI_FILE_PROTECTION: Strict protection blocks external coding agents "
                     "because they have direct filesystem access. To use this agent, "
                     "use Turn off Strict protection below, or open Settings > General > Permissions and rules "
                     "> AI ignore list and turn off Strict protection (saved immediately). "
                     "External agents can bypass file rules with this off. "
                     "To keep Strict protection, use an embedded Ducky model.")
            discard_live_run_id(rid)
            push({"type": "error", "text": error, "conv_id": conv.id, "run_id": rid})
            push({"type": "agent_stopped", "reason": "error", "detail": error, "conv_id": conv.id, "run_id": rid})
            return {"ok": False, "error": error, "run_id": rid,
                    "requested_mode": mode, "effective_mode": ""}
        add_live_run_id(rid)
    from backend.agent.coding_agents.stall_notice import StallNotice

    # Setup (agent detect, plugin login check, prompt build) once hung with no event at all:
    # the chat sat on "Starting" forever. The notice names the step and stops a stuck one.
    stop_event = cancel if cancel is not None else threading.Event()

    def stuck(step: str) -> None:
        detail = (f"Ducky stopped this turn: it was stuck on \"{step}\" for "
                  f"{int(stall.stuck_after_s)}s before the agent started. Send your message again.")
        push({"type": "error", "text": detail, "conv_id": conv.id, "run_id": rid})
        push({"type": "agent_stopped", "reason": "error", "detail": detail,
              "conv_id": conv.id, "run_id": rid})
        stop_event.set()

    stall = StallNotice(conv.id, rid, on_stuck=stuck)
    stall.set_step("getting ready")
    push = stall.wrap(push)
    stall.start()
    try:
        outcome = _run_coding_agent_message(
            conv, user_text, model=model, push=push, run_id=rid,
            timeout_s=timeout_s, cancel=stop_event, mode=mode, stall=stall,
            compact_first=compact_first, cold_start=cold_start,
        )
        return {"effective_mode": "", **outcome, "requested_mode": mode}
    finally:
        stall.stop()
        discard_live_run_id(rid)


def _waited_s(conv: Conversation, now: float) -> float:
    """Seconds since the message this turn answers was saved; 0 when it has no plausible time."""
    last = next((m for m in reversed(conv.messages or []) if m.get("role") == "user"), None)
    try:
        waited = now - float((last or {}).get("ts") or 0)
    except (TypeError, ValueError):
        return 0.0
    return waited if 0 < waited < 600 else 0.0  # a resumed turn's message can be hours old


def _run_coding_agent_message(
    conv: Conversation,
    user_text: str,
    *,
    model: str,
    push: PushFn,
    run_id: str = "",
    timeout_s: float = 0.0,
    cancel: threading.Event | None = None,
    mode: str = "agent",
    stall: Any = None,
    compact_first: bool = False,
    cold_start: bool = False,
) -> dict[str, Any]:
    """Execute one external coding-agent turn; persist assistant reply on conv.

    ``timeout_s`` <= 0 means no wall-clock limit — the CLI runs until it finishes
    or the user cancels. Long UEFN builds must not be killed at 15 minutes.
    """
    turn_started = time.time()  # pictures made for this chat from now on show in the reply
    agent_id = normalize_coding_agent(getattr(conv, "coding_agent", None) or "ducky")
    if agent_id == "ducky":
        return {"ok": False, "error": "not an external coding agent"}

    adapter = get_adapter(agent_id)
    if adapter is None:
        return {"ok": False, "error": f"unknown coding agent: {agent_id}"}
    if stall is None:
        from backend.agent.coding_agents.stall_notice import StallNotice

        stall = StallNotice(conv.id, run_id)
    stall.label = adapter.label
    stall.stage("settings", before_s=_waited_s(conv, turn_started))

    try:
        mode_kwargs = coding_mode_launch_kwargs(adapter, mode)
    except ValueError as exc:
        error = str(exc)
        push({"type": "error", "text": error, "conv_id": conv.id, "run_id": run_id})
        push({"type": "agent_stopped", "reason": "error", "detail": error, "conv_id": conv.id, "run_id": run_id})
        return {"ok": False, "error": error, "run_id": run_id}

    settings = PanelSettings.load()
    apply_workspace_env(settings.uefn_project_root)
    cfg = coding_agent_cfg(settings, agent_id)
    if not cfg.get("enabled", True):
        error = f"{adapter.label} is disabled in Settings → LLMs"
        push({"type": "error", "text": error, "conv_id": conv.id, "run_id": run_id})
        push({"type": "agent_stopped", "reason": "error", "detail": error, "conv_id": conv.id, "run_id": run_id})
        return {"ok": False, "error": "disabled"}

    stall.set_step(f"finding {adapter.label}")
    # An adapter's quicker look before a turn, where it has one (``detect`` is Settings' Check).
    info = (getattr(adapter, "detect_for_turn", None) or adapter.detect)(settings)
    if not info.available:
        push({"type": "error", "text": info.status, "conv_id": conv.id, "run_id": run_id})
        push({"type": "agent_stopped", "reason": "error", "detail": info.status, "conv_id": conv.id, "run_id": run_id})
        return {"ok": False, "error": info.status}

    rid = run_id or str(uuid.uuid4())
    project_root = (settings.uefn_project_root or "").strip()
    effective_mode = ""
    original_push = push

    def push(event: dict[str, Any]) -> None:
        if event.get("type") == "context_tokens":
            # The session size after a step: for the mid-turn context checkpoint, not the panel.
            from backend.agent.coding_agents.session_refresh import note_live_tokens

            note_live_tokens(conv.id, event.get("tokens"))
            # The backend runs most tools: it puts the checkpoint on their results.
            original_push({**event, "conv_id": conv.id})
            return
        out = {**event, "requested_mode": mode, "effective_mode": effective_mode}
        if event.get("type") == "tool_done":
            # A big edit reaches the window as its path and line counts, as a saved row
            # does: the window kept every edited file's texts for the whole turn. The
            # checkpoint (wrapped below) keeps them; the card reads them by the call's id.
            import frontend.ui_web.panel_api  # noqa: F401  # first: messages alone is an import cycle
            from frontend.ui_web.panel_chats.messages import trim_file_edits

            trim_file_edits([out])
        original_push(out)

    ckpt = _TurnCheckpoint(conv, agent_id, rid, project_root=project_root or None,
                           requested_mode=mode)
    push = ckpt.wrap(push)

    def emit_assistant(*args: Any, **kwargs: Any) -> dict[str, Any]:
        ckpt.close()
        # Hooks cannot supply their own identity for this core-owned request.
        return _emit_assistant(*args, **{**kwargs, "requested_mode": mode,
                                       "effective_mode": effective_mode, "live": ckpt.last_save()})

    from backend.bridge import set_port_override
    from frontend.settings import UEFN_LISTENER_PORT

    set_port_override(UEFN_LISTENER_PORT)
    # No listener status read per turn (2026-11-03): a UEFN tool finds out when it's called.
    cwd = project_root or "."
    cli_path = str(cfg.get("cli_path") or "")

    from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration

    reg = get_coding_agent_registration(agent_id) or {}

    prompt_text = user_text
    before_launch = reg.get("before_launch")
    if callable(before_launch):
        # A login can wait on the person: shown, never auto-stopped.
        stall.set_step(f"checking the {adapter.label} login", can_stop=False)
        auth_result = before_launch(
            conv=conv,
            user_text=user_text,
            cli_path=cli_path,
            cwd=cwd,
            push=push,
            run_id=rid,
            agent_id=agent_id,
            emit_assistant=emit_assistant,
        )
        if isinstance(auth_result, dict) and "__run_prompt__" in auth_result:
            prompt_text = str(auth_result["__run_prompt__"] or user_text)
            push(
                {
                    "type": "status",
                    "text": f"{adapter.label} logged in — continuing…",
                    "conv_id": conv.id,
                    "run_id": rid,
                }
            )
        elif auth_result is not None:
            return {**auth_result, "requested_mode": mode, "effective_mode": effective_mode}

    stall.set_step("loading the chat session")
    # A team chat whose session re-read millions of tokens per turn starts this one fresh.
    fresh_handoff = ""
    if adapter.capabilities.resume:
        from backend.agent.coding_agents.session_refresh import fresh_session_handoff, start_fresh

        fresh_handoff = fresh_session_handoff(conv)
        if fresh_handoff:
            start_fresh(conv)
            push({"type": "status", "text": "Starting a fresh session: the last one got too big.",
                  "conv_id": conv.id, "run_id": rid})
    cold_compact = False
    if adapter.capabilities.resume and not fresh_handoff:
        from backend.agent.coding_agents.session_refresh import take_agent_request

        # The agent's own ducky_fresh_session / ducky_compact_session, or Ducky's compact
        # after an unanswered context checkpoint (compact_first).
        fresh_handoff, asked_compact = take_agent_request(conv)
        if fresh_handoff:
            start_fresh(conv)
            push({"type": "status", "text": "Starting a fresh session, as the agent asked.",
                  "conv_id": conv.id, "run_id": rid})
        elif asked_compact or compact_first:
            if agent_id == "claude_code":
                cold_compact = True
            else:  # only Claude Code compacts in place: the others start clean
                from backend.agent.coding_agents.session_refresh import asked_fresh_text

                fresh_handoff = asked_fresh_text("Your session was compacted to free room; read the plan and its notes to carry on.", conv)
                start_fresh(conv)
            push({"type": "status", "text": "Compacting the session before this turn.",
                  "conv_id": conv.id, "run_id": rid})
        elif cold_start:
            from backend.agent.coding_agents.session_refresh import cold_start_handoff

            fresh_handoff = cold_start_handoff(conv)
            start_fresh(conv)
            push({"type": "status", "text": "Starting a fresh session: reloading the old one would use much of this Claude Pro limit.",
                  "conv_id": conv.id, "run_id": rid})
    session_id = (
        drop_dead_claude_session(conv, agent_id, project_root)
        if adapter.capabilities.resume
        else ""
    )

    image_paths = collect_image_paths(conv, project_root)

    from backend.agent.coding_agents.session_refresh import take_rewound

    memory_task = prompt_text[:2000]  # the person's message, before any history prefix
    # Restart from here dropped the session: the new one starts from the kept messages.
    if not adapter.capabilities.resume or (not session_id and take_rewound(conv.id)):
        history_prefix = build_history_prefix(conv)
        if history_prefix:
            prompt_text = history_prefix + prompt_text

    from backend.agent.coding_agents.mcp_inject import deployed_skill_packs

    stall.set_step("building the system prompt")
    skills_dir, skill_names = deployed_skill_packs(agent_id)
    system_prompt = bootstrap_system_prompt(
        project_root=project_root,
        conv_id=conv.id,
        ducky_name=(conv.ducky_name or "").strip(),
        ducky_personality=(conv.ducky_personality or "").strip(),
        skills_dir=skills_dir,
        skill_names=skill_names,
        native_skills=bool(reg.get("native_skills")),
    )
    from frontend import __version__

    prompt_text = inject_bootstrap_if_stale(
        conv,
        prompt_text,
        system_prompt,
        app_version=__version__,
        session_id=session_id,
        agent_id=agent_id,
    )
    if fresh_handoff:
        prompt_text = fresh_handoff + prompt_text
    stall.stage("skill hint")
    try:
        from backend.search.hints import skill_hint

        hint = skill_hint(user_text, conv=conv)
        if hint:
            prompt_text = f"[{hint}]\n\n{prompt_text}"
    except Exception:  # noqa: BLE001 — a hint is optional
        pass
    stall.stage("memory hint")
    memory_line = memory_hint(project_root, conv.id, memory_task)
    stall.stage("run context")
    if memory_line:
        prompt_text = f"[{memory_line}]\n\n{prompt_text}"
    prompt_text = permission_note(conv.id) + prompt_text
    from frontend.ui_web.workspace_bootstrap import build_journal, build_run_context, record_external_edits

    run_ctx = build_run_context(conv, run_id=rid, model=(model or conv.model or ''), coding_agent=agent_id)
    from backend.agent.coding_agents.file_changes import TurnFileChanges
    from frontend.ui_web import steer

    # Set up inside the try: a setup step that raised (a config write, launch_env) used to
    # leave steer bound to a dead push, the MCP config on disk and no agent_stopped.
    file_changes: Any = None
    mcp_path: Path | None = None
    prompt_path: Path | None = None
    try:
        stall.stage("file snapshot")
        file_changes = TurnFileChanges(cwd, run_ctx, build_journal())
        push = file_changes.wrap(push)
        stall.stage("tool config")
        from backend.agent.coding_agents.proc_exec import own_words

        shown, last = push, ""

        def push(event: dict[str, Any]) -> None:
            nonlocal last
            said = own_words(conv.id, event)  # Ducky's words beside a message are for the agent only
            if said is None and last == "text_delta":
                # The agent's answer ends here and it goes on: two paragraphs, not one run-on line.
                said = {"type": "text_delta", "text": "\n\n", "conv_id": conv.id, "run_id": rid}
            if said is None:
                return
            if said.get("type") in ("text_delta", "thinking", "tool", "tool_done", "user_steered"):
                last = said["type"]
            shown(said)

        steer.bind_run(conv.id, push)
        from frontend.ui_web.live_agent_runs import set_live_writer

        # Native Edit/Write hits disk outside the writer pipeline. The watcher
        # must pin those files to this duck, not "You".
        set_live_writer(rid, run_ctx.as_writer())
        mcp_path = write_uefn_mcp_config(conv_id=conv.id, settings=settings, identity=run_ctx,
                                         uefn_env=_agent_host_env())
        prompt_path = write_prompt_file(prompt_text, conv_id=conv.id)
        env = launch_env(
            prompt=prompt_text,
            prompt_file=prompt_path,
            system_prompt=system_prompt,
            conv_id=conv.id,
            project_root=project_root,
            extra={**_thinking_env(agent_id, getattr(conv, "thinking_effort", "")),
                   "DUCKY_REQUESTED_MODE": mode,
                   **({"DUCKY_COMPACT_FIRST": "1"} if cold_compact else {}),
                   **_team_cache_env(agent_id, conv.id),
                   **_account_env(agent_id, conv.id)},
            identity=run_ctx,
        )
        from backend.mcp_plugins.login_path import IS_POSIX

        if IS_POSIX:
            cli_path = linux_cli(agent_id, cli_path, env)
        # The CLI is next: from here a quiet stream is the model or a tool, never a stuck setup.
        stall.set_step("")

        launch_model = _normalize_launch_model(
            agent_id, (model or conv.model or "").strip()
        )
        if not launch_model:
            err = (
                f"No model selected for {agent_id}. "
                "Pick one on this chat or Ducky profile."
            )
            push({"type": "error", "text": err, "conv_id": conv.id, "run_id": rid})
            push({"type": "agent_stopped", "reason": "error", "detail": err, "conv_id": conv.id, "run_id": rid})
            return {"ok": False, "error": err, "run_id": rid}
        from frontend.ui_web.chats.saves import park_messages

        # The prompt is built: from here on the turn needs only its own reply.
        stall.stage("saving")
        park_messages(conv, rid)
        ckpt.seed()
        stall.stage("launch")
        from backend.agent.coding_agents.readiness import launch_with_ready_tools

        _register_stop(adapter, conv.id, rid, push)
        _register_messages(adapter, conv.id)
        _register_helpers(adapter, conv.id)

        result = launch_with_ready_tools(adapter,
            prompt=prompt_text,
            system_prompt=system_prompt,
            cwd=cwd,
            conv_id=conv.id,
            model=launch_model,
            mcp_config_path=str(mcp_path),
            extra_args=str(cfg.get("default_args") or ""),
            cli_path=cli_path,
            env=env,
            push=push,
            session_id=session_id,
            run_id=rid,
            cancel=cancel,
            timeout_s=float(timeout_s),
            image_paths=image_paths,
            **mode_kwargs,
        )
        if not isinstance(result, CodingAgentLaunchResult):
            raise ValueError("Coding agent returned an invalid launch result")
        if result.blocks is not None:
            result.blocks[:] = [b for b in (own_words(conv.id, block) for block in result.blocks) if b is not None]
        file_changes.enrich_blocks(result.blocks)
        # An adapter that took the messages itself has them in its blocks, where they came in.
        if result.blocks is not None and not _has_user_blocks(result.blocks):
            merge_steered_blocks(result.blocks, ckpt.blocks)
        result.requested_mode = mode
        # Compatibility inference only, not proof of enforced permissions.
        # Restricted requests and nonempty mismatches never receive a fallback.
        if mode == "agent" and result.ok and result.effective_mode == "":
            result.effective_mode = "agent"
        effective_mode = getattr(result, "effective_mode", "")
        if effective_mode != mode and (result.ok or effective_mode):
            result.ok = False
            result.status = "error"
            result.error = (
                f"{adapter.label} did not confirm requested {mode} mode "
                f"(effective mode: {effective_mode or 'unknown'})"
            )
        ckpt.effective_mode = effective_mode
    except Exception as exc:
        ckpt.flush(error=str(exc), force=True)
        record_coding_agent_usage(conv, agent_id, model, None, push=push)
        push({"type": "error", "text": str(exc), "conv_id": conv.id, "run_id": rid})
        push({"type": "agent_stopped", "reason": "error", "detail": str(exc), "error_class": type(exc).__name__,
              "conv_id": conv.id, "run_id": rid})
        return {"ok": False, "error": str(exc), "run_id": rid}
    except BaseException:
        # Persist partial work without converting cancellation/control flow
        # into an ordinary adapter failure.
        ckpt.flush(error="Interrupted", force=True)
        raise
    finally:
        from backend.agent.coding_agents import proc_exec

        proc_exec.set_stop_requester(conv.id, None)
        proc_exec.set_message_sender(conv.id, None)
        proc_exec.set_helper_stopper(conv.id, None)
        ckpt.close()
        steer.end_run(conv.id)
        if file_changes is not None:
            file_changes.close("done" if "result" in locals() and getattr(result, "ok", False) else "error")
        for path in (mcp_path, prompt_path):
            if path is None:
                continue
            try:
                path.unlink(missing_ok=True)
            except OSError:
                pass

    # Persist whatever session id the plugin returned. How it resumes is plugin-owned.
    if adapter.capabilities.resume:
        new_sid = (result.upstream_session_id or "").strip()
        # A run stopped or timed out before it reported a session has none to give: the one
        # this turn started on is still there for the next turn. An error clears it as before
        # (a stale resume id must go).
        kept = not new_sid and result.status in ("cancelled", "timeout")
        if new_sid != session_id and not kept:
            store_session_id(conv, agent_id, new_sid)

    # Record the CLI's REAL token usage/cost so each chat's Context panel shows
    # what the coding agent actually spent — not the embedded ducky's estimate.
    record_coding_agent_usage(conv, agent_id, model, result, push=push)
    # The CLI edited files in its own process; attribute those versions to this run.
    try:
        record_external_edits(result.blocks, run_ctx)
    except Exception:  # noqa: BLE001 - attribution must never fail the turn
        _log.warning("could not record the agent's edits for run %s", rid, exc_info=True)

    reply = (result.reply_text or "").strip()
    if not reply and not result.blocks and result.output_tail:
        # Raw-tail salvage only when the turn produced nothing structured —
        # with blocks present an empty final text is legitimate.
        reply = result.output_tail.strip()[-8000:]

    on_needs_login = reg.get("on_needs_login")
    if callable(on_needs_login) and not result.ok and result.status == "needs_login":
        outcome = on_needs_login(
            conv=conv,
            user_text=prompt_text,
            cli_path=cli_path,
            cwd=cwd,
            push=push,
            run_id=rid,
            agent_id=agent_id,
            reply=reply,
            result=result,
            emit_assistant=emit_assistant,
        )
        return {**outcome, "requested_mode": mode, "effective_mode": effective_mode}

    return _emit_assistant(
        conv,
        agent_id=agent_id,
        reply=reply,
        push=push,
        run_id=rid,
        ok=result.ok,
        error=result.error or "",
        terminal_session_id=result.terminal_session_id or "",
        status=result.status or ("done" if result.ok else "error"),
        streamed=result.streamed,
        blocks=result.blocks,
        requested_mode=mode,
        effective_mode=effective_mode,
        images_since=turn_started,
        live=ckpt.last_save(),
    )
