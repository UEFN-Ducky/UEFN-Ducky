"""Panel tools on both backends: the same call on the same plan gives the same reply.

Each call starts from one saved plan, run by Python, then saved again and run by Rust; the
replies and the plans they leave are compared (new step ids and nudge times aside).

Questions and approval cards: a fake window answers through the Rust broker's probe on
127.0.0.1; a stop or a non-answer is never an answer and never allows.
"""

from __future__ import annotations

import copy
import json
import re
import sys
import threading
import time
from typing import Any

import pytest

from .test_tools_core import first_text, project, python_call, rust_call  # noqa: F401 - project is a fixture

CHAT = "c-plan-tools-7c1f3"
PLAN: dict[str, Any] = {
    "id": "plan7c1f3", "kind": "project", "chat_id": CHAT, "title": "Ship it", "overview": "", "body_markdown": "",
    "status": "open",
    "nodes": [
        {"id": "s1", "content": "Build", "status": "in_progress", "kind": "subplan", "body_markdown": "Builds it.", "children": [
            {"id": "a1", "content": "Write the parser", "status": "completed", "kind": "step", "body_markdown": "done", "children": []},
            {"id": "a2", "content": "Write the tests", "status": "in_progress", "kind": "step", "body_markdown": "", "children": []},
        ]},
        {"id": "v1", "content": "Verify the build", "status": "pending", "kind": "step", "body_markdown": "", "children": [],
         "after": ["s1"]},
    ],
}


def _reset() -> None:
    import backend.tools.panel.ducky_panel_plans  # noqa: F401 - registers the plan tools
    from backend.agent.coding_agents import plans
    from backend.tools.panel import ducky_panel

    plans.save_plan(copy.deepcopy(PLAN), ducky_panel._project_root())


def _stored() -> dict[str, Any]:
    from backend.agent.coding_agents import plans
    from backend.tools.panel import ducky_panel

    return plans.load_plan(CHAT, ducky_panel._project_root()) or {}


def _scrub(value: Any, known: set[str]) -> Any:
    """New step, plan and template ids read "new"; nudge and save times are dropped."""
    if isinstance(value, dict):
        return {k: ("new" if k in ("id", "plan_id", "template_id") and isinstance(v, str) and v not in known
                    else _scrub(v, known))
                for k, v in value.items() if k not in ("nudged_at", "updated_at", "created_at", "team_reports")}
    if isinstance(value, list):
        return [_scrub(v, known) for v in value]
    if isinstance(value, str):
        # A new step id inside text: `id` in a tick line, node_id="id" in its call.
        return re.sub(r"(?<![0-9A-Za-z])[0-9A-Za-z]{10}(?![0-9A-Za-z])",
                      lambda m: m[0] if m[0] in known or not any(c.isdigit() for c in m[0]) else "new", value)
    return value


KNOWN = {"plan7c1f3", CHAT, "s1", "a1", "a2", "v1", "demo-getting-started", "verify-loop"}


def _both(rust: Any, root: Any, name: str, args: dict[str, Any], chat: bool = True,
          who: dict[str, Any] | None = None) -> dict[str, Any]:
    """``who``: more of Rust's caller identity (Python's call has none: the same chat)."""
    args = {"chat_id": CHAT, **args} if chat else args
    _reset()
    theirs = json.loads(first_text(python_call(name, args)))
    their_plan = _stored()
    _reset()
    status, ours = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {"project_root": str(root), **(who or {})}})
    assert status == 200 and not ours.get("isError"), ours
    ours = json.loads(first_text(ours))
    assert _scrub(ours, KNOWN) == _scrub(theirs, KNOWN), f"{name}({args}):\nrust   {ours}\npython {theirs}"
    assert _scrub(_stored().get("nodes"), KNOWN) == _scrub(their_plan.get("nodes"), KNOWN)
    return theirs


@pytest.mark.parametrize("args", [
    {}, {"outline": True}, {"section": "1.2"}, {"section": "build"}, {"section": "a2"}, {"section": "nope"}, {"pretty": True},
])
def test_get_plan(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_get_plan", args)


@pytest.mark.parametrize("args", [
    {"content": "Fix the lint", "parent_id": "s1", "body_markdown": "**Files:** `a.py`. **Done when:** it passes."},
    {"content": "Top step", "index": 0, "after": ["a1"]},
    {"content": "Under a title", "parent_id": "Build"},
    {"content": "Nowhere", "parent_id": "missing"},
    {"content": "Waits wrong", "after": ["zz"]},
    {"content": "   "},
])
def test_plan_add_node(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_plan_add_node", args)


@pytest.mark.parametrize("args", [
    {"node_id": "a2", "status": "completed", "body_markdown": "tests pass"},
    {"node_id": "v1", "status": "in_progress"},
    {"node_id": "a2", "content": "Write more tests", "after": []},
    {"node_id": "a1", "status": "pending"},
    {"node_id": "a1", "status": "completed", "body_markdown": "done"},
    {"node_id": "s1", "status": "completed"},
    {"node_id": "a2", "assignee": "", "planned_assignee": "some-ducky"},
    {"node_id": "a2", "body_markdown": "x" * 300},
])
def test_plan_update_node(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_plan_update_node", args)


@pytest.mark.parametrize("args", [{"node_id": "a1"}, {"node_id": "s1"}, {"node_id": "zz"}])
def test_plan_delete_node(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_plan_delete_node", args)


@pytest.mark.parametrize("args", [
    {"node_id": "v1", "parent_id": "s1", "index": 0},
    {"node_id": "a2", "index": 0},
    {"node_id": "s1", "parent_id": "a1"},
    {"node_id": "zz", "parent_id": ""},
])
def test_plan_move_node(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_plan_move_node", args)


NEW_NODES = [
    {"content": "Build", "body_markdown": "**Files:** `a.py`.", "children": [{"content": "Parse", "body_markdown": "Do: parse."}]},
    {"content": "Ship it"},
]


@pytest.mark.parametrize("args", [
    {"title": "New plan", "nodes": NEW_NODES},
    {"overview": "Make the  thing\nwork well."},
    {"nodes": NEW_NODES, "full": True},
    {"todos": [{"content": "t1"}, {"content": "t2", "status": "completed"}]},
])
def test_create_plan(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_create_plan", args)


@pytest.mark.parametrize("args", [
    {"title": "Renamed"},
    {"status": "finished", "reason": "no longer needed"},
    {"nodes": NEW_NODES},
    {"todos": [{"id": "a2", "status": "completed"}]},
    {"full": True, "body_markdown": "More words."},
    {"nodes": []},
])
def test_update_plan(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_update_plan", args)


def _seed_templates() -> None:
    """The two built-in templates, as listing seeds them: Rust finds a template by id or title
    through its list (e085b590c), which seeds; Python's lookup by id alone doesn't."""
    from backend.agent.coding_agents import plans

    plans.list_templates()


@pytest.mark.parametrize("name,args", [
    ("ducky_list_plan_templates", {}),
    ("ducky_get_plan_template", {"template_id": "verify-loop"}),
    ("ducky_get_plan_template", {"template_id": "nope"}),
    ("ducky_create_plan_template", {"title": "Reusable", "nodes": NEW_NODES}),
    ("ducky_create_plan_template", {"title": ""}),
    ("ducky_update_plan_template", {"template_id": "demo-getting-started", "overview": "Short demo."}),
    ("ducky_update_plan_template", {"template_id": "nope", "title": "x"}),
])
def test_plan_templates(project, rust_store, name, args) -> None:
    _seed_templates()
    _both(rust_store, project, name, args, chat=False)
    _both(rust_store, project, name, args, chat=False)


@pytest.mark.parametrize("args", [{"template_id": "verify-loop"}, {"template_id": "nope"}])
def test_instantiate_plan_template(project, rust_store, args) -> None:
    _seed_templates()
    _both(rust_store, project, "ducky_instantiate_plan_template", args)


def test_list_plans(project, rust_store) -> None:
    """Rust answers one line a plan, 50 a page; Python answered every plan whole."""
    _reset()
    out = json.loads(first_text(rust_call(rust_store, project, "ducky_list_plans", {})))
    assert (out["ok"], out["total"], out["offset"], "more" in out) == (True, 1, 0, False)
    (line,) = out["plans"]
    assert line.startswith(f"plan7c1f3 · Ship it · open · 1/4 done · chat {CHAT} · changed 2"), line
    assert json.loads(first_text(rust_call(rust_store, project, "ducky_list_plans", {"offset": 1})))["plans"] == []


def test_a_big_new_plan_gets_the_same_swarm_suggestion(project, rust_store) -> None:
    sections = [{"content": f"S{i}", "body_markdown": f"**Files:** `src/s{i}.py`.", "children": [{"content": "x"}]}
                for i in range(3)]
    out = _both(rust_store, project, "ducky_create_plan", {"title": "Big", "nodes": sections})
    assert out["swarm_suggestion"]["agents"] == 3


def test_a_big_plan_whose_sections_share_files_runs_in_rust(project, rust_store) -> None:
    sections = [{"content": f"S{i}", "body_markdown": "**Files:** `src/a.py`.", "children": [{"content": "x"}]} for i in range(3)]
    out = _both(rust_store, project, "ducky_create_plan", {"title": "Shared", "nodes": sections})
    assert "swarm_suggestion" not in out


def test_a_group_members_tick_with_no_lane_ticks_as_python(project, rust_store) -> None:
    # m1 is in no stored group, so it has no lane: the tick gate passes it on both backends.
    out = _both(rust_store, project, "ducky_plan_update_node", {"node_id": "a2", "status": "completed"},
                who={"conv_id": "m1", "group_id": "g1"})
    assert out["ok"] is True and out["node"]["status"] == "completed"


# ---------------------------------------------------------------- questions and approvals

ASK = [{"id": "go", "prompt": "Ship it?", "options": [{"id": "yes", "label": "Yes"}, {"id": "no", "label": "No"}]}]


@pytest.mark.parametrize("questions", [
    [], [{"prompt": "x"}], [{"id": "a"}], [{"id": "a", "prompt": "p"}, {"id": "a", "prompt": "p"}],
    [{"id": "a", "prompt": "p", "options": "x"}], [{"id": "a", "prompt": "p", "options": [{"id": "o"}]}],
    [{"id": "a", "prompt": "p", "options": [{"id": "o", "label": "O"}, {"id": "o", "label": "P"}]}],
    [{"id": str(n), "prompt": "p"} for n in range(9)],
])
def test_a_question_that_cannot_be_shown_gets_the_same_error(project, rust_store, questions) -> None:
    args = {"questions": questions}
    theirs = python_call("ducky_ask_user", args)
    ours = rust_call(rust_store, project, "ducky_ask_user", args)
    assert ours == theirs


def _in_thread(rust: Any, name: str, args: dict[str, Any], conv: str,
               who: dict[str, Any] | None = None) -> tuple[threading.Thread, dict[str, Any]]:
    got: dict[str, Any] = {}

    def call() -> None:
        _, reply = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {"conv_id": conv, **(who or {})}})
        got["reply"] = reply

    worker = threading.Thread(target=call, daemon=True)
    worker.start()
    return worker, got


def _asked(rust: Any, conv: str) -> str:
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        _, reply = rust.request("/__rs/ui_rpc/pending_question", {"conv_id": conv})
        rid = (reply.get("result") or {}).get("request_id", "")
        if rid:
            return rid
        time.sleep(0.05)
    raise AssertionError(f"no question in {conv}")


def _respond(rust: Any, rid: str, payload: dict[str, Any], free_text: str = "") -> bool:
    _, reply = rust.request("/__rs/ui_rpc/respond", {"request_id": rid, "payload": payload, "free_text": free_text})
    return reply["result"]


def _reply(worker: threading.Thread, got: dict[str, Any]) -> Any:
    worker.join(timeout=20)
    assert not worker.is_alive(), "the call did not end"
    return json.loads(first_text(got["reply"]))


def test_ask_user_waits_for_a_real_answer(rust_store) -> None:
    worker, got = _in_thread(rust_store, "ducky_ask_user", {"questions": ASK, "title": "Release"}, "c-ask-1")
    rid = _asked(rust_store, "c-ask-1")
    # A closing window or an empty reply is no answer: the question stays open.
    assert _respond(rust_store, rid, {"ok": False}) is False
    assert _respond(rust_store, rid, {"ok": True, "answers": {}}) is False
    time.sleep(0.2)
    assert worker.is_alive() and _asked(rust_store, "c-ask-1") == rid
    assert _respond(rust_store, rid, {"ok": True, "answers": {"go": {"selected": ["yes"]}}}) is True
    out = _reply(worker, got)
    assert out["ok"] is True and out["answers"]["go"]["selected"] == ["yes"]
    assert out["questions"][0]["options"][0] == {"id": "yes", "label": "Yes", "description": ""}


def test_ask_user_takes_a_typed_reply(rust_store) -> None:
    worker, got = _in_thread(rust_store, "ducky_ask_user", {"questions": ASK}, "c-ask-2")
    rid = _asked(rust_store, "c-ask-2")
    assert _respond(rust_store, rid, {}, free_text="ship it friday") is True
    out = _reply(worker, got)
    assert out["answers"]["go"]["text"] == "ship it friday" and out["free_text"] == "ship it friday"


def test_a_stopped_question_is_no_answer(rust_store) -> None:
    worker, got = _in_thread(rust_store, "ducky_ask_user", {"questions": ASK}, "c-ask-3")
    _asked(rust_store, "c-ask-3")
    rust_store.request("/__rs/ui_rpc/drop_for_conv", {"conv_id": "c-ask-3"})
    out = _reply(worker, got)
    assert out["ok"] is False and out["stopped"] is True and "answers" not in out


BASH = {"tool_name": "Bash", "input": {"command": "rm -rf build"}}


@pytest.mark.parametrize("picked,behavior", [(["once"], "allow"), (["deny"], "deny")])
def test_the_approval_card_allows_only_on_an_allow(rust_store, picked, behavior) -> None:
    worker, got = _in_thread(rust_store, "ducky_permission_prompt", BASH, "c-perm-1")
    rid = _asked(rust_store, "c-perm-1")
    assert _respond(rust_store, rid, {"ok": True, "answers": {"agent_permission": {"selected": picked}}}) is True
    out = _reply(worker, got)
    assert out["behavior"] == behavior
    if behavior == "allow":
        assert out["updatedInput"] == BASH["input"]


@pytest.mark.parametrize("picked,written", [(["once"], True), (["deny"], False)])
def test_ask_before_changes_shows_a_card_for_a_coding_agents_write(project, rust_store, picked, written) -> None:
    # 1.2.534 refused every such write outright: the card was left to a Python that no longer ran.
    from backend.store.repos import kv

    conv = f"c-askw-{picked[0]}"
    kv.set_doc("workspace_state", f"agent_mode:{conv}", "ask")
    try:
        worker, got = _in_thread(rust_store, "workspace_write_file", {"relative_path": "asked.txt", "content": "ok\n"}, conv,
                                 {"project_root": str(project), "run_id": "run-askw", "coding_agent": "codex"})
        rid = _asked(rust_store, conv)
        assert _respond(rust_store, rid, {"ok": True, "answers": {"agent_permission": {"selected": picked}}}) is True
        worker.join(timeout=20)
        assert not worker.is_alive(), "the write did not end"
        assert (project / "asked.txt").is_file() is written, got["reply"]
        if not written:
            assert "did not approve" in first_text(got["reply"]), got["reply"]
    finally:
        kv.delete_doc("workspace_state", f"agent_mode:{conv}")


def test_a_stopped_approval_card_denies(rust_store) -> None:
    worker, got = _in_thread(rust_store, "ducky_permission_prompt", BASH, "c-perm-2")
    _asked(rust_store, "c-perm-2")
    rust_store.request("/__rs/ui_rpc/drop_for_conv", {"conv_id": "c-perm-2"})
    out = _reply(worker, got)
    assert out == {"behavior": "deny", "message": "No approval: Stopped by the person."}


@pytest.mark.parametrize("questions", [[], [{"id": "a"}]])
def test_a_group_members_bad_question_gets_pythons_error(project, rust_store, questions) -> None:
    status, ours = rust_store.request("/__rs/tools/call/ducky_ask_user", {
        "args": {"questions": questions}, "identity": {"project_root": str(project), "conv_id": "m1", "group_id": "g1"},
    })
    assert status == 200 and ours == python_call("ducky_ask_user", {"questions": questions})


def test_a_group_members_question_waits_for_a_real_answer(rust_store) -> None:
    worker, got = _in_thread(rust_store, "ducky_ask_user", {"questions": ASK}, "m-ask-1", who={"group_id": "g1"})
    rid = _asked(rust_store, "m-ask-1")
    assert _respond(rust_store, rid, {"ok": False}) is False  # a closed card is no answer
    rust_store.request("/__rs/ui_rpc/drop_for_conv", {"conv_id": "m-ask-1"})
    out = _reply(worker, got)
    assert out["ok"] is False and out["stopped"] is True and "answers" not in out


# ---------------------------------------------------------------- window tools


@pytest.mark.parametrize("args", [
    {"route": "settings.store", "item_id": " meshy "}, {"route": "chats"}, {"route": "nowhere"}, {"route": ""},
])
def test_ui_navigate(project, rust_store, args) -> None:
    assert rust_call(rust_store, project, "ducky_ui_navigate", args) == python_call("ducky_ui_navigate", args)


def test_a_missing_plugin_panel_refuses_as_python(project, rust_store) -> None:
    args = {"route": "plugin_panel", "item_id": " No-Such-Plugin:main "}
    ours = rust_call(rust_store, project, "ducky_ui_navigate", args)
    assert ours == python_call("ducky_ui_navigate", args)
    assert json.loads(first_text(ours)) == {"error": "plugin 'no-such-plugin' has no panel"}


def _request_for(rust: Any, method: str, key: str, value: Any) -> str:
    """The id of the windows' request for ``method`` whose params[key] is ``value``."""
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        _, page = rust.request("/__panel_events?since=0")
        for event in page.get("events") or []:
            params = event.get("params") or {}
            if event.get("type") == "ui_rpc_request" and event.get("method") == method and params.get(key) == value:
                return event["request_id"]
        time.sleep(0.05)
    raise AssertionError(f"no {method} request")


def test_ui_list_targets_answers_with_the_windows_list(project, rust_store) -> None:
    targets = {"targets": [{"id": "settings.tab.store", "label": "Store"}], "actions": []}
    worker, got = _in_thread(rust_store, "ducky_ui_list_targets", {"query": "store-7c1f3", "visible_only": True}, "")
    rid = _request_for(rust_store, "list_targets", "query", "store-7c1f3")
    _, answered = rust_store.request("/__rs/ui_rpc/respond", {"request_id": rid, "payload": targets})
    assert answered == {"ok": True, "result": True}
    assert _reply(worker, got) == targets


def _python_asks(monkeypatch, name: str, args: dict[str, Any], answer: dict[str, Any]) -> tuple[Any, list[Any]]:
    """Python's reply when the windows answer ``answer``, and the (method, params, timeout) it sent."""
    from backend.tools.panel import panel_ui

    sent: list[Any] = []

    def fake_rpc(method: str, params: dict[str, Any], timeout: float = 30.0) -> dict[str, Any]:
        sent.append((method, params, timeout))
        return dict(answer)

    monkeypatch.setattr(panel_ui, "panel_rpc", fake_rpc)
    return json.loads(first_text(python_call(name, args))), sent


def _rust_asks(rust: Any, name: str, args: dict[str, Any], method: str, key: str, value: Any, answer: dict[str, Any]) -> tuple[Any, Any]:
    """Rust's reply when the windows answer ``answer``, and the params of the request they got."""
    worker, got = _in_thread(rust, name, args, "")
    rid = _request_for(rust, method, key, value)
    _, page = rust.request("/__panel_events?since=0")
    params = next(e["params"] for e in page["events"] if e.get("request_id") == rid)
    _, answered = rust.request("/__rs/ui_rpc/respond", {"request_id": rid, "payload": answer})
    assert answered == {"ok": True, "result": True}
    return _reply(worker, got), {k: v for k, v in params.items() if k != "_for_client"}


@pytest.mark.parametrize("args,answer", [
    ({"target": "Save", "role": "button", "within": "workflows.details", "title": "Show-7c1f3-a", "navigate": "workflows",
      "item_id": " w1 ", "action": "workflows.add_menu", "action_args": {"query": "if"}, "also": ["b", " "], "click": True},
     {"ok": True, "shown": True, "missing": False}),
    ({"target": "settings.tab.store", "body": "Show-7c1f3-b install plugins here", "wait": True}, {"shown": False}),
    ({"target": "x", "title": "Show-7c1f3-c"}, {"ok": False, "shown": False, "note": "route did not open"}),
])
def test_ui_show_sends_and_answers_as_python(monkeypatch, project, rust_store, args, answer) -> None:
    theirs, sent = _python_asks(monkeypatch, "ducky_ui_show", args, answer)
    [(method, params, timeout)] = sent
    assert method == "show" and timeout == (900.0 if args.get("wait") else 30.0)
    ours, got = _rust_asks(rust_store, "ducky_ui_show", args, "show", "title", params["title"], answer)
    assert got == params and ours == theirs


def test_ui_show_steps_send_one_plan(monkeypatch, project, rust_store) -> None:
    args = {"steps": [{"target": "a", "title": "Step-7c1f3"}, {"target": {"role": "tab", "name": "Store"}, "body": "then here", "click": True}]}
    theirs, [(_, params, _)] = _python_asks(monkeypatch, "ducky_ui_show", args, {"ok": True, "shown": True})
    ours, got = _rust_asks(rust_store, "ducky_ui_show", args, "show", "steps", params["steps"], {"ok": True, "shown": True})
    assert got == params and ours == theirs and ours["steps"] == 2


@pytest.mark.parametrize("args", [
    {}, {"target": "x"}, {"role": "button", "title": "t"}, {"target": "x", "title": "t", "navigate": "nowhere"},
    {"steps": [{"target": "x"}]}, {"steps": [{"target": "x", "title": "t", "navigate": "nope"}]},
])
def test_ui_show_refuses_as_python(project, rust_store, args) -> None:
    assert rust_call(rust_store, project, "ducky_ui_show", args) == python_call("ducky_ui_show", args)


BOX = {"x": 0.1, "y": 0.1, "w": 0.2, "h": 0.2}


@pytest.mark.parametrize("args", [
    {"window": "^no-such-window-7c1f3$", "box": BOX, "title": "t"},
    {"steps": [{"window": "^no-such-window-7c1f3$", "box": BOX, "body": "here"}]},
    {"box": {"x": 0, "y": 0, "w": 0, "h": 1}, "title": "t"},
    {"box": BOX},
    {"target": "a", "title": "t", "steps": [{"box": BOX, "title": "t"}]},
])
@pytest.mark.skipif(sys.platform == "darwin", reason="Python's window lookup is Windows/X11 only (ctypes.windll); Rust answers")
def test_a_show_on_another_window_refuses_as_python(project, rust_store, args) -> None:
    """No real window matches, so neither backend draws or captures anything."""
    status, reply = rust_store.request("/__rs/tools/call/ducky_ui_show", {"args": args})
    if reply == {"error": "ducky_ui_show is not a Rust tool"}:
        pytest.skip("tools_window is not joined yet (tools/mod.rs set_window_prepare)")
    assert status == 200 and reply == python_call("ducky_ui_show", args)


WALK = [{"target": "settings.tab.store", "title": "Walk-7c1f3", "navigate": "settings.store", "item_id": " meshy ", "mode": "CIRCLE"},
        {"target": {"name": "Install", "nth": 0}, "label": "Press it", "require_click": True, "action": {"id": "store.search", "args": 1}}]


@pytest.mark.parametrize("answer", [{"ok": True, "completed": True, "skipped": False}, {"error": "timeout", "timed_out": True}])
def test_walkthrough_sends_and_answers_as_python(monkeypatch, project, rust_store, answer) -> None:
    theirs, [(method, params, timeout)] = _python_asks(monkeypatch, "ducky_walkthrough_run", {"steps": WALK}, answer)
    assert method == "walkthrough_run" and timeout == 300.0
    ours, got = _rust_asks(rust_store, "ducky_walkthrough_run", {"steps": WALK}, "walkthrough_run", "steps", params["steps"], answer)
    assert got == params and ours == theirs


@pytest.mark.parametrize("steps", [[], [{"title": "no target"}], [{"target": {"nth": 2}}], [{"target": "  "}]])
def test_walkthrough_refuses_as_python(project, rust_store, steps) -> None:
    args = {"steps": steps}
    assert rust_call(rust_store, project, "ducky_walkthrough_run", args) == python_call("ducky_walkthrough_run", args)


def _page_port(tmp_path: Any, port: int) -> None:
    """The page server Rust finds: one below the listener port in ``panel_port.json``."""
    (tmp_path / "UEFN-Ducky").mkdir(exist_ok=True)
    (tmp_path / "UEFN-Ducky" / "panel_port.json").write_text(json.dumps({"port": port + 1}), encoding="utf-8")


def test_queue_file_pick_goes_to_the_window(tmp_path, fake, project, rust_store) -> None:
    picked = str(tmp_path / "a.png")
    queued = {"ok": True, "next_pick": [picked], "expires_in_s": 120}
    fake.says({"ok": True, "result": queued})
    _page_port(tmp_path, fake.server.server_address[1])
    out = json.loads(first_text(rust_call(rust_store, project, "ducky_ui_queue_file_pick", {"paths": [picked]})))
    assert out == queued
    assert fake.calls[-1]["path"] == "/__panel_api/queue_file_pick" and fake.calls[-1]["body"] == {"args": [[picked], False]}
    fake.says({"ok": True, "result": {"ok": False, "error": "pass the files to pick, or cancel=true"}})
    out = json.loads(first_text(rust_call(rust_store, project, "ducky_ui_queue_file_pick", {})))
    assert out == {"ok": False, "error": "pass the files to pick, or cancel=true"}
    assert fake.calls[-1]["body"] == {"args": [[], False]}


def test_queue_file_pick_without_a_window_says_so(tmp_path, project, rust_store) -> None:
    import socket

    with socket.socket() as probe:  # a port nothing listens on
        probe.bind(("127.0.0.1", 0))
        closed = probe.getsockname()[1]
    _page_port(tmp_path, closed)
    out = json.loads(first_text(rust_call(rust_store, project, "ducky_ui_queue_file_pick", {"cancel": True})))
    assert out["ok"] is False and out["error"].startswith("Ducky's window did not answer: ")


# ---------------------------------------------------------------- tool spills


def test_read_tool_spill(project, rust_store) -> None:
    from backend.agent.tool_spills import spill_tool_result

    name = json.loads(spill_tool_result("my tool", "é" + "x" * 9000))["name"]
    for args in ({"name": name}, {"name": name, "offset": 8000, "max_chars": 50}, {"name": f"sub/{name}", "offset": -3},
                 {"name": "../x.txt"}, {"name": "nope.txt"}, {"name": "bad name.txt"}, {"name": ""}):
        assert rust_call(rust_store, project, "ducky_read_tool_spill", args) == python_call("ducky_read_tool_spill", args), args


# ---------------------------------------------------------------- tasks


def _untimed(value: Any) -> Any:
    """A task reply with its new ids and times read "new"."""
    if isinstance(value, dict):
        return {k: ("new" if k in ("id", "created", "updated", "verified_at") else _untimed(v)) for k, v in value.items()}
    if isinstance(value, list):
        return [_untimed(v) for v in value]
    return value


def _task_call(rust: Any, root: Any, name: str, args: dict[str, Any], who: dict[str, Any] | None = None) -> Any:
    status, out = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {"project_root": str(root), **(who or {})}})
    assert status == 200 and not out.get("isError"), out
    return json.loads(first_text(out))


def test_tasks_are_one_store_on_both_backends(project, rust_store) -> None:
    theirs = json.loads(first_text(python_call("ducky_create_task", {"title": "  Ship it  ", "goal": " all of it "})))
    assert theirs["title"] == "Ship it" and theirs["status"] == "open"
    ours = _task_call(rust_store, project, "ducky_create_task", {"title": "", "goal": "x"})
    assert _untimed(ours) == _untimed({**theirs, "title": "Untitled task", "goal": "x"})
    listed = json.loads(first_text(python_call("ducky_list_tasks", {})))["tasks"]
    assert _task_call(rust_store, project, "ducky_list_tasks", {})["tasks"] == listed
    assert {t["id"] for t in listed} >= {theirs["id"], ours["id"]}

    # A phase added by Rust on Python's task: the same handoff prompt on both.
    phased = _task_call(rust_store, project, "ducky_add_task_phase", {"task_id": theirs["id"], "title": "Parse", "plan": "Do: parse."})
    assert [(p["title"], p["plan"], p["status"]) for p in phased["phases"]] == [("Parse", "Do: parse.", "pending")]
    args = {"task_id": theirs["id"]}
    assert _task_call(rust_store, project, "ducky_task_handoff", args) == json.loads(first_text(python_call("ducky_task_handoff", args)))


def test_verify_task_without_a_check_needs_work_on_both(project, rust_store) -> None:
    from backend.agent.coding_agents import epic

    task = epic.create_task("Verify me", goal="Ship it")
    epic.add_phase(task["id"], "Build", plan="Build it.")
    before = epic.load_task(task["id"])
    args = {"task_id": task["id"], "implementation_summary": "Built it."}
    theirs = json.loads(first_text(python_call("ducky_verify_task", args)))
    their_task = epic.load_task(task["id"])
    epic.save_task(before)
    ours = _task_call(rust_store, project, "ducky_verify_task", args, {"conv_id": "c-task-7c1f3", "run_id": "r1"})
    assert _untimed(ours) == _untimed(theirs)
    assert ours["comments"][0]["severity"] == "Critical"
    assert _untimed(epic.load_task(task["id"])) == _untimed(their_task)


@pytest.mark.parametrize("name,args", [
    ("ducky_add_task_phase", {"task_id": "nope", "title": "x"}),
    ("ducky_task_handoff", {"task_id": "nope"}),
    ("ducky_verify_task", {"task_id": "nope", "implementation_summary": "x"}),
])
def test_a_missing_task_is_the_same_error(project, rust_store, name, args) -> None:
    assert rust_call(rust_store, project, name, args) == python_call(name, args)
