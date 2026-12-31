"""The UI request broker (``ui_rpc.py``): a tool asks the windows something (navigate, a
Show me, a question card) and waits; a window takes it, claims it or answers it. Both
backends run the same story from no requests and the same kept questions; the answers,
the kept ``ui_rpc:questions`` row and the events must be the same, request ids aside.
Also the UI's perf samples (``report_ui_perf``)."""

from __future__ import annotations

import json
from typing import Any

from .parity_harness import plain

_MARK = {"marker": 1}
_ASK = {
    "conv_id": "c1",
    "title": "T",
    "questions": [{"id": "q1", "prompt": "Pick?", "options": [{"id": "a"}]}, {"id": "q2", "required": False}],
}


def _ids(value: Any, rids: list[str]) -> Any:
    """Request ids differ per backend: each becomes ``rid<n>`` in the order made."""
    if isinstance(value, str):
        return f"rid{rids.index(value)}" if value in rids else value
    if isinstance(value, list):
        return [_ids(v, rids) for v in value]
    if isinstance(value, dict):
        return {_ids(k, rids): _ids(v, rids) for k, v in value.items() if k not in ("since", "_asked_at")}
    return value


class _PyTool:
    """Both sides of the broker in this process."""

    def __init__(self, pushed: list[dict]) -> None:
        self.pushed = pushed

    def tool(self, what: str, **body: Any) -> Any:
        from frontend.ui_web import ui_rpc

        if what == "submit":
            rid, event = ui_rpc.submit(body["method"], body["params"])
            return {"request_id": rid, "event": event}
        if what == "reset":
            ui_rpc._pending.clear()
            ui_rpc._restored_store = ""
            ui_rpc._active_client = ""
            return None
        args = {"wait": ("request_id", "timeout"), "wait_ack": ("request_id", "timeout"), "window_for": ("method",),
                "cancel": ("request_id",), "drop_for_conv": ("conv_id",), "has_pending_for_conv": ("conv_id",),
                "pending_question": ("conv_id",), "question_gate": ("conv_id", "timeout")}[what]
        return plain(getattr(ui_rpc, what)(*(body[a] for a in args)))

    def panel(self, method: str, *args: Any) -> Any:
        from frontend.ui_web import ui_rpc

        if method == "ui_rpc_active":
            answer: Any = ui_rpc.mark_active(*args) or True
        elif method == "ui_rpc_respond":
            answer = ui_rpc.respond(args[0], args[1] or {})
            if answer:  # every window hears it is settled
                self.pushed.append({"type": "ui_rpc_settled", "request_id": args[0]})
        else:
            answer = getattr(ui_rpc, method.removeprefix("ui_rpc_"))(*args)
        return plain((200, {"ok": True, "result": answer}))


class _RsTool:
    def __init__(self, rust: Any) -> None:
        self.rust = rust

    def tool(self, what: str, **body: Any) -> Any:
        status, reply = self.rust.request(f"/__rs/ui_rpc/{what}", body)
        assert status == 200 and reply["ok"] is True, (what, reply)
        return reply["result"]

    def panel(self, method: str, *args: Any) -> Any:
        return plain(self.rust.call(method, *args))


def test_requests_claims_answers_and_kept_questions(rust_store, monkeypatch):
    from backend.store.repos import kv
    from frontend.ui_web.agent_turns import push

    pushed: list[dict] = []
    monkeypatch.setattr(push, "get_panel_push", lambda: pushed.append)
    cursor = [0]

    def rust_events() -> list[dict]:
        assert rust_store.call("push_appearance_live", _MARK) == (200, {"ok": True, "result": None})
        _, page = rust_store.request(f"/__panel_events?since={cursor[0]}")
        cursor[0] = page["cursor"]
        return [event for event in page["events"] if event != page["events"][-1]]

    def kept() -> Any:
        return json.loads(kv.meta_get("ui_rpc:questions") or "{}")

    def story(side: Any) -> dict[str, Any]:
        kv.meta_set("ui_rpc:questions", "{}")
        kv.delete_doc("workspace_state", "deleted_chat:c3")
        side.tool("reset")
        pushed.clear()
        rust_events()
        rids: list[str] = []

        def submit(method: str, params: dict) -> str:
            made = side.tool("submit", method=method, params=params)
            rids.append(made["request_id"])
            out.append(made["event"])
            return made["request_id"]

        out: list[Any] = []
        nav = submit("navigate", {"to": "chat"})
        out += [side.tool("window_for", method="navigate"), side.panel("ui_rpc_active", "win-a", True)]
        out += [side.tool("window_for", method="navigate"), side.tool("window_for", method="ask_user")]
        out += [side.panel("ui_rpc_active", "win-b", False), side.tool("window_for", method="show")]
        out += [side.panel("ui_rpc_active", "win-a", False), side.tool("window_for", method="show")]
        out += [side.panel("ui_rpc_ack", nav), side.panel("ui_rpc_claim", nav), side.tool("wait_ack", request_id=nav, timeout=0)]
        targets = submit("list_targets", {})
        out += [side.tool("wait_ack", request_id=targets, timeout=0.05)]
        out += [side.panel("ui_rpc_claim", targets), side.panel("ui_rpc_claim", targets), side.panel("ui_rpc_ack", "nope")]
        out += [side.panel("ui_rpc_respond", nav, {"x": 1}), side.panel("ui_rpc_respond", nav, {"x": 2})]
        out += [side.tool("wait", request_id=nav, timeout=0), side.tool("wait", request_id=nav, timeout=0)]
        out += [side.tool("wait", request_id=targets, timeout=0.05)]  # still open: None
        side.tool("cancel", request_id=targets)
        out += [side.tool("wait", request_id=targets, timeout=0)]

        ask = submit("ask_user", _ASK)
        out += [kept(), side.tool("pending_question", conv_id="c1"), side.tool("has_pending_for_conv", conv_id="c1")]
        for not_an_answer in ({"ok": False}, {"ok": True, "answers": {}}, None,
                              {"ok": True, "answers": {"q1": {"skipped": True}, "q2": {}}},
                              {"ok": True, "answers": {"q1": {"text": "  "}, "q2": {}}}):
            out.append(side.panel("ui_rpc_respond", ask, not_an_answer))
        out += [side.panel("ui_rpc_pending_questions"), side.tool("question_gate", conv_id="c1", timeout=0)]
        out += [side.panel("ui_rpc_respond", ask, {"free_text": "  my words  "}), kept()]
        out += [side.tool("wait", request_id=ask, timeout=0), side.panel("ui_rpc_pending_questions")]
        out += [side.tool("question_gate", conv_id="c1", timeout=0), side.tool("has_pending_for_conv", conv_id="c1")]

        stopped = submit("ask_user", {**_ASK, "conv_id": "c2"})
        side.tool("cancel", request_id=stopped)  # a question outlives its caller
        out += [side.tool("drop_for_conv", conv_id="c2"), side.tool("wait", request_id=stopped, timeout=0), kept()]

        # A restart: the open question comes back from the kept row.
        submit("ask_user", {**_ASK, "conv_id": "c3"})
        side.tool("reset")
        out += [side.panel("ui_rpc_pending_questions"), side.tool("pending_question", conv_id="c3")]
        # The chat was deleted since: the question is stale and goes.
        kv.set_doc("workspace_state", "deleted_chat:c3", 1)
        side.tool("reset")
        out += [side.panel("ui_rpc_pending_questions"), kept(), side.tool("pending_question", conv_id="nobody")]
        events = list(pushed) if isinstance(side, _PyTool) else rust_events()
        side.tool("reset")
        kv.delete_doc("workspace_state", "deleted_chat:c3")
        return {"out": _ids(out, rids), "events": _ids(events, rids)}

    theirs = story(_PyTool(pushed))
    rust_store.request("/__rs/notify/reset", {})
    ours = story(_RsTool(rust_store))
    assert len(ours["out"]) == len(theirs["out"])
    for i, (a, b) in enumerate(zip(ours["out"], theirs["out"])):
        assert a == b, (i, a, b)
    assert ours["events"] == theirs["events"]
    # A question also shows as a notification (the window's to draw). No chat c1 is stored here,
    # so its click only opens Ducky; ui_rpc.rs tests the click that opens a chat.
    _status, shown = rust_store.request("/__rs/notify/shown", {})
    assert shown and {k: shown[0][k] for k in ("title", "level", "text", "kind", "id")} == {"title": "T", "level": "ask", "text": "Pick?", "kind": "", "id": ""}, shown

    # What the story shows, on Python's answers.
    out = theirs["out"]
    assert out[1:5] == ["", [200, {"ok": True, "result": True}], "win-a", ""]
    answer = next(item for item in out if isinstance(item, dict) and item.get("free_text") == "my words")
    assert answer["answers"]["q1"] == {"selected": [], "text": "my words", "free_text": True}
    assert theirs["events"] == [{"type": "ui_rpc_settled", "request_id": "rid0"}, {"type": "ui_rpc_settled", "request_id": "rid2"}]


def test_perf_samples_are_taken(rust_store):
    samples = [
        {"kind": "ui_stall", "name": "frame", "duration_ms": 12.5, "panel": "chat", "extra": None},
        {"duration_ms": "7"},
        "not a sample",
    ]
    for entries, taken in ((samples, True), (None, True), ([], True), ("text", True), ({"a": 1}, True), (5, False),
                           ([{"duration_ms": "slow"}], False)):
        assert rust_store.call("report_ui_perf", entries) == (200, {"ok": True, "result": taken}), entries
