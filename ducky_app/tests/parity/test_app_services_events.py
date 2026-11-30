"""``app_services/uefn_events.rs`` and ``agent_crash_log.rs`` against ``frontend/uefn_events.py``
and ``frontend/agent_crash_log.py``: the same events, and one crash log both read."""

from __future__ import annotations

import json
from typing import Any

import pytest


def _probe(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/app_services/{what}", body)
    assert status == 200, (what, reply)
    return reply


@pytest.fixture
def sent(monkeypatch) -> list:
    from frontend import uefn_events

    out: list = []
    monkeypatch.setattr(uefn_events, "_send", lambda name, with_release=True, **props: out.append(
        {"name": name, "props": props, "release": with_release}))
    return out


_CALLS = [
    ("deadline", {"reason": "popup", "heavy": True, "steps": 3}),
    ("deadline", {"reason": "no_answer", "heavy": False, "steps": 1}),
    ("popup", {"title": "Verse Build Errors", "during": "build"}),
    ("popup", {"title": "Check Out Assets?", "during": "call"}),
    ("popup", {"title": "Save Content", "during": "call"}),
    ("popup", {"title": "", "during": "call"}),
    ("verse_build", {"result": "ok", "took_s": 12.5}),
    ("memory", {"grown_gb": 1.25, "freed_gb": 0.5}),
    ("memory", {"grown_gb": None, "freed_gb": 0.0}),
    ("lease", {"waited_s": 3.0, "gave_up": True}),
    ("lease", {"waited_s": 0.0, "gave_up": False}),
    ("answer", {"tool": "list_toolsets", "text": 'é {"returnValue": "{}"}'}),
    ("answer", {"tool": "call_tool", "text": "VerseStringProperty not implemented"}),
    ("answer", {"tool": "call_tool", "text": "fine"}),
]


@pytest.mark.parametrize("helper,args", _CALLS)
def test_each_helper_sends_the_same_event(rust_store, sent, helper, args):
    from frontend import uefn_events

    # Python's ``deadline`` takes call_limits.stall_reason's dict; the probe takes its reason.
    py_args = {**args, "why": {"reason": args["reason"]}} if helper == "deadline" else args
    getattr(uefn_events, helper)(**{k: v for k, v in py_args.items() if not (helper == "deadline" and k == "reason")})
    assert _probe(rust_store, "event", helper=helper, **args) == sent


def test_release_reads_the_build_version(rust_store, tmp_path):
    from pathlib import Path

    from frontend.uefn_events import release_of

    exe = tmp_path / "Engine" / "Binaries" / "Win64" / "UnrealEditorFortnite.exe"
    exe.parent.mkdir(parents=True)
    build = tmp_path / "Engine" / "Build"
    build.mkdir()
    for branch in ("++Fortnite+Release-43.10", "++Fortnite+Main", None):
        (build / "Build.version").write_text(json.dumps({"BranchName": branch}), encoding="utf-8")
        assert _probe(rust_store, "release_of", exe=str(exe)) == release_of(exe) == ("43.10" if branch and "43" in branch else "")
    assert _probe(rust_store, "release_of", exe=str(tmp_path / "x.exe")) == release_of(Path(tmp_path / "x.exe")) == ""


def test_epic_status_goes_once_a_day_per_state_across_both(rust_store, sent):
    from frontend import uefn_events

    uefn_events._status_day.clear()
    uefn_events.epic_status("")  # Python first: sends, and the day is in meta
    assert sent == [{"name": "epic.status", "props": {"state": "online"}, "release": True}]
    assert _probe(rust_store, "epic_status", reason="") == []  # Rust reads meta: already sent
    assert _probe(rust_store, "epic_status", reason="weird") == [{"name": "epic.status", "props": {"state": "other"}, "release": True}]
    sent.clear()
    uefn_events.epic_status("weird")  # Rust wrote meta first
    assert sent == []
    uefn_events._status_day.clear()


def test_one_crash_log_both_write_and_read(rust_store, monkeypatch):
    from frontend import agent_crash_log, usage_stats

    monkeypatch.setattr(usage_stats, "agent_crash", lambda *a, **k: None)
    agent_crash_log.record_crash(conv_id="c1", provider="openai", model="m", error="  timeout at C:/Users/someone/x  ",
                                 thinking="abc", answer="é", elapsed_s=3.14159, first_token_s=None)
    _probe(rust_store, "record_crash", conv_id="c2", provider="claude", model="n", error="  timeout at C:/Users/someone/x  ",
           thinking="abc", answer="é", elapsed_s=3.14159, first_token_s=0.5)
    theirs = agent_crash_log.read_crashes()
    ours = _probe(rust_store, "read_crashes")
    assert ours == theirs and [c["conv_id"] for c in ours] == ["c2", "c1"]
    strip = lambda c: {k: v for k, v in c.items() if k not in ("ts", "conv_id", "provider", "model", "first_token_s")}  # noqa: E731
    assert strip(ours[0]) == strip(ours[1])
    assert ours[0]["first_token_s"] == 0.5 and ours[1]["first_token_s"] is None
    assert _probe(rust_store, "read_crashes", limit=1) == agent_crash_log.read_crashes(limit=1)
