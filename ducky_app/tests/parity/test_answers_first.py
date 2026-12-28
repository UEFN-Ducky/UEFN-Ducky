"""A message sent into a working agent's turn, from the panel to the answer, with the stand-in
agent of ``tests/live/steer_answers.py`` (no model, real tool calls): the tester tells an answer in
the chat from one in a thought and from none, an agent that says nothing is reminded once, and
Ducky's words to the agent are never shown as the person's."""

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path

import pytest

from .parity_harness import backend_exe

_LIVE = Path(__file__).resolve().parents[3] / "tests" / "live" / "steer_answers.py"
_spec = importlib.util.spec_from_file_location("steer_answers", _LIVE)
live = importlib.util.module_from_spec(_spec)
sys.modules["steer_answers"] = live
_spec.loader.exec_module(live)


def test_where_an_answer_landed() -> None:
    def ev(kind: str, text: str = "") -> dict:
        return {"type": kind, "text": text}

    asked = [ev("tool"), ev("tool_done"), ev("text_delta", "before"), ev("user_steered", "eta?")]
    first = live.read_run([*asked, ev("thinking", "hm"), ev("text_delta", "Ten "), ev("text_delta", "minutes."), ev("tool"), ev("text_delta", "Done.")])
    assert (first["first"], first["later"], first["thought"], first["calls_before_text"]) == ("Ten minutes.", "Done.", "hm", 0)
    assert (first["bold"], first["sections"]) == (False, 0)
    full = live.read_run([*asked, ev("text_delta", "**Ten minutes.**\n\n## Done\n- 6 files\n\n## Left\n1. 4 files")])
    assert (full["bold"], full["sections"]) == (True, 2)
    late = live.read_run([*asked, ev("tool"), ev("tool"), ev("text_delta", "Ten minutes.")])
    assert (late["first"], late["later"], late["calls_before_text"]) == ("", "Ten minutes.", 2)
    silent = live.read_run([*asked, ev("thinking", "Ten minutes."), ev("tool")])
    assert (silent["first"], silent["later"], silent["calls_before_text"]) == ("", "", 1)
    assert live.verdict(first, {"first": True, "chat": True}) == "first"
    assert live.verdict(first, {"first": False, "chat": True}) == "later"
    assert live.verdict(silent, {"thought": True}) == "thought"
    assert live.verdict(silent, {}) == "none"
    assert live.verdict(live.read_run([ev("tool")]), {}) == "not delivered"


@pytest.fixture
def copy(tmp_path):
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend` in native_launcher/")
    live.install_stand_in(tmp_path)
    app = live.Copy(exe.parent, tmp_path, {}, app=Path(__file__).resolve().parents[2], exe=exe)
    jobs = tmp_path / "home" / "Documents" / "jobs"
    jobs.mkdir(parents=True)
    app.call("set_project_root", path=str(jobs))
    yield app, jobs
    app.close()


def test_the_person_is_answered_or_the_agent_is_reminded(copy) -> None:
    app, jobs = copy
    runs = [live.one_run(app, jobs, "stand-in", behaviour, "eta", 1, "high") for behaviour in ("answers", "thinks", "silent", "follows", "note", "reminded")]
    judged = live.judge_words(runs)
    said = {run["id"].split()[1]: live.verdict(run, judged.get(run["id"], {})) for run in runs}
    assert said == {"answers": "first", "thinks": "thought", "silent": "none", "follows": "later", "note": "first", "reminded": "later"}, runs
    assert runs[0]["first"].endswith("files are read.\n\nGoing on."), "its answer is a paragraph of its own"
    asked = live.MESSAGES["eta"][0]
    for run in runs:
        assert run["done"] and run["over"] and not run["errors"], run
        assert run["bubble"] == [asked], (run["id"], "only the person's own words are shown, live and saved")
        events = app.events[run["conv"]]
        assert [e["text"] for e in events if e["type"] == "user_steered"] == [asked]
        results = [json.dumps(e["tool"]) for e in events if e["type"] == "tool_done"]
        reminders = sum("still waiting" in result for result in results)
        behaviour = run["id"].split()[1]
        # An agent that takes user messages is told in one, never in a tool result, which it distrusts.
        assert reminders == (behaviour == "reminded"), (behaviour, "once, and only when no word came")
        assert sum(asked in result for result in results) == (behaviour in ("note", "reminded")), behaviour
        if behaviour in ("follows", "reminded"):
            assert run["calls_before_text"] == 1, (behaviour, "it answers at its next step")
