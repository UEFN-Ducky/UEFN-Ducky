"""The whole-plan tools change only the calling chat's own plan (Rust tools/panel/plans.rs)."""

from __future__ import annotations

import json


def test_only_a_plans_own_chat_or_the_person_rewrites_it():
    from backend.tools.panel.ducky_panel import _other_chats_plan

    assert "can't rewrite" in _other_chats_plan("lead", "member")
    assert _other_chats_plan("lead", "lead") == ""
    assert _other_chats_plan("lead", "") == ""


def test_create_never_replaces_an_open_plan():
    from backend.tools.panel.ducky_panel import _create_refusal

    assert _create_refusal(None, "c", "other") == ""  # no plan yet: a swarm may make its lead's
    assert "already has an open plan" in _create_refusal({"status": "open"}, "c", "c")
    assert "can't rewrite" in _create_refusal({"status": "open"}, "c", "other")
    assert _create_refusal({"status": "finished"}, "c", "c") == ""
    assert _create_refusal({"status": "open"}, "c", "") == ""


def test_update_plan_refuses_another_chats_plan(monkeypatch):
    from backend.agent.coding_agents import plans
    from backend.tools.panel import ducky_panel

    monkeypatch.setattr(ducky_panel, "_resolve_plan_chat_id", lambda _cid: "lead")
    monkeypatch.setattr(ducky_panel, "_calling_chat", lambda: "member")
    monkeypatch.setattr(plans, "update_plan", lambda *_a, **_k: (_ for _ in ()).throw(AssertionError("must not run")))
    out = json.loads(ducky_panel.ducky_update_plan(chat_id="lead", status="finished"))
    assert out["ok"] is False and "can't rewrite" in out["error"]
