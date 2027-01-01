"""How long a shared-MCP tool call may run before it is stopped (see shared_mcp._watched).

Tests patch these names on this module: ``call_limit`` reads them at call time.
"""

from __future__ import annotations

import threading
from typing import Any, Callable

# Answered from Ducky's own tool catalog and skill index: a call past this never answers,
# so it is stopped and the agent hears why. Oct 18 2026: a user's agent sat 29 minutes on
# ducky_find_tools; agents (Claude Code) wait on an MCP call with no limit of their own.
QUICK_TOOLS = frozenset({"ducky_get_tools", "ducky_find_tools", "skill_search", "skill_read_subskill"})
QUICK_TOOL_LIMIT_S = 60.0
# Reads that answer in milliseconds. Nov 4 2026: 13 of these hung until Claude Code's
# 1800 s abort; past this limit the agent hears why instead of waiting half an hour.
QUICK_READS = frozenset({
    "ducky_get_plan", "ducky_health", "ducky_get_status", "ducky_agent_list", "ducky_agent_transcript",
    "ducky_agent_inbox", "ducky_list_chats", "ducky_read_chat", "ducky_terminal_read_output",
    "ducky_terminal_list", "ducky_get_errors", "workspace_read_file", "workspace_read_files",
    "workspace_search", "workspace_find", "workspace_file_outline", "workspace_list_dir", "workspace_tree",
    "workspace_git", "project_memory_list", "project_memory_get", "uefn_popups", "uefn_window_list",
})
QUICK_READ_LIMIT_S = 30.0
# A Store plugin or nested MCP tool run through ducky_call_tool: Codex waits on an MCP call
# forever, and 9 of 15 stuck calls on Oct 31 2026 were these. Long enough for a render or
# a 3D generation; a tool that waits by design (WAITS_BY_DESIGN) has no limit. Every other tool
# has this one too, also called directly: a tool on no list could hang for good (Jan 1 2027:
# web_search and ducky_swarm_create took more than 5 min with nothing to end them).
# ponytail: one limit for every such tool; a per-tool limit if a real tool needs longer.
PLUGIN_CALL_LIMIT_S = 900.0
# Epic's UEFN MCP (unreal__*) only gets a backstop here (EPIC_BACKSTOP_EXTRA_S): client_pool
# gives each UEFN call its own deadline (epic_call_limit) and answers with why, without
# cancelling the editor's work.
# Nov 9 2026: 38 unreal__call_tool calls were agent.stuck past 5 min with no answer.
EPIC_CALL_LIMIT_S = 120.0
EPIC_HEAVY_LIMIT_S = 300.0
# Backstop past the heavy deadline for an Epic call that never reached it: that deadline runs
# from the call itself, and the waits before it (the editor lease, the pool loop hop, the port
# probe) had none. Nov 19 2026: two unreal__ calls on 1.2.507 sat past 20 min at where:lease.
# Covers the 90 s lease wait (editor_gateway.LEASE_WAIT_SEC) and a minute more.
EPIC_BACKSTOP_EXTRA_S = 150.0
# Ducky-listener tools that drive one long editor operation. Nov 11 2026: import_asset sat
# past 5 min 10 times, execute_python 6, take_high_res_screenshot 2, with no word to the
# agent. They get the heavy Epic deadline: at it the agent hears why (stall_reason) and that
# the editor's work goes on, so it checks the result instead of sending the job again.
EDITOR_HEAVY_TOOLS = frozenset({"import_asset", "execute_python", "take_high_res_screenshot"})
# A Verse build answers within this, or the agent hears it is still building / behind a popup.
# Nov 9 2026: 26 Verse build/check calls ran past 5 min.
VERSE_BUILD_LIMIT_S = 180.0
VERSE_POPUP_CHECK_S = 60.0
# The whole build or push call: the tool answers first (its build wait above, the Rust
# backend's COMPILE_WHOLE); this stops one that never does. With no limit at all, 7 Rust
# builds ran past 5 min on Dec 11 2026.
VERSE_CALL_LIMIT_S = 240.0
VERSE_BUILD_TOOLS = frozenset({"workspace_compile_verse", "workspace_push_verse_changes"})
# Saving one file: two writes and an edit had no limit and ran past 5 and 20 min on Dec 31 2026.
FILE_WRITE_LIMIT_S = 120.0
FILE_WRITES = frozenset({"workspace_write_file", "workspace_edit_file", "workspace_multi_edit", "workspace_replace_lines"})
# Opening UEFN: 5 of these calls ran past 20 min on Dec 30 and 31 2026.
UEFN_START_LIMIT_S = 1200.0
UEFN_STARTS = frozenset({"ducky_restart_uefn", "ducky_launch_uefn"})
# A web search: the tool answers first with what it has (Rust's tools_web/lookup.rs SEARCH_TIME).
WEB_SEARCH_LIMIT_S = 120.0
# Seating or starting chats: the work goes on past it, so a team is never left half built.
TEAM_START_LIMIT_S = 300.0
TEAM_STARTS = frozenset({"ducky_swarm_create", "ducky_recycle_member", "ducky_send_chat_message", "ducky_spawn_chat"})
# Calls that wait by design (on the person, or a command / workflow / window with its own
# timeout): still recorded where they wait, but not counted as an anonymous agent.stuck,
# which said "stuck" 117 times a day for questions and test suites (Oct 25 2026).
WAITS_BY_DESIGN = frozenset({
    "ducky_ask_user", "ducky_terminal_run", "sandbox_run", "run_workflow", "run_workflow_node",
    "ducky_wait_uefn_ready", "uefn_wait_window", "uefn_logs_wait", "fortnite_client_wait", "playtester_wait",
    "sandbox_image_build", "sandbox_stack_up", "sandbox_kube_apply", "sandbox_k8s_start", "sandbox_k8s_load",
    "sandbox_k8s", "sandbox_models",
    # The person's feedback card, and Claude Code's Allow card.
    "ducky_feedback_card", "ducky_permission_prompt",
    # They wait for the person's yes (ask_first.rs).
    "gmail_send", "gmail_draft_send", "gmail_reply", "gmail_forward", "gmail_trash", "gdrive_trash", "gdrive_share",
    # And for their OK before their screen or mouse is taken (takeover.rs).
    "ducky_ui_show", "ducky_walkthrough_run", "tour_workflow", "show_workflow", "uefn_window_click", "uefn_window_key",
    "uefn_popup_press", "dismiss_uefn_modal", "ducky_app_popup_press", "fortnite_client_move", "ducky_app_popups",
})


def call_limit(inner: str) -> float | None:
    """Seconds a call of the tool ``inner`` may take before it is stopped, called directly or
    through ducky_call_tool; None = no limit (it waits by design)."""
    if inner in QUICK_READS:
        return QUICK_READ_LIMIT_S
    if inner in QUICK_TOOLS:
        return QUICK_TOOL_LIMIT_S
    if inner in EDITOR_HEAVY_TOOLS:
        return EPIC_HEAVY_LIMIT_S
    if inner in VERSE_BUILD_TOOLS:
        return VERSE_CALL_LIMIT_S
    if inner in FILE_WRITES:
        return FILE_WRITE_LIMIT_S
    if inner in UEFN_STARTS:
        return UEFN_START_LIMIT_S
    if inner in TEAM_STARTS:
        return TEAM_START_LIMIT_S
    if inner == "web_search":
        return WEB_SEARCH_LIMIT_S
    if inner.startswith("unreal__"):
        # Unreal Editor calls have no deadline of their own (a build or package runs long).
        return None if _epic_is_unreal_editor() else EPIC_HEAVY_LIMIT_S + EPIC_BACKSTOP_EXTRA_S
    return None if inner in WAITS_BY_DESIGN else PLUGIN_CALL_LIMIT_S


def _epic_is_unreal_editor() -> bool:
    """True when the last Epic port probe found Unreal Editor (never probes: it is free)."""
    try:
        from backend.mcp_plugins import epic

        last = epic._probe_cache.get("result") or {}
        return last.get("epic_mcp_editor") == epic.EDITOR_UNREAL
    except Exception:  # noqa: BLE001 — unknown is UEFN, the common case
        return False


def epic_call_limit(heavy: bool) -> float:
    """Seconds one Epic UEFN call may run before the agent hears why it has not answered."""
    return EPIC_HEAVY_LIMIT_S if heavy else EPIC_CALL_LIMIT_S


def blocking_popup() -> dict[str, Any] | None:
    """The first UEFN popup that holds the editor, else None. Never raises."""
    try:
        from backend.tools.core.uefn_popups import list_popups

        return next((p for p in list_popups() if p.get("blocking")), None)
    except Exception:  # noqa: BLE001 — a failed look is not a popup
        return None


# How long the editor check waits for the listener lock before it calls the editor busy.
# Nov 20 2026: 5 unreal__ calls ran past 20 min; this ping queued behind another command's
# lock (execute_python, an import) with no limit, so the deadline never answered.
_PING_LOCK_WAIT_S = 5.0


def _editor_answers() -> bool:
    """True when the listener's game thread answers a ping within a few seconds; False when
    another command has held the listener lock for ``_PING_LOCK_WAIT_S``."""
    try:
        from backend.bridge import client, send_command

        # ponytail: the lock may be taken again before the ping; stall_reason_bounded caps that.
        if not client._listener_lock.acquire(timeout=_PING_LOCK_WAIT_S):
            return False
        client._listener_lock.release()
        send_command("ping", {}, timeout=5.0)
        return True
    except Exception:  # noqa: BLE001
        return False


def _command_in_window() -> dict[str, Any] | None:
    """The Ducky command that sits inside a UEFN window it opened, else None. Never raises."""
    try:
        from backend.tools.core.uefn_popups import command_in_window

        return command_in_window()
    except Exception:  # noqa: BLE001
        return None


def stall_reason(op: str, limit: float) -> dict[str, Any]:
    """Why an editor call has not answered within ``limit``: popup | editor_busy | no_answer."""
    from frontend import uefn_events

    popup = blocking_popup()
    if popup:
        uefn_events.popup(str(popup.get("title") or ""), "call")
        return {"ok": False, "reason": "popup", "hwnd": hex(int(popup.get("hwnd") or 0)),
                "title": str(popup.get("title") or ""),
                "message": f"{op} is held by a UEFN popup: call uefn_popups, then uefn_popup_press(hwnd, n)."}
    # One of UEFN's own dialogs leaves the main window enabled, so it is no "blocking" popup
    # above; the listener knows its command sits inside a window. Nov 13 2026: this read
    # "game thread is busy ... Wait" for 7 minutes behind a "Message" [OK] box.
    held = _command_in_window()
    if held:
        uefn_events.popup(str(held.get("command") or ""), "call")
        what = f"`{held['command']}`" if held.get("command") else "an editor command"
        return {"ok": False, "reason": "popup", "command": str(held.get("command") or ""),
                "message": f"{op} waits behind {what}, which has sat inside a UEFN window for "
                           f"{float(held.get('seconds') or 0):.0f} s. Do not wait: call uefn_popups, "
                           "then uefn_popup_press(hwnd, n)."}
    if not _editor_answers():
        return {"ok": False, "reason": "editor_busy",
                "message": f"{op} did not answer in {limit:.0f} s and UEFN's game thread is busy: "
                           "its work goes on. Call uefn_popups first; if none is up, wait, then "
                           "check its result before calling again."}
    return _no_answer(op, limit)


def _no_answer(op: str, limit: float) -> dict[str, Any]:
    return {"ok": False, "reason": "no_answer",
            "message": f"{op} did not answer in {limit:.0f} s: its work may go on. Call uefn_popups "
                       "first. Then Check the result: only if it did not happen, retry it ONCE; after "
                       "a second miss use the Ducky fallback tool."}


def canvas_billed_no_answer_message(op: str, limit: float) -> str:
    """Deadline message for a billed Canvas run (RunCard / RefineCard / Canvas Run): never
    suggests retrying, because UEFN keeps running the job and a second run bills again."""
    return (
        f"{op} did not answer in {limit:.0f} s: Canvas generation continues in UEFN and may already be billed. "
        "Call uefn_popups first (a sign-in or terms dialog may be waiting). Do NOT rerun the Card while it is "
        "still running — check it with Canvas ListCards or GetItemResult instead."
    )


# How long the deadline answer may spend finding out why (window list, listener health, ping).
STALL_LOOK_S = 10.0


def stall_reason_bounded(op: str, limit: float, budget: float = STALL_LOOK_S) -> dict[str, Any]:
    """:func:`stall_reason`, or ``no_answer`` once it has looked for ``budget`` s. The look goes
    on on its own thread; nothing waits for it."""
    job = Job(lambda: stall_reason(op, limit))
    if job.done.wait(budget) and job.error is None and isinstance(job.result, dict):
        return job.result
    return _no_answer(op, limit)


class Job:
    """One blocking call run on a daemon thread, so its caller can stop waiting without
    stopping it (the editor op always runs to its end)."""

    def __init__(self, fn: Callable[[], Any]) -> None:
        self.done = threading.Event()
        self.result: Any = None
        self.error: BaseException | None = None
        threading.Thread(target=self._run, args=(fn,), name="editor-job", daemon=True).start()

    def _run(self, fn: Callable[[], Any]) -> None:
        try:
            self.result = fn()
        except BaseException as exc:  # noqa: BLE001 — handed to the waiter
            self.error = exc
        finally:
            self.done.set()


def wait_job(job: Job, limit: float, check_every: float,
             popup: Callable[[], dict[str, Any] | None] = blocking_popup) -> tuple[str, Any]:
    """Wait up to ``limit`` s, looking for a blocking popup every ``check_every`` s and at the
    end. Returns ("done", result), ("popup", popup) or ("timeout", None); re-raises the job's error."""
    waited = 0.0
    while True:
        step = min(check_every, limit - waited)
        if job.done.wait(max(step, 0.0)):
            if job.error is not None:
                raise job.error
            return "done", job.result
        waited += step
        seen = popup()
        if seen:
            return "popup", seen
        if waited >= limit:
            return "timeout", None


def timed_out_message(inner: str, limit: float) -> str:
    """What the agent hears when a call is stopped at its limit. An editor job is not stopped,
    only no longer waited for: the agent hears what holds it (a popup, a busy editor)."""
    if inner in EDITOR_HEAVY_TOOLS or inner.startswith("unreal__"):
        return str(stall_reason_bounded(inner, limit).get("message") or f"{inner} did not answer in {limit:.0f} s.")
    if inner in FILE_WRITES:
        return (f"{inner} did not answer within {limit:.0f} s: the file may still be saved. Read it first, and send the "
                "change again only if it is not there.")
    if inner in UEFN_STARTS:
        return (f"{inner} did not answer within {limit:.0f} s: UEFN may still be opening. Call uefn_popups, then "
                "ducky_wait_uefn_ready. Do not start it again while its window is there.")
    if inner in TEAM_STARTS:
        return (f"{inner} did not answer within {limit:.0f} s: the chats may still be starting. Look with "
                "ducky_agent_list before you send it again, or they start twice.")
    return (f"{inner} did not answer within {limit:.0f} s and was stopped. If this chat asked "
            "the person a question, tools wait for that answer first. Otherwise call it once "
            "more; if it stops again, carry on without it and tell the person.")
