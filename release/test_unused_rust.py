"""The uncalled-items check reads planted compiler JSON and lists: no compiler needed."""

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path

RELEASE = Path(__file__).resolve().parent


def _load():
    spec = importlib.util.spec_from_file_location("unused_rust_test", RELEASE / "unused_rust.py")
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    sys.modules[spec.name] = mod  # a dataclass looks its module up while it is made
    spec.loader.exec_module(mod)
    return mod


ur = _load()


def _span(file_name: str, line: str, name: str, primary: bool = True) -> dict:
    start = line.index(name) + 1
    return {"file_name": file_name, "is_primary": primary, "line_start": 7, "line_end": 7,
            "column_start": start, "column_end": start + len(name),
            "text": [{"text": line, "highlight_start": start, "highlight_end": start + len(name)}]}


def _dead(*spans: dict, code: str = "dead_code") -> str:
    return json.dumps({"reason": "compiler-message", "package_id": "backend",
                       "message": {"code": {"code": code}, "level": "warning",
                                   "message": "function is never used", "spans": list(spans),
                                   "rendered": "warning: never used"}})


def _json(*lines: str) -> str:
    noise = json.dumps({"reason": "compiler-artifact", "target": {"name": "backend"}})
    return "\n".join([noise, *lines, json.dumps({"reason": "build-finished", "success": True})]) + "\n"


TURN_WAITS = _dead(_span("crates/backend/src/api/usage_events.rs",
                         "pub fn turn_waits(x: u32) -> u32 {", "turn_waits"))
OLD_A = _dead(_span(r"C:\repo\native_launcher\crates\backend\src\old\mod.rs", "pub fn a() {}", "a"),
              _span(r"C:\repo\native_launcher\crates\backend\src\old\mod.rs", "pub fn bee() {}", "bee"))


def _lists(tmp_path: Path, **lists: str) -> Path:
    folder = tmp_path / "unused"
    folder.mkdir()
    for name, text in lists.items():
        (folder / f"{name}.txt").write_text(text, encoding="utf-8")
    return folder


def test_reads_items_from_compiler_json():
    other_lint = _dead(_span("crates/backend/src/x.rs", "let unused_var = 1;", "unused_var"),
                       code="unused_variables")
    dependency = _dead(_span(r"C:\cargo\registry\serde\src\lib.rs", "fn f() {}", "f"))
    secondary = _dead(_span("crates/backend/src/y.rs", "pub fn real() {}", "real"),
                      _span("crates/backend/src/y.rs", "pub struct Ctx;", "Ctx", primary=False))
    items = ur.parse_compiler_output(_json(TURN_WAITS, OLD_A, other_lint, dependency, secondary, "not json"))
    assert items == {("api/usage_events.rs", "turn_waits"), ("old/mod.rs", "a"),
                     ("old/mod.rs", "bee"), ("y.rs", "real")}


def test_same_name_twice_in_a_file_is_one_item_one_line_covers_it(tmp_path):
    twice = _dead(_span("crates/backend/src/a.rs", "    pub fn new() -> Self {", "new"),
                  _span("crates/backend/src/a.rs", "    fn new() -> Self {", "new"))
    folder = _lists(tmp_path, seat="a.rs::new | later the settings page builds one\n")
    problems, uncovered = ur.check(_json(twice), folder)
    assert problems == [] and uncovered == []


def test_uncovered_item_fails_and_is_named(tmp_path):
    folder = _lists(tmp_path, seat="# head\n\nold/mod.rs | old the new lock module does this\n")
    problems, uncovered = ur.check(_json(TURN_WAITS, OLD_A), folder)
    assert problems == ["not on a list: api/usage_events.rs::turn_waits"]
    assert uncovered == [("api/usage_events.rs", "turn_waits")]


def test_stale_line_fails(tmp_path):
    folder = _lists(tmp_path, seat=(
        "api/usage_events.rs::turn_waits | lost the turn wait chart\n"
        "api/usage_events.rs::gone_now | old replaced by usage::flush\n"
        "deleted.rs | test only the parity routes\n"))
    problems, _ = ur.check(_json(TURN_WAITS), folder)
    assert len(problems) == 2
    assert problems[0].startswith("covers nothing") and "unused/seat.txt:2" in problems[0]
    assert "api/usage_events.rs::gone_now" in problems[0]
    assert "unused/seat.txt:3: deleted.rs" in problems[1]


def test_question_mark_empty_and_unknown_reasons_fail(tmp_path):
    folder = _lists(tmp_path, seat=(
        "api/usage_events.rs::turn_waits | ?\n"
        "old/mod.rs::a |\n"
        "old/mod.rs::bee | maybe someday\n"))
    problems, uncovered = ur.check(_json(TURN_WAITS, OLD_A), folder)
    assert uncovered == []
    assert problems == [
        "no reason yet: unused/seat.txt:1: api/usage_events.rs::turn_waits | ?",
        "no reason yet: unused/seat.txt:2: old/mod.rs::a | (empty)",
        "reason starts with none of host, test, os, old, lost, later: "
        "unused/seat.txt:3: old/mod.rs::bee | maybe someday",
    ]


def test_line_without_reason_fails(tmp_path):
    folder = _lists(tmp_path, seat="api/usage_events.rs::turn_waits\n")
    problems, _ = ur.check(_json(TURN_WAITS), folder)
    assert "no reason: unused/seat.txt:1: api/usage_events.rs::turn_waits" in problems


def test_whole_file_line_covers_its_items(tmp_path):
    folder = _lists(tmp_path, seat="old\\mod.rs | os macOS only: the dock menu\n")
    problems, uncovered = ur.check(_json(OLD_A), folder)
    assert problems == [] and uncovered == []


def test_clean_set_passes_across_lists(tmp_path):
    folder = _lists(tmp_path,
                    one="# Seat one\napi/usage_events.rs::turn_waits | host plugin_host/usage.py\n",
                    two="old/mod.rs::a | test parity routes\nold/mod.rs::bee | Later: the import page\n")
    problems, uncovered = ur.check(_json(TURN_WAITS, OLD_A), folder)
    assert problems == [] and uncovered == []


def test_write_missing_adds_question_marks(tmp_path):
    folder = _lists(tmp_path, seat="old/mod.rs | old lock module\n")
    _, uncovered = ur.check(_json(TURN_WAITS, OLD_A), folder)
    target = ur.write_missing(folder, uncovered)
    assert target.name == "unsorted.txt"
    text = target.read_text(encoding="utf-8")
    assert text.startswith("#") and text.endswith("api/usage_events.rs::turn_waits | ?\n")
    problems, uncovered = ur.check(_json(TURN_WAITS, OLD_A), folder)
    assert uncovered == []
    assert problems == ["no reason yet: unused/unsorted.txt:6: api/usage_events.rs::turn_waits | ?"]
    ur.write_missing(folder, [("b.rs", "c")])  # a second run appends
    assert target.read_text(encoding="utf-8").endswith("turn_waits | ?\nb.rs::c | ?\n")


def test_compiler_errors_are_reported():
    error = json.dumps({"reason": "compiler-message",
                        "message": {"code": {"code": "E0425"}, "level": "error", "spans": [],
                                    "rendered": "error[E0425]: cannot find value `x`\n"}})
    assert ur.compiler_errors(_json(TURN_WAITS, error)) == ["error[E0425]: cannot find value `x`"]


def test_off_windows_skips(monkeypatch, capsys):
    monkeypatch.setattr(ur.sys, "platform", "linux")
    assert ur.main(["unused_rust.py"]) == 0
    assert "skipped" in capsys.readouterr().out
