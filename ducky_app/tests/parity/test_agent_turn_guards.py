"""The checks on a finished reply: both backends warn about the same invented delegation,
invented files, unverified claims and hand-backs, with the same banners; and read a check
tool's result as passed or failed the same way."""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from backend.agent import delegation_guard, verify_evidence, write_claim_guard

_REPLIES = [
    {"content": "Handing off to a specialist now."},
    {"content": "", "blocks": [{"type": "text", "text": "Delegation underway."}, {"type": "tool_call", "name": "ducky_spawn_chat"}]},
    {"content": "I wrote `Verse/game.verse` and left Verse/other.verse untouched."},
    {"content": "## Inventory\n- **Verse device** / [hud](Content/Verse/hud.verse) — the HUD."},
    {"content": "I created the file. It compiles and is wired."},
    {"content": "Now build Verse and playtest and tell me."},
    {"content": "Should I restart UEFN? It will close the editor."},
    {"content": "Fixed it; tests passed.", "verify_warnings": ["older"]},
    {"content": "Nothing to see here."},
    {},
]
_TURNS = [
    {"personality": "", "when_to_use": "", "toolsets": ["builtin_ducky"], "tools_called": [], "written": [], "failures": [], "has_evidence": False, "asked_user": False},
    {"personality": "Seats teams with ducky_group_invite.", "when_to_use": "", "toolsets": None, "tools_called": ["ducky_send_chat_message"], "written": ["Content/Verse/game.verse"], "failures": ["Verse/x.verse"], "has_evidence": True, "asked_user": True},
    {"personality": "", "when_to_use": "", "toolsets": ["builtin_ducky", "builtin_uefn"], "tools_called": [], "written": ["b.verse", "A.verse"], "failures": [], "has_evidence": False, "asked_user": False},
]


def _python(reply: dict, turn: dict, monkeypatch) -> dict:
    conv = SimpleNamespace(ducky_personality=turn["personality"], when_to_use=turn["when_to_use"], builtin_toolsets=turn["toolsets"])
    monkeypatch.setattr(verify_evidence, "has_evidence", lambda chat_id="": turn["has_evidence"])
    delegation = delegation_guard.fake_delegation_warning(conv, reply, set(turn["tools_called"]))
    write = write_claim_guard.fake_write_warning(reply, set(turn["written"]), list(turn["failures"]))
    verify = verify_evidence.fake_verify_warning(reply)
    handoff = verify_evidence.handoff_warning(reply, asked_user=turn["asked_user"])
    banner = dict(reply)
    if delegation:
        banner = delegation_guard.append_delegation_warning(banner, delegation)
    if write:
        banner = write_claim_guard.append_write_claim_warning(banner, write)
    if verify:
        banner = verify_evidence.append_verify_warning(banner, verify)
    if handoff:
        banner = verify_evidence.append_verify_warning(banner, handoff, title="Hand-off")
    return {"delegation": delegation, "write": write, "verify": verify, "handoff": handoff, "message": banner,
            "claimed": write_claim_guard.claimed_paths(str(reply.get("content") or ""))}


@pytest.mark.parametrize("turn", _TURNS)
@pytest.mark.parametrize("reply", _REPLIES)
def test_reply_guards_match(rust_store, monkeypatch, reply, turn) -> None:
    status, ours = rust_store.request("/__rs/agent/turn/guards", {"message": reply, **turn})
    assert status == 200 and ours == _python(reply, turn, monkeypatch)


_RESULTS = [
    ("workspace_compile_verse", {}, {"content": [{"type": "text", "text": "{\"ok\": true, \"data\": \"built\"}"}]}),
    ("workspace_compile_verse", {}, {"content": [{"type": "text", "text": "ok: false\nerror: \"3 errors\""}], "isError": False}),
    ("ducky_call_tool", {"name": "GetDeviceProperties"}, "Error: no device"),
    ("unreal__call_tool", {"tool_name": "Devices.GetDeviceProperties"}, {"result": "{\"ok\": true}"}),
    ("ducky_terminal_run", {}, [{"ok": True, "exit_code": 0}, {"type": "text", "text": "{\"ok\": true, \"exit_code\": 2}"}]),
    ("ping", {}, {"isError": True, "content": []}),
]


@pytest.mark.parametrize(("name", "arguments", "raw"), _RESULTS)
def test_check_results_read_the_same(rust_store, name, arguments, raw) -> None:
    status, ours = rust_store.request("/__rs/agent/turn/evidence", {"name": name, "arguments": arguments, "raw": raw})
    failed, payloads = verify_evidence._result_payloads(raw)
    assert status == 200 and ours == {"failed": failed, "payloads": payloads, "check": verify_evidence.is_check_tool(name, arguments)}
