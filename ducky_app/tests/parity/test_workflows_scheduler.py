"""The workflow scheduler and the model steps' request on both backends.

The clock is fake: fixed moments, read on this PC's own clock face by both. Python's real
``_tick`` runs with its clock, store and starter patched, so nothing runs; no model is
called (only what would be sent is compared)."""

from __future__ import annotations

import base64
import io
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

# Mondays, Sundays, month ends, midnight and a minute boundary, in this PC's zone.
_AT = [datetime(2026, 11, 2, 9, 30, 5).timestamp(), datetime(2026, 11, 1, 0, 0, 59).timestamp(),
       datetime(2026, 12, 31, 23, 45, 0).timestamp(), datetime(2026, 6, 15, 12, 15, 30).timestamp()]
_EXPRS = ["* * * * *", "30 9 * * 1-5", "30 9 * * 0", "0 0 * * 0", "*/15 * * * *", "45 23 31 12 *", "0,15,30,45 * * * *",
          "15 12 15 6 1", "5-10 * * * *", "*/0 * * * *", "x * * * *", "30 9 * *", "", "  30   9 * * *  ", "-5 * * * *"]


def _probe(rust: Any, what: str, value: Any, **more: Any) -> Any:
    status, reply = rust.request(f"/__rs/workflows/{what}", {"value": value, **more})
    assert status == 200, reply
    return reply


@pytest.mark.parametrize("expr", _EXPRS)
def test_cron_is_pythons(rust_store, expr):
    from backend.automations.scheduler import cron_due

    for at in _AT:
        for last in (0.0, at - 5, at - 61, at + 3600):
            ours = _probe(rust_store, "cron_due", expr, at=at, last_run=last)
            assert ours == cron_due(expr, datetime.fromtimestamp(at), last), (expr, datetime.fromtimestamp(at), last)


def test_intervals_are_pythons(rust_store):
    from backend.automations.scheduler import interval_due

    for seconds, last, now in [(60, 0, 5), (60, 10, 70), (60, 10, 69.9), (0, 0, 1), (-5, 0, 1), (3600, 100, 100 + 86400 * 3)]:
        assert _probe(rust_store, "interval_due", seconds, last_run=last, now=now) == interval_due(seconds, last, now)


def _workflows(now: float) -> list[dict[str, Any]]:
    def cron(nid: str, **cfg: Any) -> dict[str, Any]:
        return {"id": nid, "type": "start.cron", "config": cfg}

    def wf(wid: str, nodes: list[Any], **more: Any) -> dict[str, Any]:
        return {"id": wid, "name": wid.upper(), "enabled": True, "last_run": 0.0, "owner": {"kind": "local"}, "graph": {"nodes": nodes}, **more}

    return [
        wf("first-never", [cron("never", cron="0 0 1 1 *"), cron("now", cron="* * * * *")]),
        wf("interval", [cron("i", interval_seconds="600")], last_run=now - 601),
        wf("interval-soon", [cron("i", interval_seconds=600)], last_run=now - 500),
        wf("same-minute", [cron("c", cron="* * * * *")], last_run=now),
        wf("never-ran", [cron("i", interval_seconds=30)]),
        wf("slept-a-week", [cron("i", interval_seconds=60)], last_run=now - 7 * 86400),
        wf("off", [cron("i", interval_seconds=1)], enabled=False),
        wf("shared", [cron("i", interval_seconds=1)], owner={"kind": "shared"}),
        wf("shared-here", [cron("i", interval_seconds=1)], owner={"kind": "shared"}, run_here=True),
        wf("no-kind", [cron("i", interval_seconds=1)], owner={}),
        wf("chat", [{"id": "s", "type": "start.chat"}, "junk", cron("late", interval_seconds=1)]),
        wf("bad-config", [{"id": "b", "type": "start.cron", "config": "x"}, cron("c", cron="* * * * *")]),
        wf("empty", [cron("e")]),
    ]


@pytest.mark.parametrize("at", _AT)
def test_a_tick_starts_what_pythons_starts(rust_store, monkeypatch, at):
    from backend.automations import scheduler

    workflows = _workflows(at)
    started: list[list[str]] = []

    class _Clock(datetime):
        @classmethod
        def now(cls, tz=None):  # noqa: ANN001 - datetime's own signature
            return datetime.fromtimestamp(at)

    monkeypatch.setattr(scheduler, "time", SimpleNamespace(time=lambda: at))
    monkeypatch.setattr(scheduler, "datetime", _Clock)
    monkeypatch.setattr(scheduler, "all_workflows", lambda: workflows)
    monkeypatch.setattr(scheduler.shared, "background", lambda wfs, now: [])
    monkeypatch.setattr(scheduler, "_start", lambda wid, node: started.append([wid, node]) or object())
    scheduler._tick()
    assert _probe(rust_store, "due_starts", workflows, now=at) == started


@pytest.mark.parametrize("seconds", [0, 59, 60, 120, 900, -60])
def test_due_soon_is_pythons(rust_store, monkeypatch, seconds):
    from backend.automations import scheduler

    for at in _AT:
        workflows = _workflows(at) + [{"id": "q", "enabled": True, "graph": {"nodes": [{"id": "c", "type": "start.cron", "config": {"cron": "*/15 * * * *"}}]}}]
        monkeypatch.setattr(scheduler, "all_workflows", lambda wfs=workflows: wfs)
        assert _probe(rust_store, "due_within", workflows, seconds=seconds, now=at) == scheduler.due_within(seconds, at)


# ---------------------------------------------------------------- model steps


def test_a_model_request_checks_the_prompt_and_pictures_as_python(rust_store, tmp_path: Path):
    from PIL import Image

    from backend.automations.llm_complete import complete_prompt, image_attachment

    assert _probe(rust_store, "llm_request", None, prompt="  ") == {"error": complete_prompt("openai", "  ")["error"]}
    gone = str(tmp_path / "gone.png")
    with pytest.raises(ValueError) as missing:
        image_attachment(gone)
    assert _probe(rust_store, "llm_request", None, prompt="hi", images=[gone]) == {"error": str(missing.value)}

    small, odd = tmp_path / "small.png", tmp_path / "wide.bmp"
    Image.new("RGB", (8, 8), (10, 20, 30)).save(small)
    Image.new("RGB", (3000, 10), (200, 100, 50)).save(odd)
    sent = _probe(rust_store, "llm_request", None, model="openai:gpt-6", system="Short", prompt=" look ", images=[str(small), str(odd)])
    assert {k: sent[k] for k in ("model", "system", "prompt")} == {"model": "openai:gpt-6", "system": "Short", "prompt": "look"}
    theirs = [image_attachment(str(small)), image_attachment(str(odd))]
    ours = sent["attachments"]
    # A picture sent as it is: the same bytes. One scaled: a JPEG in the same box (encoders differ).
    assert [(a["kind"], a["name"], a["mime"]) for a in ours] == [(t.kind, t.name, t.mime) for t in theirs]
    assert ours[0]["data_base64"] == theirs[0].data_base64
    with Image.open(io.BytesIO(base64.b64decode(ours[1]["data_base64"]))) as img:
        assert img.format == "JPEG" and img.size[0] == 2048 and img.size[1] <= 10
