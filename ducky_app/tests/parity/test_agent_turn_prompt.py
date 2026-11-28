"""The system prompt: both backends build the same parts and the same assembled prompt,
byte for byte, from the same inputs (memory index, plan, MCP instructions, plugin blocks,
skills, tool index, protection), so a provider's prompt cache stays warm.

Python's inputs come from other parts of the app; here each is swapped for the value the
Rust probe is given."""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from backend.agent import chat_title, prompt, serialization
from backend.agent.coding_agents import plans
from backend.agent.prompts import platform_text

_BASE = {
    "listener_port": 4200, "project_root": "C:/Islands/Smash", "folder_project": False, "beta": None,
    "skill_text": "# Skill\n- wire it", "compact_skill_text": "skills: verse, uefn", "mode_suffix": "",
    "ducky_name": "R5 Turn loop", "ducky_personality": "Writes Rust.", "local_slim": False,
    "memory": ["C:/Repo", "- a — when b"], "plan_block": "## Plan\n1. one", "plan_protocol": "Tick every step.",
    "mcp_instructions": "  UEFN Ducky tools.  ", "desktop_plugins_block": "## Desktop\n- Blender READY",
    "mcp_plugins_block": "", "needs_name": False, "tool_index_block": "## Tool index\n- ping",
    "strict_protection": False, "toon": True, "platform": "windows", "omit": [],
}
_CASES = [
    {},
    {"needs_name": True, "mode_suffix": "\n\n[Mode: Plan] Discovery only.", "omit": ["mcp", "skill"]},
    {"folder_project": True, "toon": False, "memory": ["C:/Islands/Smash/", ""], "ducky_name": "New Ducky"},
    {"memory": None, "plan_block": "", "ducky_personality": "", "project_root": ""},
    {"local_slim": True, "mode_suffix": "\n\n[Mode: Ask] Plain words.", "beta": [True, True, "Both on."]},
    {"strict_protection": True, "beta": [False, True, "Toolsets only."], "mcp_plugins_block": "## MCP\n- vfx"},
    {"platform": "linux", "omit": ["system", "rules", "personality", "tool_index"]},
    {"platform": "mac", "desktop_plugins_block": ""},
]


def _python(case: dict, monkeypatch) -> dict:
    from backend.agent.toolsets import desktop_plugins, mcp_plugins, tool_index
    from backend.skills import skill_index
    from backend.workspace import ai_ignore
    from frontend import project_kind, uefn_project_beta
    import backend.server as server

    monkeypatch.setattr(platform_text, "IS_LINUX", case["platform"] == "linux")
    monkeypatch.setattr(platform_text, "IS_MAC", case["platform"] == "mac")
    monkeypatch.setattr(project_kind, "is_folder_project", lambda root: case["folder_project"])
    beta = case["beta"]
    monkeypatch.setattr(uefn_project_beta, "read_uefn_beta_access", lambda root: (
        {"ok": True, "python_editor_scripting": beta[0], "uefn_mcp_toolsets": beta[1], "python_and_toolsets": beta[0] and beta[1],
         "agent_note": beta[2]} if beta else {"ok": False}))

    def memory(*args, **kwargs):
        if case["memory"] is None:
            raise RuntimeError("no memory store")
        return tuple(case["memory"])

    monkeypatch.setattr(prompt, "shared_memory_index", memory)
    monkeypatch.setattr(prompt, "_chat_plan", lambda conv_id, root: None)
    monkeypatch.setattr(prompt, "_memory_task", lambda *args: "")
    monkeypatch.setattr(plans, "load_plan_view", lambda cid, root=None: None)
    monkeypatch.setattr(plans, "format_plan_prompt_block", lambda view: case["plan_block"])
    monkeypatch.setattr(plans, "PLAN_PROTOCOL", case["plan_protocol"])
    monkeypatch.setattr(serialization, "tool_result_format", lambda: "toon" if case["toon"] else "json")
    monkeypatch.setattr(server, "mcp", SimpleNamespace(instructions=case["mcp_instructions"]))
    monkeypatch.setattr(desktop_plugins, "enabled_desktop_plugins_prompt_block", lambda: case["desktop_plugins_block"])
    monkeypatch.setattr(mcp_plugins, "enabled_mcp_plugins_prompt_block", lambda: case["mcp_plugins_block"])
    monkeypatch.setattr(skill_index, "build_skill_prompt_compact", lambda sel=None: case["compact_skill_text"])
    monkeypatch.setattr(chat_title, "self_naming_instruction", lambda name, cid="": (
        "\n## Name this Ducky first\nYour FIRST tool call must be ducky_rename_self(title=...). Choose a concise "
        "2–4 word name describing the task in the user's first message. You choose the name yourself as part of "
        "this response; no other model names you. Send it in the same turn as your first real calls (it runs "
        "first), never as a turn of its own.\n") if case["needs_name"] else "")
    monkeypatch.setattr(tool_index, "tool_index_prompt_block_sync", lambda desc_max=0: case["tool_index_block"])
    monkeypatch.setattr(ai_ignore, "current_policy", lambda: SimpleNamespace(strict=case["strict_protection"]))
    parts = prompt.get_system_prompt_parts(
        listener_port=case["listener_port"], project_root=case["project_root"], skill_text=case["skill_text"],
        mode_suffix=case["mode_suffix"], ducky_name=case["ducky_name"], ducky_personality=case["ducky_personality"],
        conv_id="c1" if case["plan_block"] else "", local_slim=case["local_slim"],
    )
    return {"parts": parts, "prompt": prompt.assemble_system_prompt(parts, omit=frozenset(case["omit"]))}


@pytest.mark.parametrize("change", _CASES)
def test_system_prompt_is_byte_identical(rust_store, monkeypatch, change) -> None:
    case = {**_BASE, **change}
    status, ours = rust_store.request("/__rs/agent/turn/prompt", case)
    theirs = _python(case, monkeypatch)
    assert status == 200
    for key in theirs["parts"]:
        assert ours["parts"].get(key) == theirs["parts"][key], key
    assert ours["parts"] == theirs["parts"] and ours["prompt"] == theirs["prompt"]
