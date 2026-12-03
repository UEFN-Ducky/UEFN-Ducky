"""An agent's run_workflow runs in the app, not in the shared tool server that can restart
under it (Nov 3 2026: five releases died as "The process running this workflow ended.").
The app side (`workflow_start` on `/__panel_rpc`) is Ducky-Backend's `start_background_run`."""

from __future__ import annotations

import asyncio
import json
import threading

from backend.automations import runner
from backend.tools.panel import panel_automations as pa


def _quiet(monkeypatch) -> list[tuple]:
    told: list[tuple] = []
    monkeypatch.setattr(pa, "_reveal_graph", lambda *a, **k: None)
    monkeypatch.setattr(pa, "release_plugin_of", lambda wid, payload: "")
    monkeypatch.setattr(pa, "_tell_caller", lambda chat, wid, out: told.append((chat, wid, out)))
    return told


def _wait_for(check, seconds: float = 5.0) -> bool:
    for _ in range(int(seconds / 0.02)):
        if check():
            return True
        threading.Event().wait(0.02)
    return check()


def test_the_app_runs_it_when_it_answers(monkeypatch):
    _quiet(monkeypatch)
    asked: list[dict] = []
    monkeypatch.setattr("backend.panel.rpc.panel_rpc",
                        lambda method, params, timeout=30.0: asked.append({"method": method, **params}) or {"ok": True})
    monkeypatch.setattr(runner, "run_workflow", lambda *a, **k: (_ for _ in ()).throw(AssertionError("ran here")))
    out = json.loads(asyncio.run(pa.run_workflow("rel", prompt="ship it", caller_conv_id="lead",
                                                 payload={"_person_started": True, "x": 1})))
    assert out["ok"] and out["status"] == "running"
    (call,) = asked
    assert (call["method"], call["workflow_id"], call["run_id"], call["caller"]) == ("workflow_start", "rel", out["run_id"], "lead")
    assert call["prompt"] == "ship it" and call["payload"] == {"x": 1}  # an agent never claims a person's Run


def test_without_the_app_it_still_runs_here(monkeypatch):
    told = _quiet(monkeypatch)
    asked: list[str] = []
    monkeypatch.setattr("backend.panel.rpc.panel_rpc",
                        lambda method, params, timeout=30.0: asked.append(method) or {"error": "panel not open"})
    runs: list[str] = []
    monkeypatch.setattr(runner, "run_workflow", lambda wid, **k: runs.append(k["run_id"]) or {"ok": True, "id": wid, "run": k["run_id"]})
    out = json.loads(asyncio.run(pa.run_workflow("rel", caller_conv_id="lead")))
    assert out["ok"] and out["status"] == "running" and _wait_for(lambda: told)
    assert runs == [out["run_id"]] and asked == ["workflow_start"]  # refused: asked once, ran here once
    assert len(told) == 1 and told[0][0] == "lead"


def test_the_app_run_carries_the_chat_that_started_it(monkeypatch):
    """Nov 6 2026 (run b9e7b5512e59): the app thread had no chat, so run_chat() was empty and
    the release's filled-in command waited on a card nobody saw, though the chat allowed
    everything. The tool sends its own identity; the app run binds it."""
    from backend.workspace.identity import RunContext, bind, reset

    _quiet(monkeypatch)
    asked: list[dict] = []
    monkeypatch.setattr("backend.panel.rpc.panel_rpc",
                        lambda method, params, timeout=30.0: asked.append(params) or {"ok": True})
    token = bind(RunContext(conv_id="me"))
    try:
        # A chat named in the call is where results go, never who started it.
        asyncio.run(pa.run_workflow("rel", caller_conv_id="someone-else"))
    finally:
        reset(token)
    assert asked[0]["started_by"] == "me" and asked[0]["caller"] == "someone-else"
