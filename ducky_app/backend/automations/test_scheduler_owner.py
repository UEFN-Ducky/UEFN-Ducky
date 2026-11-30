"""Exactly one workflow scheduler per mode: Rust's (``lib.rs::rust_schedules``) by default,
Python's only with ``DUCKY_WORKFLOW_SCHEDULER=python``, neither with ``off``."""

import pytest

from backend.automations import scheduler


def _rust_schedules(named):
    # Mirrors lib.rs::rust_schedules (its Rust test checks the same table).
    return (named or "").strip() in ("", "rust")


@pytest.mark.parametrize("named, owners", [
    (None, 1), ("", 1), ("rust", 1), ("python", 1), ("off", 0),
])
def test_one_scheduler_per_mode(named, owners):
    assert scheduler.python_schedules(named) + _rust_schedules(named) == owners
    assert scheduler.python_schedules(named) == (named == "python")


def test_the_app_start_hook_starts_python_only_when_named(monkeypatch):
    started = []
    monkeypatch.setattr(scheduler, "start_scheduler", lambda: started.append(1))
    for named in (None, "rust", "off"):
        if named is None:
            monkeypatch.delenv("DUCKY_WORKFLOW_SCHEDULER", raising=False)
        else:
            monkeypatch.setenv("DUCKY_WORKFLOW_SCHEDULER", named)
        scheduler.start_scheduler_if_named()
    assert started == []
    monkeypatch.setenv("DUCKY_WORKFLOW_SCHEDULER", "python")
    scheduler.start_scheduler_if_named()
    assert started == [1]


def test_app_start_uses_the_named_hook():
    from frontend.ui_web.webview_app import BACKGROUND_STARTERS

    funcs = [f for _, module, fs in BACKGROUND_STARTERS if module == "backend.automations.scheduler" for f in fs]
    assert funcs == ["start_scheduler_if_named"]
