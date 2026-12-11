"""An agent's own session: start fresh after this turn, or compact before the next one."""

from __future__ import annotations

from backend.server import mcp
from backend.util.json_util import tool_json


def _me() -> str:
    from backend.tools.panel import ducky_panel

    return ducky_panel._resolve_sender("")


@mcp.tool()
def ducky_fresh_session(handoff: str, pretty: bool = False) -> str:
    """Start yourself fresh after this turn: your next turn runs in a new session of this same
    chat, opening with ``handoff`` and your task. History, plan, lane and approvals stay.

    Write the handoff yourself: goal, what is done, files touched, decisions, next steps,
    blockers. Use it when your context is long and the rest of the work doesn't need it.
    Ducky applies it at your next turn, never mid-turn: finish this step's edits and end
    your turn. Ducky starts that turn right away and you carry on. It answers a context
    checkpoint.
    """
    text = (handoff or "").strip()
    if not text:
        raise ValueError("handoff must not be empty")
    me = _me()
    if not me:
        raise ValueError("No calling chat: only an agent can ask for its own fresh session.")
    from frontend.ui_web.context_limit import request_fresh

    request_fresh(me, text)
    return tool_json({"status": "after_this_turn", "conv_id": me, "handoff_chars": len(text)}, pretty=pretty)


@mcp.tool()
def ducky_compact_session(reason: str = "", pretty: bool = False) -> str:
    """Compact your own session before your next turn: it is summarized and resumes smaller,
    in this same chat. Plan, notes, project memory and files stay; exact earlier text and tool
    output leave your context, and ``ducky_read_chat(<your chat id>, query=...)`` finds them
    in the chat's full history.

    Use it to answer a context checkpoint, or whenever your early context is no longer
    needed. Tick finished steps and write open findings into the step's notes first, then
    finish this step's edits and end your turn. Ducky starts your next turn right away,
    compacted, and you carry on.
    """
    me = _me()
    if not me:
        raise ValueError("No calling chat: only an agent can compact its own session.")
    from frontend.ui_web.context_limit import request_compact

    request_compact(me, reason)
    return tool_json({"status": "before_next_turn", "conv_id": me}, pretty=pretty)
