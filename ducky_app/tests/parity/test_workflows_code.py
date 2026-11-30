"""The Code tab and the steps that moved off Python: generated code, code checks, read /
edit / test of a node's code, "Use this", wire and lock rules, and Epic's status page,
answered alike by both backends. Tests taking ``account`` run signed out and signed in."""

from __future__ import annotations

import re
from typing import Any

import pytest

from .parity_harness import plain


def _result(backend: Any, method: str, *args: Any) -> Any:
    status, reply = plain(backend.call(method, *args))
    assert status == 200 and reply["ok"] is True, (method, args, reply)
    return reply["result"]


def _probe(rust: Any, what: str, body: dict[str, Any]) -> Any:
    status, reply = rust.request(f"/__rs/workflows/{what}", body)
    assert status == 200, (what, reply)
    return reply


def _specs(*types: str) -> dict[str, Any]:
    from backend.automations.catalog import node_specs

    every = node_specs()
    return {t: every[t] for t in types if t in every}


_NODES = [
    {"id": "a", "type": "text.template", "label": "Greet", "config": {"template": "Hi {{a}}", "names": ["a"]}},
    {"id": "b", "type": "logic.expression", "config": {"expression": "a + b"}},
    {"id": "c", "type": "list.get", "config": {"index": -1}},
    {"id": "d", "type": "list.join", "config": {"separator": " | "}},
    {"id": "e", "type": "list.count", "config": {}},
    {"id": "f", "type": "list.make", "config": {"names": ["x", "y"]}},
    {"id": "g", "type": "input.text", "config": {"value": "héllo"}},
    {"id": "h", "type": "input.json", "config": {"value": "{\"k\": [1, 2.5]}"}},
    {"id": "i", "type": "tool.call", "config": {"name": "ping", "arguments": {"msg": "{{prompt}}", "n": 2}}},
    {"id": "j", "type": "tool.call", "config": {}},
    {"id": "k", "type": "logic.if", "config": {"expression": "x > 1"}},
    {"id": "l", "type": "flow.repeat", "config": {"max": 4, "expression": "passed"}},
    {"id": "m", "type": "flow.branch", "config": {"field": "n", "op": "equals", "equals": "3"}},
    {"id": "n", "type": "flow.foreach", "config": {"field": "items", "continue_on_error": True}},
    {"id": "o", "type": "flow.wait", "config": {"seconds": 2}},
    {"id": "p", "type": "notify.message", "config": {"text": "done"}},
    {"id": "q", "type": "code.js", "config": {"code": ""}},
    {"id": "r", "type": "gone.plugin.node", "config": {}},
]


@pytest.mark.parametrize("node", _NODES, ids=[n["type"] + ":" + n["id"] for n in _NODES])
def test_generated_code_is_the_same(rust_store, node):
    from backend.automations.codegen import generate

    specs = _specs(*(n["type"] for n in _NODES))
    assert _probe(rust_store, "generate", {"value": node, "specs": specs}) == plain(generate(node, specs))


_CODE = [
    "",
    "export default async function run(input, ducky) { return {}; }\n",
    'export const node = { kind: "value", inputs: [{ id: "a", type: "text" }], outputs: [{ id: "b", type: "number" }], tools: ["ping"], builtins: ["list.count"] };\n'
    "export default async function run(input, ducky) { return { b: 1 }; }\n",
    'export const node = { kind: "loop" };\nexport default async function run(input, ducky) { return {}; }\n',
    'export const node = { kind: "step" };\nexport default async function run(input, ducky) { return {; }\n',
    'import x from "y";\nexport const node = {};\nexport default async function run() { return fetch("z"); }\n',
]


@pytest.mark.parametrize("code", _CODE)
def test_code_checks_are_the_same(rust_store, code):
    from backend.automations.code_check import check

    def engine_neutral(out: dict[str, Any]) -> dict[str, Any]:
        # ponytail: QuickJS and V8 word and place syntax errors their own way; both must find one, on its line.
        for p in out.get("problems") or []:
            if re.match(r"\w*Error: ", p.get("message") or ""):
                p.update(message="<engine error>", col=None)
        return out

    assert engine_neutral(_probe(rust_store, "code_check", {"value": code})) == engine_neutral(plain(check(code)))


def test_wire_and_lock_rules_are_the_same(rust_store):
    from backend.automations.code_api import dts
    from backend.automations.locks import locked_changes
    from backend.automations.pins import PIN_TYPES, accepts, check_wires

    for target in [*PIN_TYPES, "odd"]:
        for source in [*PIN_TYPES, "odd"]:
            assert _probe(rust_store, "accepts", {"target": target, "source": source}) == accepts(target, source), (target, source)
    specs = _specs("input.number", "input.image", "list.count", "text.template")
    graph = {"nodes": [{"id": "1", "type": "input.number"}, {"id": "2", "type": "text.template", "label": "T"}, {"id": "3", "type": "list.count"},
                       {"id": "4", "type": "input.image"}],
             "edges": [{"source": "1", "target": "2", "kind": "data", "source_pin": "number", "target_pin": "a"},
                       {"source": "4", "target": "2", "kind": "data", "source_pin": "image", "target_pin": "b"},
                       {"source": "1", "target": "3", "kind": "data", "source_pin": "nope", "target_pin": "list"},
                       {"source": "4", "target": "3", "kind": "data", "source_pin": "image", "target_pin": "gone"}]}
    assert _probe(rust_store, "check_wires", {"value": graph, "specs": specs}) == check_wires(graph, specs)
    old = {"nodes": [{"id": "a", "type": "t", "locked": True, "x": 1}, {"id": "b", "type": "t", "label": "B"}, {"id": "c", "type": "t"}],
           "edges": [{"source": "a", "target": "c"}],
           "groups": [{"id": "g", "name": "G", "node_ids": ["b"], "locked": True}, {"id": "h", "name": "H", "node_ids": ["c"], "parent_id": "g"}]}
    changes = [old, {**old, "edges": []}, {**old, "nodes": old["nodes"][1:]}, {**old, "groups": old["groups"][:1]},
               {**old, "nodes": [{**old["nodes"][0], "x": 1.0000001}, *old["nodes"][1:]]}]
    for new in changes:
        assert _probe(rust_store, "locked_changes", {"old": old, "new": new}) == locked_changes(old, new), new
    assert _probe(rust_store, "dts", {}) == dts()


_UP = {"components": [{"id": "fn", "name": "Fortnite", "group": True},
                      {"name": "Login", "group_id": "fn", "status": "operational"},
                      {"name": "Game Services", "group_id": "fn", "status": "degraded_performance"},
                      {"name": "Matchmaking", "group_id": "fn", "status": "operational"}]}


@pytest.mark.parametrize("summary", [
    _UP,
    {**_UP, "components": [*_UP["components"][:3], {"name": "Matchmaking", "group_id": "fn", "status": "major_outage"}]},
    {**_UP, "scheduled_maintenances": [{"name": "v40 update", "status": "in_progress", "components": [{"group_id": "fn"}]}]},
    {"components": []},
])
def test_status_page_reads_alike(rust_store, summary):
    from backend.automations.servers import fortnite_status

    assert _probe(rust_store, "fortnite_status", {"value": summary}) == plain(fortnite_status(summary))


_BLANK_CODE = (
    '// @ts-check\nexport const node = {\n  kind: "step",\n  inputs: [{ id: "text", type: "text", label: "Text" }],\n'
    '  outputs: [{ id: "text", type: "text", label: "Text" }],\n  settings: [],\n  tools: ["ping"],\n  builtins: ["list.count"],\n};\n\n'
    "export default async function run(input, ducky) {\n  ducky.log(\"Got\", input.text);\n"
    "  await ducky.tool(\"ping\", { a: 1, spend: true });\n  await ducky.builtin(\"list.count\", { list: [1, 2] });\n  return { text: input.text + \"!\" };\n}\n"
)


def _code_workflow(wid: str) -> dict[str, Any]:
    return {"id": wid, "name": "Code", "graph": {
        "nodes": [{"id": "s", "type": "start.manual"},
                  {"id": "t", "type": "text.template", "label": "Greet", "config": {"template": "Hi {{a}}"}},
                  {"id": "c", "type": "code.js", "config": {"code": _BLANK_CODE}},
                  {"id": "j", "type": "list.join", "config": {}},
                  {"id": "view", "type": "util.preview", "config": {}}],
        "edges": [{"source": "s", "target": "t"}, {"source": "t", "target": "c"},
                  {"source": "t", "target": "c", "kind": "data", "source_pin": "text", "target_pin": "text"}]}}


def _without(value: dict[str, Any], *keys: str) -> dict[str, Any]:
    return {k: v for k, v in value.items() if k not in keys}


def test_reading_a_nodes_code_is_the_same(python, rust_store, account):
    rust = rust_store
    _result(python, "save_workflow", _code_workflow("wf-code-read"))
    for nid, draft in [("t", None), ("c", None), ("s", None), ("t", {"type": "text.template", "config": {"template": "Yo"}}), ("zz", None)]:
        theirs = _result(python, "get_workflow_node_code", "wf-code-read", nid, draft)
        ours = _result(rust, "get_workflow_node_code", "wf-code-read", nid, draft)
        assert ours == theirs, (nid, draft)
    assert _result(rust, "get_workflow_node_code", "nope", "t") == _result(python, "get_workflow_node_code", "nope", "t")


@pytest.mark.parametrize("change", [
    {"code": None, "edits": [{"old": "Hi {{a}}", "new": "Hello {{a}}"}]},
    {"code": None, "edits": [{"old": "nowhere", "new": "x"}]},
    {"code": "export default async function run(input, ducky) { return {}; }\n", "edits": None},
    {"code": None, "edits": None},
    {"code": None, "edits": None, "expected_sha": "0" * 64},
])
def test_editing_a_nodes_code_is_the_same(python, rust_store, account, change):
    rust = rust_store
    for wid in ("wf-edit-py", "wf-edit-rs"):
        _result(python, "save_workflow", _code_workflow(wid))
    args = (change["code"], change["edits"], False, change.get("expected_sha"))
    theirs = _result(python, "edit_workflow_node_code", "wf-edit-py", "t", *args)
    ours = _result(rust, "edit_workflow_node_code", "wf-edit-rs", "t", *args)
    assert _without(ours, "workflow") == _without(theirs, "workflow")
    if theirs.get("ok"):
        assert ours["workflow"]["graph"] == theirs["workflow"]["graph"]
        back = _result(rust, "edit_workflow_node_code", "wf-edit-rs", "t", None, None, True)
        again = _result(python, "edit_workflow_node_code", "wf-edit-py", "t", None, None, True)
        assert _without(back, "workflow") == _without(again, "workflow")


def test_testing_draft_code_is_the_same(python, rust_store, account):
    rust = rust_store
    _result(python, "save_workflow", _code_workflow("wf-code-test"))
    for nid, code, inputs, dry in [("c", None, {"text": "hi"}, True), ("c", _BLANK_CODE.replace('"!"', '"?"'), {"text": "yo"}, True),
                                   ("c", "export default async function run() { throw new Error('bad'); }\n", {}, True),
                                   ("t", None, None, True), ("zz", None, None, True)]:
        theirs = _result(python, "test_workflow_node", "wf-code-test", nid, code, inputs, None, dry)
        ours = _result(rust, "test_workflow_node", "wf-code-test", nid, code, inputs, None, dry)
        assert _without(ours, "ms") == _without(theirs, "ms"), (nid, code)


def test_use_this_refusals_and_the_code_api_are_the_same(python, rust_store, account):
    rust = rust_store
    _result(python, "save_workflow", _code_workflow("wf-keep"))
    for args in [("wf-keep", "view"), ("wf-keep", "j"), ("nope", "x")]:
        assert _result(rust, "keep_workflow_preview", *args) == _result(python, "keep_workflow_preview", *args), args
    theirs = _result(python, "workflow_code_api", ["workspace_read_file", "no_such_tool"])
    ours = _result(rust, "workflow_code_api", ["workspace_read_file", "no_such_tool"])
    assert _without(ours, "tools_dts") == _without(theirs, "tools_dts")
    assert "// no_such_tool: no such tool here" in ours["tools_dts"] and '"workspace_read_file": {' in ours["tools_dts"]
