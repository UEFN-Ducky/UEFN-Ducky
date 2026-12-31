"""Old chats recapture rules / tools / bootstrap after an EXE bump."""

from __future__ import annotations

from types import SimpleNamespace


def test_drift_includes_live_rules_and_tool_index():
    from backend.agent.prompt_cache import _drift_lines

    live = {
        "rules": "NEW RULES BODY",
        "tool_index": "NEW TOOL INDEX",
        "skill": "same skill",
        "mcp": "same mcp",
    }
    frozen = {
        "rules": "old rules",
        "tool_index": "old tools",
        "skill": "same skill",
        "mcp": "same mcp",
    }
    lines = _drift_lines(live, frozen)
    text = "\n".join(lines)
    assert "### Updated rules" in text
    assert "NEW RULES BODY" in text
    assert "### Updated tool index" in text
    assert "NEW TOOL INDEX" in text
    assert "Updated skill" not in text
    assert "Updated MCP" not in text


def test_inject_bootstrap_on_stale_resume():
    from backend.agent.coding_agents.runner import inject_bootstrap_if_stale

    conv = SimpleNamespace(rules_app_version="")
    out = inject_bootstrap_if_stale(
        conv,
        "user said hi",
        "FULL BOOTSTRAP",
        app_version="2.0.0",
        session_id="sess-1",
    )
    assert "FULL BOOTSTRAP" in out
    assert "user said hi" in out
    assert conv.rules_app_version == "2.0.0"
    again = inject_bootstrap_if_stale(
        conv,
        "next",
        "FULL BOOTSTRAP",
        app_version="2.0.0",
        session_id="sess-1",
    )
    assert again == "next"


def test_inject_bootstrap_stamps_new_session_without_dup():
    from backend.agent.coding_agents.runner import inject_bootstrap_if_stale

    conv = SimpleNamespace(rules_app_version="")
    out = inject_bootstrap_if_stale(
        conv,
        "user said hi",
        "FULL BOOTSTRAP",
        app_version="2.0.0",
        session_id="",
    )
    assert out == "user said hi"
    assert conv.rules_app_version == "2.0.0"


def test_claude_resume_is_stamped_not_pasted():
    """Claude Code re-appends the system prompt every launch: a paste would be a second copy."""
    from backend.agent.coding_agents.runner import inject_bootstrap_if_stale

    conv = SimpleNamespace(rules_app_version="1.0.0")
    out = inject_bootstrap_if_stale(conv, "next", "FULL BOOTSTRAP", app_version="2.0.0",
                                    session_id="sess-1", agent_id="claude_code")
    assert out == "next"
    assert conv.rules_app_version == "2.0.0"
    codex = SimpleNamespace(rules_app_version="1.0.0")
    assert "FULL BOOTSTRAP" in inject_bootstrap_if_stale(codex, "next", "FULL BOOTSTRAP", app_version="2.0.0",
                                                         session_id="sess-1", agent_id="codex")
