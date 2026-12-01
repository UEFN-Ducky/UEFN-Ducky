"""Saved workflows, their folders, versions, the node catalog and templates: the same
answers from both backends on one ducky.db, and a workflow either one saved opens in the
other with every node and wire. Tests taking ``account`` run signed out and signed in."""

from __future__ import annotations

import json
import time
from typing import Any

import pytest

from frontend.ui_web.call_pools import CACHE_TTL_S

from .parity_harness import plain

_GRAPH = {
    "nodes": [
        {"id": "s", "type": "start.manual", "x": 1, "y": "2", "label": "Go", "width": 9000, "color": "blue", "locked": True, "icon": "⚡"},
        {"id": "in", "type": "flow.input", "config": {"inputs": [{"name": "topic", "default": 3, "type": "TEXT"}, {"name": "topic"}]}},
        {"id": "t", "type": "input.text", "config": {"value": "héllo"}, "description": "words"},
        {"id": "out", "type": "flow.output", "config": {"outputs": [{"name": "answer", "type": "json"}]}},
        {"id": "", "type": "dropped"},
    ],
    "edges": [
        {"source": "s", "target": "out"}, {"source": "s", "target": "out", "kind": "main"},
        {"source": "t", "target": "out", "kind": "data", "source_pin": "text", "target_pin": "value"},
        {"source": "in", "target": "out", "kind": "data", "source_pin": "topic", "target_pin": "value"},
        {"source": "s", "target": "missing"},
    ],
    "groups": [{"id": "g", "name": " ", "node_ids": ["s", "t"], "color": "red"}, {"id": "e", "node_ids": []}],
}
_DOC = {"id": "wf-1", "name": " First ", "description": "d", "enabled": True, "folder": " Tests / Smoke ", "graph": _GRAPH,
        "keep_runs": "5", "created_by": {"conv_id": "c1", "name": "Dev", "extra": 1}}


def _both(python: Any, rust: Any, method: str, *args: Any) -> Any:
    """The answer to a call that changes nothing, equal from both."""
    theirs, ours = plain(python.call(method, *args)), plain(rust.call(method, *args))
    for _, reply in (theirs, ours):
        # custom templates list in file name order, and each name is a fresh id: sort by name
        rows = (reply.get("result") or {}).get("templates") if isinstance(reply, dict) else None
        if isinstance(rows, list):
            rows.sort(key=lambda t: (not str(t.get("id", "")).startswith("custom:"), str(t.get("name"))))
    assert ours == theirs, f"{method}{args}: rust {ours} != python {theirs}"
    assert theirs[0] == 200, theirs
    return theirs[1]["result"]


def _ok(backend: Any, method: str, *args: Any) -> Any:
    status, reply = plain(backend.call(method, *args))
    assert status == 200 and reply["ok"] is True and reply["result"].get("ok", True) is True, (method, args, reply)
    return reply["result"]


# --------------------------------------------------------------------------- pure parts


def _probe(rust: Any, what: str, value: Any, **more: Any) -> Any:
    status, reply = rust.request(f"/__rs/workflows/{what}", {"value": value, **more})
    assert status == 200, reply
    return reply


def test_builtin_catalog_is_pythons(rust_store):
    from backend.automations.catalog import BUILTIN_NODES, DATA_NODES
    from backend.automations.node_library import LIBRARY

    assert _probe(rust_store, "builtin_nodes", None) == plain(BUILTIN_NODES + DATA_NODES + LIBRARY)


def test_builtin_templates_are_pythons(rust_store):
    from backend.automations import templates as t
    from backend.automations.pipeline_templates import CATEGORY_ORDER, PIPELINE_TEMPLATES

    rows = []
    for row in [*PIPELINE_TEMPLATES, *t.BUILTIN_TEMPLATES]:
        try:
            bundle = t.bundle_of(row)
        except ValueError:
            continue
        graph = t.normalize_graph(row.get("graph"))
        name = str(row.get("label") or row.get("name") or row.get("id"))
        required = t._template_requires(row, *([w["graph"] for w in bundle["workflows"]] if bundle else [graph]))
        rows.append(t._shaped({
            "id": str(row["id"]), "name": name, "label": name, "description": str(row.get("description") or ""),
            "icon": str(row.get("icon") or ("📁" if bundle else "⚡")), "kind": "builtin",
            "category": t._category(row.get("category") or t.BUILTIN_CATEGORIES.get(str(row["id"])), "UEFN"),
            "requires_plugins": required,
        }, bundle, graph))
    assert _probe(rust_store, "builtin_templates", None) == plain({"categories": list(CATEGORY_ORDER), "templates": rows})


_GRAPHS = [
    _GRAPH, None, [], {"nodes": "x"}, {"nodes": [{"id": 1, "type": 2, "width": "inf", "x": True}]},
    {"nodes": [{"id": "a", "type": "t", "width": "300", "icon": "a b"}, {"id": "b", "type": "t", "icon": "123456789"}],
     "edges": [{"source": "a", "target": "b", "kind": "  "}, {"source": "a", "target": "b", "kind": "data", "source_pin": "p"}]},
    {"nodes": [{"id": "a", "type": "t"}], "groups": [
        {"id": "g1", "node_ids": ["a"], "parent_id": "g2", "locked": True, "icon": "📁"}, {"id": "g2", "node_ids": [], "parent_id": "g1"},
        {"id": "g3", "node_ids": [], "parent_id": "g1"}, {"id": "g1", "node_ids": ["a"]}, "junk", {"id": "g4"}]},
]


@pytest.mark.parametrize("graph", _GRAPHS)
def test_graphs_are_tidied_alike(rust_store, graph):
    from backend.automations.store import normalize_graph, signature_of, trigger_of

    tidy = normalize_graph(graph)
    assert _probe(rust_store, "normalize_graph", graph) == plain(tidy)
    assert _probe(rust_store, "signature_of", tidy["nodes"]) == plain(signature_of(tidy["nodes"]))
    assert _probe(rust_store, "trigger_of", tidy["nodes"]) == plain(trigger_of(tidy["nodes"]))


@pytest.mark.parametrize("folder", ["", None, 3, " a  b \\ /c/", "x" * 700, "é/ /\tq"])
def test_folders_are_tidied_alike(rust_store, folder):
    from backend.automations.store import normalize_folder

    assert _probe(rust_store, "normalize_folder", folder) == normalize_folder(folder)


@pytest.mark.parametrize("cfg", [{"interval_seconds": 86400}, {"interval_seconds": "90"}, {"cron": "0 * * * *"}, {}])
def test_schedules_read_alike(rust_store, cfg):
    from backend.automations.store import trigger_of

    nodes = [{"type": "start.cron", "config": cfg}]
    assert _probe(rust_store, "trigger_of", nodes) == trigger_of(nodes)


@pytest.mark.parametrize("keep", [None, 0, 5, "7", "x", 500, -3, True, 2.9, [1]])
def test_run_caps_read_alike(rust_store, keep):
    from backend.automations.store import keep_runs

    assert _probe(rust_store, "keep_runs", {"keep_runs": keep}) == keep_runs({"keep_runs": keep})


def test_docs_encode_to_the_same_bytes(rust_store):
    from backend.uefn_plugins.scopes import encode_doc

    doc = {"id": "a", "name": "Ö ✓", "updated": 1795842220.758093, "tiny": 1e-07, "graph": _GRAPH, "n": [1, 2.5, None, True]}
    assert _probe(rust_store, "encode_doc", doc) == encode_doc(doc).decode("utf-8")


@pytest.mark.parametrize("bundle", [
    {"root": "a/b", "folders": ["x", "x", " y / z ", 3], "workflows": [{"name": " ", "folder": "x"}, {"key": "k", "graph": _GRAPH}]},
    {"version": 2, "workflows": []}, {"workflows": [{"key": "a"}, {"id": "a"}]}, {"workflows": ["no"]}, "no",
    {"workflows": [], "folders": "no"}, {"version": 1.0, "workflows": [], "root": None},
])
def test_bundles_are_checked_alike(rust_store, bundle):
    from backend.automations.bundles import BundleError, clean_bundle

    try:
        theirs: Any = {"bundle": plain(clean_bundle(bundle))}
    except BundleError as exc:
        theirs = {"error": str(exc)}
    assert _probe(rust_store, "clean_bundle", bundle) == theirs


@pytest.mark.parametrize("row", [
    {"plugin_id": "p", "id": "p.send", "fields": [{"id": "to", "options": ["a", {"value": "b"}, {"label": "x"}, " "]},
                                                   {"id": "w", "type": "backend"}, {"label": "no id"}], "exec": False,
     "outputs": [{"id": "x", "type": "IMAGE", "required": 1, "default": 0}, {"id": "x"}]},
    {"plugin_id": "off", "id": "o"}, {"type": "bare"}, {"id": ""}, "junk",
])
def test_plugin_nodes_read_alike(rust_store, row):
    from backend.automations.catalog import _plugin_node

    ours = _probe(rust_store, "plugin_node", row, enabled=["p"], role="action", group="")
    assert ours == plain(_plugin_node(row, {"p"}, role="action", default_group=""))


# --------------------------------------------------------------------------- the store


def test_a_workflow_saved_by_one_opens_in_the_other(python, rust_store, account):
    rust = rust_store
    saved = _ok(python, "save_workflow", _DOC)["workflow"]
    got = _both(python, rust, "get_workflow", "wf-1")
    assert got["workflow"]["graph"] == saved["graph"] and got["workflow"]["name"] == "First"
    _both(python, rust, "list_workflows")
    # Rust saves over it: Python reads every node and wire back.
    renamed = _ok(rust, "save_workflow", {"id": "wf-1", "name": "Second", "graph": saved["graph"]})["workflow"]
    assert renamed["name"] == "Second" and renamed["graph"] == saved["graph"]
    assert renamed["updated"] > saved["updated"]
    assert _both(python, rust, "get_workflow", "wf-1")["workflow"]["name"] == "Second"
    versions = _both(python, rust, "list_workflow_versions", "wf-1")["versions"]
    assert [v["name"] for v in versions] == ["Second", "First"]
    _both(python, rust, "get_workflow_version", "wf-1", versions[1]["id"])
    _both(python, rust, "get_workflow_version", "wf-1", "nope")
    # A new one from Rust, opened by Python.
    made = _ok(rust, "save_workflow", {"name": "", "graph": {"nodes": [{"id": "c", "type": "start.chat"}]}})["workflow"]
    assert made["name"] == "Untitled"
    _both(python, rust, "get_workflow", made["id"])
    # The app keeps a list read for a second (call_pools / api::shared); the harness's Python call skips it.
    time.sleep(CACHE_TTL_S)
    _both(python, rust, "list_workflows")


def test_refusals_are_alike(python, rust_store, account):
    rust = rust_store
    _ok(python, "save_workflow", _DOC)
    for args in [({"id": "Bad Id"},), ({"name": "x"}, "space-9"), ({"id": "_folders"},), ({"id": "wf-1", "base_updated": 1.0},),
                 ({"id": "wf-1", "base_updated": "abc"},)]:
        _both(python, rust, "save_workflow", *args)
    for method, args in [("get_workflow", ("",)), ("get_workflow", ("nope",)), ("delete_workflow", ("nope",)),
                         ("delete_workflow", (" ",)), ("set_workflow_folder", ("nope", "x")), ("clear_workflow_runs", ("nope",)),
                         ("set_workflow_run_here", ("nope", True)), ("move_workflow_folder", ("local", "", "x")),
                         ("move_workflow_folder", ("local", "a", "a/b")), ("move_workflow_folder", ("local", "a", "a")),
                         ("add_workflow_folder", ("local", " / ")), ("add_workflow_folder", ("space-9", "x")),
                         ("export_workflow_folder", ("local", "nowhere")), ("copy_workflow", ("nope", "local")),
                         ("import_workflow_bundle", ({"version": 3, "workflows": []},))]:
        _both(python, rust, method, *args)


def test_folders_move_alike(python, rust_store, account):
    rust = rust_store
    _ok(python, "save_workflow", _DOC)
    _ok(rust, "add_workflow_folder", "local", "Empty/Inner")
    _both(python, rust, "export_workflow_folder", "local", "")
    _ok(rust, "set_workflow_folder", "wf-1", "Elsewhere")
    _both(python, rust, "export_workflow_folder", "local", "")  # "Tests/Smoke" stays listed
    _ok(python, "move_workflow_folder", "local", "Empty", "Moved")
    _both(python, rust, "export_workflow_folder", "local", "Moved")
    assert _ok(rust, "move_workflow_folder", "local", "Elsewhere", "Moved")["moved"] == 1
    _both(python, rust, "export_workflow_folder", "local", "")
    _both(python, rust, "list_workflows")


def test_runs_here_copies_and_deletes_alike(python, rust_store, account):
    rust = rust_store
    _ok(python, "save_workflow", _DOC)
    assert _ok(rust, "set_workflow_run_here", "wf-1", True)["workflow"]["run_here"] is True
    _both(python, rust, "get_workflow", "wf-1")
    assert _ok(rust, "clear_workflow_runs", "wf-1") == {"ok": True}
    copy = _ok(rust, "copy_workflow", "wf-1", "local")["workflow"]
    assert copy["id"] != "wf-1" and copy["graph"] == _ok(python, "get_workflow", "wf-1")["workflow"]["graph"]
    _both(python, rust, "get_workflow", copy["id"])
    _both(python, rust, "copy_workflow", "wf-1", "local", True)  # a move to where it is: itself
    assert _ok(rust, "delete_workflow", copy["id"]) == {"ok": True}
    _both(python, rust, "get_workflow", copy["id"])
    _both(python, rust, "list_workflows")


def test_a_bundle_imported_by_one_lists_in_the_other(python, rust_store, account):
    rust = rust_store
    bundle = {"root": "Pack", "folders": ["Sub"], "workflows": [
        {"key": "main", "name": "Main", "graph": {"nodes": [{"id": "c", "type": "workflow.call", "config": {"workflow_id": "@helper"}}]}},
        {"key": "helper", "name": "Helper", "folder": "Sub", "graph": {"nodes": [{"id": "c", "type": "workflow.call", "config": {"workflow_id": "outside-1"}}]}},
    ]}
    made = _ok(rust, "import_workflow_bundle", bundle, "local", "", "")
    assert made["folder"] == "Pack" and made["outside"] == ["outside-1"]
    ids = {row["key"]: row["id"] for row in made["workflows"]}
    main = _both(python, rust, "get_workflow", ids["main"])["workflow"]
    assert main["graph"]["nodes"][0]["config"]["workflow_id"] == ids["helper"]
    again = _ok(python, "import_workflow_bundle", bundle, "local", "", "")
    assert again["folder"] == "Pack (2)"
    _both(python, rust, "export_workflow_folder", "local", "")


# --------------------------------------------------------------------------- catalog and templates


def _without_backends(answer: Any) -> Any:
    """ponytail: the media nodes' backend dropdown moves with the media port (R6.2)."""
    status, reply = answer
    for node in (reply.get("result") or {}).get("nodes") or []:
        node.pop("backends", None)
    return status, reply


@pytest.mark.parametrize("args", [(), ("", "all"), ("nobody", ""), ("", "config_fields,inputs")])
def test_the_catalog_is_alike(python, rust_store, args):
    theirs = _without_backends(plain(python.call("list_workflow_nodes", *args)))
    ours = _without_backends(plain(rust_store.call("list_workflow_nodes", *args)))
    assert ours == theirs


def test_templates_save_use_and_delete_alike(python, rust_store, account):
    rust = rust_store
    _both(python, rust, "list_workflow_templates")
    row = _ok(rust, "save_workflow_template", "Mine", "words", "", json.dumps(_GRAPH), "", " my   shelf ")["template"]
    assert row["id"].startswith("custom:") and row["category"] == "my shelf" and row["icon"] == "⚡"
    _both(python, rust, "list_workflow_templates")
    used = _ok(rust, "use_workflow_template", row["id"], "local", "From templates", "")["workflow"]
    _both(python, rust, "get_workflow", used["id"])
    _ok(python, "save_workflow", _DOC)
    folder = _ok(python, "save_workflow_template", "Kept", "", "", "", "", "", "local", "Tests")["template"]
    assert folder["shape"] == "bundle"
    _both(python, rust, "list_workflow_templates")
    tree = _ok(rust, "use_workflow_template", folder["id"], "local", "", "")
    assert tree["shape"] == "bundle" and tree["folder"] == "Tests (2)"  # the folder's own name; "Kept" names the template
    for refused in [("", ""), ("x", "", "", "", "builtin:1")]:
        _both(python, rust, "save_workflow_template", *refused)
    # The JSON parser's own words follow the colon (serde vs json): both refuse alike up to there.
    bad = [plain(b.call("save_workflow_template", "x", "", "", "{bad"))[1]["result"] for b in (python, rust)]
    assert all(r["ok"] is False and r["error"].startswith("bad graph_json: ") for r in bad), bad
    _both(python, rust, "use_workflow_template", "nope")
    assert _ok(rust, "delete_workflow_template", row["id"]) == {"ok": True}
    _both(python, rust, "delete_workflow_template", row["id"])
    _both(python, rust, "list_workflow_templates")
