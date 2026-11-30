"""Code review, condition checks and run cards: ``check_workflow_node_code``,
``check_workflow_expression``, ``approve_workflow_node_code``, ``dismiss_workflow_run`` and
``workflow_run_snapshot`` answered alike by both backends, and the approvals, hidden cards
and run files one backend writes read back the same by the other."""

from __future__ import annotations

import re
from typing import Any

import pytest

from .parity_harness import plain


def _both(python: Any, rust: Any, method: str, *args: Any) -> Any:
    theirs = plain(python.call(method, *args))
    ours = plain(rust.call(method, *args))
    assert ours == theirs, f"{method}{args}: rust {ours} != python {theirs}"
    return ours[1]


_CODE = "export default async function run(input, ducky) { return {}; }\n"


@pytest.mark.parametrize("code", [
    "",
    _CODE,
    'export const node = { kind: "loop" };\n' + _CODE,
    'import x from "y";\nexport const node = {};\nexport default async function run() { return fetch("z"); }\n',
])
def test_node_code_checks_alike(python, rust_store, code):
    def engine_neutral(answer: Any) -> Any:
        # ponytail: QuickJS and V8 word syntax errors their own way (as test_workflows_code); both must find one, on its line.
        for p in answer[1]["result"].get("problems") or []:
            if re.match(r"\w*Error: ", p.get("message") or ""):
                p.update(message="<engine error>", col=None)
        return answer

    theirs = engine_neutral(plain(python.call("check_workflow_node_code", code)))
    assert engine_neutral(plain(rust_store.call("check_workflow_node_code", code))) == theirs


@pytest.mark.parametrize("expression", ["", "1 + 1", "a > 1 and b", "(", "x ==", "len(items) > 0", "__import__('os')"])
def test_expression_checks_alike(python, rust_store, expression):
    _both(python, rust_store, "check_workflow_expression", expression)


def _workflow(wid: str, owner: dict[str, Any] | None = None) -> dict[str, Any]:
    wf = {"id": wid, "name": "Review", "graph": {"nodes": [
        {"id": "s", "type": "start.manual"},
        {"id": "c", "type": "code.js", "config": {"code": _CODE}},
        {"id": "t", "type": "text.template", "config": {"template": "Hi"}},
    ], "edges": [{"source": "s", "target": "c"}]}}
    if owner:
        wf["owner"] = owner
    return wf


def test_approving_code_is_the_same(python, rust_store, account):
    from backend.automations.code_approval import approval
    from backend.automations.code_check import code_sha

    sha = code_sha(_CODE)
    for wid in ("wf-review-py", "wf-review-rs"):
        assert plain(python.call("save_workflow", _workflow(wid)))[1]["ok"] is True
    for node, given in [("zz", sha), ("t", sha), ("c", "0" * 64), ("c", f"  {sha} ")]:
        theirs = plain(python.call("approve_workflow_node_code", "wf-review-py", node, given))
        ours = plain(rust_store.call("approve_workflow_node_code", "wf-review-rs", node, given))
        assert ours == theirs, (node, given)
    assert plain(rust_store.call("approve_workflow_node_code", "nope", "c", sha)) == plain(
        python.call("approve_workflow_node_code", "nope", "c", sha))
    # What each wrote, read back by Python: same approver, one approval of that code.
    mine, theirs = approval("wf-review-rs", "c", sha), approval("wf-review-py", "c", sha)
    assert mine and theirs and mine["by"] == theirs["by"] == "person", (mine, theirs)
    assert approval("wf-review-rs", "t", sha) is None


def test_shared_workflows_refuse_approval_alike(python, rust_store, account):
    from backend.automations.code_check import code_sha

    wf = _workflow("wf-review-shared", {"kind": "team", "id": "team-1"})
    status, reply = plain(python.call("save_workflow", wf))
    if status != 200 or not (reply.get("result") or {}).get("ok", reply.get("ok")):
        pytest.skip(f"this account can't save a team workflow here: {reply}")
    _both(python, rust_store, "approve_workflow_node_code", "wf-review-shared", "c", code_sha(_CODE))


@pytest.mark.parametrize(("chat", "run"), [("", "r1"), ("chat-1", ""), ("c" * 257, "r1")])
def test_bad_dismissals_refused_alike(python, rust_store, chat, run):
    _both(python, rust_store, "dismiss_workflow_run", chat, run)


def test_dismissed_cards_read_alike(python, rust_store):
    from backend.automations import chat_cards

    assert plain(rust_store.call("dismiss_workflow_run", "chat-rs", "run-1"))[1]["result"] == {"ok": True}
    assert plain(python.call("dismiss_workflow_run", "chat-py", "run-2"))[1]["result"] == {"ok": True}
    # The same pair hidden twice is one card.
    assert plain(rust_store.call("dismiss_workflow_run", "chat-py", "run-2"))[1]["result"] == {"ok": True}
    key = lambda row: (row["chat_id"], row["run_id"])  # noqa: E731
    want = [{"chat_id": "chat-py", "run_id": "run-2"}, {"chat_id": "chat-rs", "run_id": "run-1"}]
    assert sorted(chat_cards.dismissed(), key=key) == want
    for backend in (python, rust_store):
        result = plain(backend.call("workflow_run_snapshot"))[1]["result"]
        assert sorted(result["dismissed"], key=key) == want


def _events(reply: Any) -> list[dict[str, Any]]:
    return sorted(reply["result"]["events"], key=lambda e: (e["run"], e.get("workflow_sequence", 0), e["type"]))


def test_run_snapshots_read_alike(python, rust_store):
    import json

    from backend.automations import live_runs

    live_runs.start("wf-snap", "run-live")
    for event in [
        {"type": "workflow_run", "id": "wf-snap", "run": "run-live", "state": "started"},
        {"type": "workflow_step", "id": "wf-snap", "run": "run-live", "node": "a", "state": "done"},
        {"type": "workflow_step", "id": "wf-snap", "run": "run-live", "node": "a", "state": "done", "again": 1},
        {"type": "workflow_output", "id": "wf-snap", "run": "run-live", "node": "b", "value": "héllo"},
        {"type": "not_a_run_event", "id": "wf-snap", "run": "run-live"},
    ]:
        live_runs.record(event)
    # A run whose process is gone: both answer it stopped.
    live_runs.start("wf-snap", "run-dead")
    path = live_runs._path("wf-snap", "run-dead")
    data = json.loads(path.read_text(encoding="utf-8"))
    path.write_text(json.dumps({**data, "pid": 999_999_999}), encoding="utf-8")
    # One past the day runs are kept, and one that isn't a run file.
    live_runs.start("wf-snap", "run-old")
    old = live_runs._path("wf-snap", "run-old")
    old.write_text(json.dumps({**json.loads(old.read_text(encoding="utf-8")), "started": 1.0}), encoding="utf-8")
    (live_runs._directory() / "junk.json").write_text("[1]", encoding="utf-8")

    theirs = plain(python.call("workflow_run_snapshot"))[1]
    ours = plain(rust_store.call("workflow_run_snapshot"))[1]
    assert _events(ours) == _events(theirs)
    assert {e["run"] for e in _events(ours)} == {"run-live", "run-dead"}
    assert ours["result"]["dismissed"] == theirs["result"]["dismissed"]
