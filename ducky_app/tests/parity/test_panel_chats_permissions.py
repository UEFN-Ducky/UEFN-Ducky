"""``panel_chats/permissions.rs`` against ``panel_chats/permissions.py`` and
``permission_prompt.chat_permissions``, on one shared ducky.db. A plugin agent's modes come
from the plugin host, so the pop-up's state is compared through
``/__rs/panel_chats/chat_permissions`` with that agent's info given. Skips until the
backend serves it."""

from __future__ import annotations

import pytest

from backend.agent.coding_agents import base
from backend.store.repos import chats
from backend.tools.panel import permission_prompt as prompt

from .parity_harness import check_same, plain

_LIST = "_no_project"


def _chat(conv_id: str, **fields) -> dict:
    return {"id": conv_id, "title": "Chat " + conv_id, "folder_id": "", "created": 10.0, "updated": 20.0, "sort_order": 1.0, **fields}


@pytest.fixture
def seeded(rust_store):
    from frontend.ui_web.chats import store

    store._repo()
    for doc in (_chat("c1"), _chat("c2", title=""), _chat("kid", parent_conv_id="c1")):
        chats.conv_save(_LIST, doc, messages=None)
    return rust_store


def _rust(rust_store, function: str, body: dict):
    status, reply = rust_store.request(f"/__rs/panel_chats/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/panel_chats yet")
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


# id -> (label, modes, plugin, agents that ask)
_AGENTS = {
    "ducky": ("Ducky", prompt.MODES, {}, ["Ducky"]),
    "claude_code": ("Claude Code", ("edits", "all"), {"id": "anthropic", "label": "Anthropic", "version": "1.2", "source": "store"}, ["Ducky"]),
    "old_agent": ("Old Agent", ("all",), {}, ["Ducky"]),
    "local_agent": ("Local Agent", ("ask", "all"), {"id": "mine", "label": "Mine", "version": "", "source": "local"}, ["Ducky"]),
    "codex": ("Codex", (), {}, ["Ducky", "Claude Code"]),
}


def _python_state(monkeypatch, conv: str, agent: str) -> dict:
    monkeypatch.setattr(base, "coding_agent_label", lambda aid: _AGENTS[aid][0])
    monkeypatch.setattr(prompt, "_agent_modes", lambda aid: _AGENTS[aid][1])
    monkeypatch.setattr(prompt, "_agent_plugin", lambda aid: _AGENTS[aid][2])
    monkeypatch.setattr(prompt, "_agents_that_ask", lambda: _AGENTS[agent][3])
    return plain(prompt.chat_permissions(conv, agent))


def _rust_state(rust_store, conv: str, agent: str) -> dict:
    label, modes, plugin, ask = _AGENTS[agent]
    info = {"label": label, "modes": list(modes), "plugin": plugin, "agents_that_ask": ask}
    return _rust(rust_store, "chat_permissions", {"conv_id": conv, "agent": agent, "info": info})


# c1 through each approval state the pop-up shows: edits, ask, rules, all (kid inherits it).
_STEPS = [
    lambda: None,
    lambda: prompt.set_permission_mode("c1", "ask"),
    lambda: prompt._remember("c1", "Bash(git status)"),
    lambda: prompt._remember("c1", "Edit(src/a.py)"),
    lambda: prompt.set_permission_mode("c1", "edits"),
    lambda: prompt.set_allow_everything("c1", True),
]


@pytest.mark.parametrize("agent", list(_AGENTS))
def test_the_pop_up_reads_alike(seeded, monkeypatch, agent: str) -> None:
    for step in _STEPS:
        step()
        for conv in ("c1", "kid", "gone", ""):
            assert _rust_state(seeded, conv, agent) == _python_state(monkeypatch, conv, agent), (agent, conv)


def test_the_methods_answer_alike(seeded, python) -> None:
    _rust(seeded, "chat_permissions", {"conv_id": "c1", "agent": "ducky"})  # skips before any write
    calls = [
        ("get_agent_permissions", "c1", ""),
        ("get_agent_permissions", "c1", "ducky"),
        ("set_agent_permission_mode", "c1", "ask", ""),
        ("set_agent_permission_mode", "c1", "bogus", ""),
        ("set_agent_allow_everything", "c1", True),
        ("get_agent_permissions", "kid", ""),
        ("set_agent_permission_mode", "kid", "edits", ""),  # inherited from c1: refused
        ("set_agent_allow_everything", "c1", False),
        ("set_agent_allow_everything", "c2", True),  # untitled: listed as "Chat"
        ("list_saved_agent_permissions",),
        ("remove_agent_permission_rule", "c1", "Bash(ls)", ""),
        ("clear_agent_permission_rules", "c1", ""),
        ("set_agent_permission_mode", "c1", "all", ""),
        ("list_saved_agent_permissions",),
        ("revoke_saved_agent_permission", "c1", "*"),
        ("revoke_saved_agent_permission", "c1", "nothing"),
        ("list_saved_agent_permissions",),
    ]
    prompt._remember("c1", "Bash(ls)")
    prompt._remember("c1", "Read(a)")
    for call in calls:
        # Each call runs on both: the second sees the first's write, which is the same write.
        theirs = python.call(*call)
        ours = seeded.call(*call)
        assert ours == theirs, f"{call}: rust {ours} != python {theirs}"
    assert prompt._rules("c1") == []
    check_same(python, seeded, "get_agent_permissions", "c1", "")
