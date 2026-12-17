"""Which chat a plan tool acts on, and which plans a calling chat may rewrite whole.

Moved out of ``ducky_panel.py`` (its file-size cap); ``ducky_panel`` re-exports every name.
"""

from __future__ import annotations

import os
from typing import Any


def _resolve_plan_chat_id(chat_id: str = "") -> str:
    """Explicit chat_id, else the calling chat, else active embedded conv, else DUCKY_CONV_ID env.

    The shared tool server serves every outside agent from one process, so its
    environment names no chat: the per-call identity does — same order as
    ``_resolve_sender``. Without it Codex's plan ticks failed "chat_id required".
    """
    cid = (chat_id or "").strip()
    if cid:
        return cid
    from backend.workspace import identity as run_identity

    ctx = run_identity.current()
    if ctx is not None and ctx.conv_id:
        return str(ctx.conv_id).strip()
    try:
        from frontend.ui_web.agent_turns.push import get_active_conv_id

        active = get_active_conv_id()
        if active:
            return str(active).strip()
    except Exception:
        pass
    return (os.environ.get("DUCKY_CONV_ID") or "").strip()


def _calling_chat() -> str:
    """The chat whose turn runs this call; "" for the person (no calling chat)."""
    from backend.workspace import identity as run_identity

    ctx = run_identity.current()
    return str(getattr(ctx, "conv_id", "") or "").strip() if ctx is not None else ""


def _other_chats_plan(cid: str, caller: str) -> str:
    """The whole-plan tools change only the calling chat's own plan (Rust ``other_chats_plan``)."""
    if not caller or caller == cid:
        return ""
    return (f"This chat ({caller}) can't rewrite chat {cid}'s plan with this tool. Change its steps with "
            "ducky_plan_add_node / ducky_plan_update_node (your own steps' rules apply there), or ask that chat.")


def _create_refusal(existing: dict[str, Any] | None, cid: str, caller: str) -> str:
    """``ducky_create_plan`` never throws away an open plan (Rust ``create_refusal``)."""
    if existing is None or not caller or str(existing.get("status") or "") in ("archived", "finished", "completed"):
        return ""
    return _other_chats_plan(cid, caller) or (
        f"Chat {cid} already has an open plan. Change it with ducky_update_plan (nodes=… replaces its steps) "
        'or the ducky_plan_*_node tools; close it first (ducky_update_plan status="finished") to start a new one.')
