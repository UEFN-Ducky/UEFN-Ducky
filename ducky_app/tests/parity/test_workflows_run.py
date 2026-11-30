"""Workflow runs: the same graph runs to the same outputs in both backends, Stop ends a
run promptly, and a Custom code node stuck in a loop is ended by Stop. Tests taking
``account`` run signed out and signed in."""

from __future__ import annotations

import hashlib
import threading
import time
from typing import Any

import pytest

from .parity_harness import plain


def _ok(backend: Any, method: str, *args: Any) -> Any:
    status, reply = plain(backend.call(method, *args))
    assert status == 200 and reply["ok"] is True and reply["result"].get("ok", True) is True, (method, args, reply)
    return reply["result"]


def _result(backend: Any, method: str, *args: Any) -> Any:
    status, reply = plain(backend.call(method, *args))
    assert status == 200 and reply["ok"] is True, (method, args, reply)
    return reply["result"]


def _start(): return {"id": "s", "type": "start.manual"}
def _out(value: Any = None): return {"id": "out", "type": "flow.output", "config": {"outputs": [{"name": "answer", **({} if value is None else {"value": value})}]}}
def _main(a: str, b: str, kind: str | None = None): return {"source": a, "target": b, **({"kind": kind} if kind else {})}
def _data(a: str, pin_a: str, b: str, pin_b: str): return {"source": a, "target": b, "kind": "data", "source_pin": pin_a, "target_pin": pin_b}


_CODE = "export default async function run(input, ducky) {\n  ducky.log('half', input.n);\n  return { doubled: input.n * 2 };\n}\n"
_LOOP = "export const node = {};\nexport default async function run(input, ducky) {\n  while (true) {}\n}\n"


def _code_node(nid: str, code: str, inputs: list[str], outputs: list[str]) -> dict[str, Any]:
    pins = {"exec": True, "inputs": [{"id": p, "label": p, "type": "any"} for p in inputs], "outputs": [{"id": p, "label": p, "type": "any"} for p in outputs]}
    return {"id": nid, "type": "code.js", "config": {"code": code, "code_sha": hashlib.sha256(code.encode()).hexdigest(), "pins": pins,
                                                     "settings_spec": [], "uses": {}, "problems": []}}


_HELPER = {"id": "wf-helper", "name": "Helper", "graph": {
    "nodes": [{"id": "in", "type": "flow.input", "config": {"inputs": [{"name": "x"}]}},
              {"id": "out", "type": "flow.output", "config": {"outputs": [{"name": "y", "value": "got {{x}}"}]}}],
    "edges": [_main("in", "out")]}}

_FIXTURES: dict[str, tuple[dict[str, Any], dict[str, Any]]] = {
    "data_to_return": ({
        "nodes": [_start(), {"id": "t", "type": "input.text", "config": {"value": "héllo"}}, _out()],
        "edges": [_main("s", "out"), _data("t", "text", "out", "answer")]}, {}),
    "branch_true": ({
        "nodes": [_start(), {"id": "if", "type": "logic.if", "config": {"expression": "len(prompt) > 2"}},
                  {"id": "yes", "type": "flow.output", "config": {"outputs": [{"name": "answer", "value": "yes {{prompt}}"}]}},
                  {"id": "no", "type": "flow.output", "config": {"outputs": [{"name": "answer", "value": "no"}]}}],
        "edges": [_main("s", "if"), _main("if", "yes", "true"), _main("if", "no", "false")]}, {}),
    "bad_expression": ({
        "nodes": [_start(), {"id": "if", "type": "logic.if", "config": {"expression": "1 +"}}, _out("x")],
        "edges": [_main("s", "if"), _main("if", "out")]}, {}),
    "foreach": ({
        "nodes": [_start(), {"id": "each", "type": "flow.foreach", "config": {"field": "items"}},
                  {"id": "w", "type": "flow.wait", "config": {"seconds": 0}}, _out("{{item}}")],
        "edges": [_main("s", "each"), _main("each", "w", "each"), _main("each", "out", "done")]}, {"items": [1, "two", {"name": "three"}]}),
    "repeat": ({
        "nodes": [_start(), {"id": "r", "type": "flow.repeat", "config": {"max": 3, "expression": "attempt >= 2"}},
                  {"id": "w", "type": "flow.wait", "config": {"seconds": 0}}, _out("{{attempts}}")],
        "edges": [_main("s", "r"), _main("r", "w", "each"), _main("r", "out", "done")]}, {}),
    "call_workflow": ({
        "nodes": [_start(), {"id": "c", "type": "workflow.call", "config": {"workflow_id": "wf-helper", "args": {"x": "{{prompt}}"}}}, _out("{{y}}")],
        "edges": [_main("s", "c"), _main("c", "out")]}, {}),
    "custom_code": ({
        "nodes": [_start(), {"id": "n", "type": "input.number", "config": {"value": 21}}, _code_node("code", _CODE, ["n"], ["doubled"]), _out()],
        "edges": [_main("s", "code"), _main("code", "out"), _data("n", "value", "code", "n"), _data("code", "doubled", "out", "answer")]}, {}),
}


def _summary(run: dict[str, Any]) -> dict[str, Any]:
    """What a run made, without its ids, clocks and per-step timings."""
    steps = [(s.get("id"), s.get("type"), s.get("ok", True), s.get("error"), s.get("outputs")) for s in run.get("steps") or []]
    return {"ok": run.get("ok"), "error": run.get("error"), "outputs": run.get("outputs"), "node_outputs": run.get("node_outputs"),
            "text": run.get("text"), "steps": steps, "needs_review": run.get("needs_review")}


@pytest.mark.parametrize("name", list(_FIXTURES))
def test_fixtures_run_to_the_same_outputs(python, rust_store, account, name):
    rust = rust_store
    graph, payload = _FIXTURES[name]
    _ok(python, "save_workflow", _HELPER)
    _ok(python, "save_workflow", {"id": f"wf-{name.replace('_', '-')}", "name": name, "graph": graph})
    wid = f"wf-{name.replace('_', '-')}"
    theirs = _summary(_result(python, "run_workflow", wid, "abc", None, "", payload))
    ours = _summary(_result(rust, "run_workflow", wid, "abc", None, "", payload))
    assert ours == theirs, f"{name}: rust {ours} != python {theirs}"
    # Both logged the run: each backend reads the other's run log back.
    runs = _result(python, "get_workflow", wid)["workflow"].get("runs") or []
    assert len(runs) >= 2 and runs[-1]["ok"] == theirs["ok"]


@pytest.mark.parametrize("source", [
    "1 + 2 * 3", "7 / 2", "7 // 2", "-7 % 3", "'a' + 'b'", "len(items)", "items[1]", "user.name", "x == 1 and not y",
    "round(2.5)", "round(3.14159, 2)", "min(3, 1, 2)", "contains('hello', 'ell')", "upper(text(5))", "number('4.5') + 1",
    "matches('abc', 'b')", "items[9]", "1 +", "nope(1)", "'x' * 3", "2 ** 10", "1 < 2 < 3", "json(user)", "null ?? 4",
])
def test_expressions_evaluate_alike(rust_store, source):
    from backend.automations.expr import ExprError, evaluate

    scope = {"items": [1, "two", 3.5], "user": {"name": "Ö"}, "x": 1, "y": False}
    try:
        value = evaluate(source, dict(scope))
        theirs: Any = {"value": None if value != value else plain(value)}  # NaN: JSON carries it as null
    except ExprError as exc:
        theirs = {"error": str(exc)}
    status, reply = rust_store.request("/__rs/workflows/evaluate", {"value": source, "scope": scope})
    assert status == 200 and reply == theirs, (source, reply, theirs)


def _run_then_stop(backend: Any, wid: str, after: float) -> tuple[dict[str, Any], float]:
    """Start a run, press Stop after ``after`` seconds: its result and how long Stop took."""
    out: dict[str, Any] = {}
    worker = threading.Thread(target=lambda: out.update(_result(backend, "run_workflow", wid)), daemon=True)
    worker.start()
    time.sleep(after)
    pressed = time.monotonic()
    assert _ok(backend, "stop_workflow", wid)["stopped"] is True
    worker.join(10)
    assert not worker.is_alive(), "the run didn't end after Stop"
    return out, time.monotonic() - pressed


def test_stop_ends_a_ten_node_run_in_under_two_seconds(python, rust_store, account):
    rust = rust_store
    nodes = [_start(), *({"id": f"w{i}", "type": "flow.wait", "config": {"seconds": 5}} for i in range(9))]
    edges = [_main("s", "w0"), *(_main(f"w{i}", f"w{i + 1}") for i in range(8))]
    _ok(python, "save_workflow", {"id": "wf-slow", "name": "Slow", "graph": {"nodes": nodes, "edges": edges}})
    run, took = _run_then_stop(rust, "wf-slow", 0.5)
    assert took < 2.0, took
    assert run["ok"] is False and run["error"] == "Stopped", run
    assert _ok(rust, "stop_workflow", "wf-slow")["stopped"] is False  # nothing left running


def test_an_endless_code_node_is_stopped(python, rust_store, account):
    rust = rust_store
    graph = {"nodes": [_start(), _code_node("loop", _LOOP, [], [])], "edges": [_main("s", "loop")]}
    _ok(python, "save_workflow", {"id": "wf-loop", "name": "Loop", "graph": graph})
    run, took = _run_then_stop(rust, "wf-loop", 1.0)
    assert took < 2.0, took
    assert run["ok"] is False and run["error"] == "Stopped", run
    stopped = [s for s in run["steps"] if s.get("id") == "loop"]
    assert stopped and stopped[0].get("stopped") is True, run["steps"]


def test_triggers_and_refusals_answer_alike(python, rust_store, account):
    rust = rust_store
    for method, args in [("emit_workflow_trigger", ("", {})), ("emit_workflow_trigger", ("nobody.listens", {"a": 1})),
                         ("run_workflow", ("nope",)), ("run_workflow_node", ("nope", "x")), ("stop_workflow", ("nope",))]:
        theirs, ours = plain(python.call(method, *args)), plain(rust.call(method, *args))
        assert ours == theirs, f"{method}{args}: rust {ours} != python {theirs}"
