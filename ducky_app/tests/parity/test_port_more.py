"""The leftover panel methods ported to Rust (`crates/backend/src/port_more`): the same call
to both backends gives the same answer.

Not called here: `close_uefn` and `restart_uefn_project` (they end the UEFN on this PC).
"""

from __future__ import annotations

import json
from typing import Any

import pytest

from .parity_harness import check_same, plain
from .test_agent_turn_chat_tools import PY, RS, _make, _without_tools, chats  # noqa: F401 - fixture


def _ok(answer: Any) -> Any:
    status, reply = plain(answer)
    assert status == 200, reply
    return reply


def _result(answer: Any) -> Any:
    """The method's own answer, out of the panel envelope."""
    reply = _ok(answer)
    assert reply["ok"] is True, reply
    return reply["result"]


def _pair(python, rust, method: str, args_for) -> tuple[Any, Any]:
    """Python on chat PY, Rust on chat RS: both answers, ids aligned."""
    theirs = _ok(python.call(method, *args_for(PY)))
    ours = json.loads(json.dumps(_ok(rust.call(method, *args_for(RS)))).replace(RS, PY))
    return ours, theirs


# ----------------------------------------------------------------------------- logs


def test_logs(rust_store, python) -> None:
    for method in ("clear_errors", "clear_log", "get_errors", "get_log", "get_log_counts"):
        check_same(python, rust_store, method)


def test_list_generated_images(rust_store, python) -> None:
    check_same(python, rust_store, "list_generated_images")


def test_list_recent_projects(rust_store, python) -> None:
    check_same(python, rust_store, "list_recent_projects")


def test_plugin_panel_reports(rust_store, python) -> None:
    from backend.store.repos import events

    args = ("demo-plugin", "main", "", "boom", "at x.js:1")
    # Python's record_panel_error passes kind= twice to record() and fails; Rust records it.
    assert plain(rust_store.call("plugin_panel_error", *args)) == [200, {"ok": True, "result": {"ok": True}}]
    assert [row["message"] for row in events.newest_from("plugin_panel_error", "demo-plugin", limit=10)] == ["boom"]
    assert plain(rust_store.call("plugin_panel_error", "", "main", "", "nobody")) == [200, {"ok": True, "result": {"ok": True}}]
    check_same(python, rust_store, "report_plugin_panel", "main", "plugin:demo-plugin:main", False, True)


def test_pull_editor_log(rust_store, python, monkeypatch) -> None:
    import backend.bridge as bridge

    def offline(*_a: Any, **_k: Any) -> Any:
        raise ConnectionError("UEFN is closed")

    monkeypatch.setattr(bridge, "post_command_to_listener", offline)
    status, reply = plain(rust_store.call("pull_editor_log"))
    assert status == 200 and reply == {"ok": True, "result": None}
    assert plain(python.call("pull_editor_log")) == [status, reply]


# ----------------------------------------------------------------------------- UEFN


def test_launch_uefn(rust_store, python, monkeypatch) -> None:
    from frontend import window_view

    monkeypatch.setattr(window_view, "_start_uefn", lambda *a, **k: None, raising=False)
    check_same(python, rust_store, "launch_uefn")


# ----------------------------------------------------------------------------- a chat's context


@pytest.mark.parametrize("n_messages,doc", [
    (3, {}),
    (45, {"context_summary": "older turns", "context_summary_through": 30}),
    (3, {"model": "gpt-5"}),
])
def test_get_context_usage(chats, python, n_messages, doc) -> None:  # noqa: F811
    _make(PY, n_messages, **doc)
    _make(RS, n_messages, **doc)
    ours, theirs = _pair(python, chats, "get_context_usage", lambda cid: (cid, "", "agent"))
    for answer in (ours, theirs):
        _without_tools(answer["result"])
    assert ours == theirs


def test_get_context_usage_of_a_missing_chat(chats, python) -> None:  # noqa: F811
    check_same(python, chats, "get_context_usage", "nope", "", "agent")


@pytest.mark.parametrize("method,segments", [
    ("reset_context", ["rules"]), ("reset_context", ["bogus"]), ("restore_context", ["rules"]),
])
def test_reset_and_restore_context(chats, python, method, segments) -> None:  # noqa: F811
    _make(PY)
    _make(RS)
    ours, theirs = _pair(python, chats, method, lambda cid: (cid, segments, "agent", "gpt-5"))
    for answer in (ours, theirs):
        result = answer.get("result")
        if isinstance(result, dict):
            _without_tools(result)
            for key in ("cleared", "restored", "omitted"):
                if key in result:
                    result[key] = sorted(result[key])
    assert ours == theirs


def _with_writes(conv_id: str) -> None:
    from backend.store.repos import chats as repo

    blocks = [
        {"type": "tool_call", "name": "workspace_write_file", "status": "success", "arguments": {"path": "a\\b.txt", "content": "x\ny"}},
        {"type": "tool_call", "name": "workspace_move_file", "status": "success", "arguments": {"relative_path": "c.txt"}},
        {"type": "tool_call", "name": "workspace_edit_file", "status": "error", "arguments": {"path": "d.txt"}},
    ]
    messages = [{"role": "user", "content": "go", "ts": 1.0}, {"role": "assistant", "content": "", "blocks": blocks, "ts": 2.0}]
    repo.conv_save("_no_project", {"id": conv_id, "title": "w", "created": 1.0, "updated": 1.0}, messages=messages)


def test_get_session_files(chats, python) -> None:  # noqa: F811
    _with_writes(PY)
    _with_writes(RS)
    ours, theirs = _pair(python, chats, "get_session_files", lambda cid: (cid,))
    assert ours == theirs and len(theirs["result"]) == 2
    check_same(python, chats, "get_session_files", "missing")


@pytest.mark.parametrize("doc", [{}, {"context_summary": "older", "context_summary_through": 30, "n": 45}])
def test_chat_context_memory(chats, python, doc) -> None:  # noqa: F811
    doc = dict(doc)
    n = doc.pop("n", 3)
    _make(PY, n, **doc)
    _make(RS, n, **doc)
    ours, theirs = _pair(python, chats, "get_chat_context_memory", lambda cid: (cid,))
    assert ours == theirs
    ours, theirs = _pair(python, chats, "clear_chat_context_summary", lambda cid: (cid,))
    assert ours == theirs
    ours, theirs = _pair(python, chats, "get_chat_context_memory", lambda cid: (cid,))
    assert ours == theirs and theirs["result"]["context_summary"] == ""
    check_same(python, chats, "get_chat_context_memory", "missing")
    check_same(python, chats, "clear_chat_context_summary", "missing")


def test_team_keeper_status(rust_store, python) -> None:
    check_same(python, rust_store, "team_keeper_status", "lead-1")


@pytest.mark.parametrize("args", [("", "hi"), ("c1", "  ")])
def test_answer_late_question_needs_both(rust_store, python, args) -> None:
    check_same(python, rust_store, "answer_late_question", *args)


# ----------------------------------------------------------------------------- remote access


@pytest.fixture
def no_page(monkeypatch):
    """No page server to ask: Rust's `/__remote/*` calls fail at once, never the app's own."""
    monkeypatch.setenv("UEFN_DUCKY_PANEL_PORT", "1")


def test_remote_access(no_page, rust_store) -> None:
    """Rust's alone (Python's `panel_remote.py` is gone): what Python answered, held as is."""
    from frontend import remote_trust

    def status(on: bool) -> tuple[int, dict]:
        return 200, {"ok": True, "result": {
            "ok": True, "enabled": on, "running": on, "error": "", "site_update_pending": False,
            "sessions": 0, "session_list": [], "devices": [], "key_protection": remote_trust.key_protection(),
        }}

    assert rust_store.call("remote_status") == status(False)
    for on in (True, False):
        assert rust_store.call("remote_set_enabled", on) == status(on)
    assert rust_store.call("remote_sign_out_all") == status(False)


# ----------------------------------------------------------------------------- direct Remote View


@pytest.mark.parametrize("args", [
    {"session": "bad id!", "offer": {"type": "offer", "sdp": "v=0"}, "protocol": 1},
    {"session": "abc", "offer": {"type": "answer", "sdp": "v=0"}, "protocol": 1},
    {"session": "abc", "offer": {"type": "offer", "sdp": "v=0"}, "protocol": 2},
    None,
])
def test_direct_rtc_connect_refusals(rust_store, python, args) -> None:
    check_same(python, rust_store, "direct_rtc_connect", args)


def test_direct_rtc_answer_with_nobody_waiting(rust_store, python) -> None:
    check_same(python, rust_store, "direct_rtc_answer", "", None)
    check_same(python, rust_store, "direct_rtc_answer", "nobodywaits", {"type": "answer", "sdp": "v=0"})


# ----------------------------------------------------------------------------- plugin calls, jobs


@pytest.mark.parametrize("method,args", [
    ("discord_list_bots", ()), ("discord_list_channels", ("b1",)), ("discord_list_members", ("b1",)),
])
def test_discord_while_its_plugin_is_off(rust_store, python, method, args) -> None:
    check_same(python, rust_store, method, *args)


def test_list_media_makers_with_no_plugin(rust_store, python) -> None:
    check_same(python, rust_store, "list_media_makers")


def test_bridge_jobs(rust_store, python) -> None:
    check_same(python, rust_store, "bridge_job_start", "delete_everything", [])
    for job_id in ("", "nope"):
        check_same(python, rust_store, "bridge_job_poll", job_id)


def test_a_bridge_job_answers_as_its_method(rust_store) -> None:
    """Rust alone runs the job (Python has no ``tester_results`` now): the job's last poll is
    the method's own answer, which ``test_tools_tester.py`` holds against Python's."""
    import time

    started = _result(rust_store.call("bridge_job_start", "tester_results", [10, 0]))
    assert started["ok"] and started["pending"]
    for _ in range(100):
        polled = _result(rust_store.call("bridge_job_poll", started["job_id"]))
        if not polled.get("pending"):
            break
        time.sleep(0.05)
    assert polled.pop("job_id") == started["job_id"] and polled.pop("pending") is False
    assert polled == _result(rust_store.call("tester_results", 10, 0))


def test_skill_packs(rust_store, python) -> None:
    # Not import_skill_pack: it opens a file dialog, and Python's harness has no window to open it in.
    check_same(python, rust_store, "set_skill_pack_enabled", "no-such-pack", False)


def test_memory_report_names_the_process(rust_store, python) -> None:
    for backend in (python, rust_store):
        assert {"pid", "rss_mb"} <= set(_result(backend.call("memory_report"))["process"])


# ----------------------------------------------------------------------------- tasks


def test_tasks(rust_store, python) -> None:
    check_same(python, rust_store, "list_tasks")
    made = []
    for backend in (python, rust_store):
        task = _result(backend.call("create_task", "  Build the arena  ", " win ", ["c1"]))
        assert len(task.pop("id")) == 12 and task.pop("created") == task.pop("updated")
        made.append(task)
    assert made[0] == made[1] == {"title": "Build the arena", "goal": "win", "status": "open", "phases": [], "conv_ids": ["c1"], "artifacts": []}
    assert len(_result(rust_store.call("list_tasks"))["tasks"]) == 2  # one store: each sees both


# ----------------------------------------------------------------------------- tester dock


@pytest.mark.parametrize("method,args", [
    ("tester_list_devices", ()), ("tester_list_tests", ()), ("tester_simulate", ("D1",)), ("tester_scaffold", ()),
    ("tester_run_tests", ()), ("tester_results", ()), ("tester_create_chat", ("D1",)),
])
def test_tester_while_the_uefn_plugin_is_off(rust_store, python, method, args) -> None:
    check_same(python, rust_store, method, *args)


# ----------------------------------------------------------------------------- project switch


def test_set_project_root_clears(rust_store, python) -> None:
    check_same(python, rust_store, "set_project_root", "")


def test_delete_recent_project_needs_a_path(rust_store, python) -> None:
    check_same(python, rust_store, "delete_recent_project", "")


def test_set_memory_settings_needs_an_object(rust_store, python) -> None:
    check_same(python, rust_store, "set_memory_settings", "[1]")


@pytest.mark.parametrize("args", [
    ([], [], "", ""),
    (["no-such-chat"], [], "some_project", ""),
    ([], ["no-such-folder"], "some_project", ""),
    ([], [], "some_project", "no-such-folder"),
    ([], [], "some_project", ""),
])
def test_move_chats_to_project_checks_first(rust_store, python, args) -> None:
    check_same(python, rust_store, "move_chats_to_project", *args)
