"""The Verse helpers of ``backend/tools/verse/`` on both backends: Python's real functions
against Rust's probe (``/__rs/tools/verse/probe``) on made-up compiler output."""

from __future__ import annotations

import json
from typing import Any

import pytest

from .test_tools_core import first_text, project, rust_call  # noqa: F401 - project is a fixture

MESSAGE = "\n".join([
    "C:\\P\\Content\\Verse\\Pack\\a.verse(3,1, 3,9) : Script error 3506: Unknown identifier `x`.",
    "  C:/P/Content/Verse/Pack/a.verse(9,2, 9,4) : Script warning 2010: unused " + "w" * 400,
    "C:/P/Content/Verse/other.verse(1,1, 1,2) : Script error 3512: no_rollback",
    "Script error 3506: again", "Script error 9999: odd", "noise line",
])
WRITTEN = {"c:/p/content/verse/pack/a.verse": "t1:Pack/a.verse"}


def _probe(rust: Any, body: dict[str, Any]) -> Any:
    status, reply = rust.request("/__rs/tools/verse/probe", body)
    assert status == 200, reply
    return reply


@pytest.mark.parametrize("message", [MESSAGE, "", "Script error 3100: a\r\nScript error 3100: b\u2028Script error 0042: c"])
def test_compile_hints_are_pythons(rust_store, message) -> None:
    from backend.tools.verse.compile_hints import hints_for

    assert _probe(rust_store, {"fn": "hints_for", "message": message}) == hints_for(message)


@pytest.mark.parametrize("message", [MESSAGE, "", "x.verse(1,1, 1,1) : Script error 1: y"])
def test_compile_lines_map_to_templates_as_python(rust_store, message) -> None:
    from backend.tools.verse.template_verify import parse_compile_message

    per_file, other = parse_compile_message(message, WRITTEN)
    assert _probe(rust_store, {"fn": "parse_compile_message", "message": message, "written": WRITTEN}) == [per_file, other]


@pytest.mark.parametrize("row", [
    {"id": "t", "files": [{"path": "a/b.verse", "content": "x"}, {"content": "no path"}, "junk"]},
    {"id": "t", "file": "packs\\one.verse", "content": "y"},
    {"id": "t"}, {"files": []}, {"id": "t", "files": [{"path": "p.verse", "content": None}]},
])
def test_template_files_are_pythons(rust_store, row) -> None:
    from backend.tools.verse.template_verify import _files_for

    assert _probe(rust_store, {"fn": "files_for", "row": row}) == [list(pair) for pair in _files_for(row)]


def test_the_build_report_is_pythons(rust_store) -> None:
    from backend.tools.verse.template_verify import parse_compile_message

    per_file, other = parse_compile_message(MESSAGE, WRITTEN)
    failing = {k: v for k, v in per_file.items() if any(e["kind"] == "error" for e in v)}
    expected = {"ok": False, "numErrors": 2, "numWarnings": 1, "failing_templates": sorted({k.split(":", 1)[0] for k in failing}),
                "per_file": per_file, "errors_outside_templates": other,
                "next": ("Fix the listed template files in the plugin source (skill_read_subskill('verse','compile_errors') "
                         "explains each code), rebuild the plugin, re-run verse_template_verify.")}
    got = _probe(rust_store, {"fn": "report", "message": "", "written": WRITTEN,
                              "compiled": {"message": MESSAGE, "numErrors": 2, "numWarnings": "1"}})
    assert got == expected and list(got) == list(expected)


STALE = {"ok": False, "error": "STALE REFLECTION on Door"}
READABLE = {"editables": {"Door": {"readable": True}, "Floor": {}}}
NOT_READABLE = {"editables": {"Door": {"readable": False}}}
AT = {"tool": "wire_x", "actor_path": "L.Dev_1", "field": "Door"}
RETRIES = [
    {"results": [{"ok": True, "n": 1}], **AT},
    {"results": [STALE, {"ok": True}], "editables": [NOT_READABLE, READABLE], **AT},
    {"results": [STALE], "editables": [NOT_READABLE], **AT},
    {"results": [STALE], "editables": [None], **AT},
    {"results": ["  ERROR: no compiled hash for Door ", "{\"ok\": true}"], "editables": [{"all_readable": 1}], **AT},
    {"results": [{"raise": "Verse class not found"}, {"raise": "STALE REFLECTION again"}], "editables": [READABLE], **AT},
    {"results": [STALE, {"raise": "other"}], "editables": [READABLE], **AT},
    {"results": [STALE, {"ok": True}], "compile": {"raise": "[WinError 10054] reset"}, "editables": [READABLE], **AT},
    {"results": [STALE], "compile": {"raise": "UEFN is not open"}, **AT},
    {"results": [STALE], "compile": {"compile": {"numErrors": 2, "message": "bad"}}, **AT},
    {"results": [STALE], "compile": {"compile": {"numErrors": "-1"}}, **AT},
    {"results": [STALE, {"ok": True}], "compile": {"compile": {"numErrors": 3, "message": "connection reset"}}, "editables": [READABLE], **AT},
    {"results": [STALE, {"ok": True}], "compile": {"compile": "not an object"}, "editables": [READABLE], **AT},
    {"results": [{"raise": "Unknown Verse field 'Door'"}, {"ok": True}], **AT},
    {"results": [{"error": "Unknown Verse field 'oor'"}], "editables": [READABLE], **AT, "field": "oor"},
    {"results": [{"raise": "Unknown Verse field 'Zap'"}], "editables": [{"editables": {}}], **AT, "field": "Zap"},
    {"results": [{"raise": "Unknown Verse field 'Zap'"}], "editables": [None], **AT, "field": "Zap"},
    {"results": [{"raise": "Unknown Verse field 'Door'"}, {"success": False}], **AT},
    {"results": [{"ok": False, "error": "no such actor"}], **AT},
    {"results": [{"raise": "boom"}], **AT},
    {"results": [STALE], "editables": [NOT_READABLE], "tool": "wire_x", "actor_path": "", "field": "Door"},
    {"results": [{"ok": True}], "locks": [["Level.dev_1", "door", "was stale"]], **AT},
]


def _python_retry(monkeypatch, case: dict[str, Any]) -> dict[str, Any]:
    from backend.tools.verse import wire_preflight as wp

    wp.reset_stale_locks()
    for actor, field, error in case.get("locks", []):
        wp.lock_stale_field(actor, field, error)
    log: list[str] = []
    state = {"calls": 0, "reads": 0, "clock": 0.0}

    def answer(value: Any) -> Any:
        if isinstance(value, dict) and list(value) == ["raise"]:
            raise RuntimeError(value["raise"])
        return value

    def editables(actor_path: str) -> Any:
        log.append(f"editables {actor_path}")
        rows = case.get("editables", [])
        at, state["reads"] = min(state["reads"], max(len(rows) - 1, 0)), state["reads"] + 1
        return rows[at] if rows else None

    def compile_verse() -> Any:
        log.append("compile")
        return answer(case.get("compile") or {"compile": {"numErrors": 0}})

    monkeypatch.setattr(wp, "_inspect_editables", editables)
    monkeypatch.setattr(wp, "_compile_verse", compile_verse)
    monkeypatch.setattr(wp, "_reload_listener", lambda: log.append("reload") or "")
    monkeypatch.setattr(wp, "_resync_stale_listener", lambda: log.append("resync") or "")
    monkeypatch.setattr(wp, "_record_failure", lambda tool, _msg: log.append(f"failure {tool}"))
    monkeypatch.setattr(wp, "_now", lambda: state["clock"])
    monkeypatch.setattr(wp, "_sleep", lambda s: state.update(clock=state["clock"] + s))

    def call() -> Any:
        rows = case["results"]
        at, state["calls"] = min(state["calls"], len(rows) - 1), state["calls"] + 1
        return answer(rows[at])

    out: dict[str, Any] = {}
    try:
        out["out"] = wp.run_with_build_retry(call, tool_name=case["tool"], actor_path=case["actor_path"], field=case["field"])
    except RuntimeError as exc:
        out["raised"] = str(exc)
    out.update(calls=state["calls"], log=log)
    wp.reset_stale_locks()
    return out


@pytest.mark.parametrize("case", RETRIES)
def test_the_wiring_retry_is_pythons(rust_store, monkeypatch, case) -> None:
    status, got = rust_store.request("/__rs/tools/verse/retry", case)
    assert status == 200, got
    expected = _python_retry(monkeypatch, case)
    assert json.dumps(got) == json.dumps(expected)


def test_no_templates_answers_as_python(project, rust_store, monkeypatch) -> None:
    from backend.tools.support import plugin_gate
    from backend.tools.verse import template_verify

    monkeypatch.setattr(template_verify, "_templates", lambda ids: [])  # no plugin host in the test
    monkeypatch.setattr(plugin_gate, "require_plugin", lambda _pid: None)  # the app's uefn plugin is on
    args = {"template_ids": "no-such-template"}
    ours = rust_call(rust_store, project, "verse_template_verify", args)
    assert json.loads(first_text(ours)) == json.loads(template_verify.verse_template_verify(**args))
