"""usage_events.json is usage_events.EVENTS as data: the Rust backend checks events against it.

After an intended change to the list, regenerate it from ducky_app/:
python -m frontend.test_usage_events_list
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from frontend import usage_events as ev

LIST = Path(__file__).with_name("usage_events.json")


def _rule(rule: Any) -> list[Any]:
    """One prop's rule, read the way ``ev.validate`` reads it."""
    if rule == ev.YES_NO:
        return ["yes_no"]
    if rule[0] == "bucket":
        return ["bucket", rule[2], [list(step) for step in rule[1]]]
    if rule[0] in ("slug", "version"):
        return [rule[0]]
    return ["enum", *rule]


def listed() -> dict[str, Any]:
    events = {name: {prop: _rule(rule) for prop, rule in spec.items()} for name, spec in ev.EVENTS.items()}
    return {"ui": sorted(ev.UI_EVENTS), "events": events}


def test_the_list_file_is_the_list() -> None:
    assert json.loads(LIST.read_text(encoding="utf-8")) == listed(), (
        "usage_events.EVENTS changed. Regenerate: python -m frontend.test_usage_events_list"
    )


PC = {"os": "windows", "arch": "x64"}
SANDBOX_EVENTS = {
    "sandbox.walls": {"level", "backend", "why", "caps", "os", "arch"},
    "sandbox.vm": {"what", "ok", "time", "os", "arch"},
    "sandbox.images": {"kind", "ok", "os", "arch"},
    "sandbox.walls_failed": {"word", "os", "arch"},
    "sandbox.cap_hit": {"kind", "by"},
    "sandbox.limits": {"what", "by"},
    "sandbox.check": {"line", "ok", "level", "os", "arch"},
}


def test_each_sandbox_event_is_listed() -> None:
    events = json.loads(LIST.read_text(encoding="utf-8"))["events"]
    for name, props in SANDBOX_EVENTS.items():
        assert set(events[name]) == props, name
    walls = {"level": "missing", "backend": "processcontainer", "why": "wsl", "caps": "watched", **PC}
    assert ev.validate("sandbox.walls", walls) == walls
    assert ev.validate("sandbox.walls", {**walls, "backend": "C:/Users/me/x.exe", "why": "free text"}) == {
        k: v for k, v in walls.items() if k not in ("backend", "why")
    }
    assert ev.validate("sandbox.vm", {"what": "setup", "ok": True, "time": "<1m", **PC}) == {
        "what": "setup", "ok": "yes", "time": "<1m", **PC}
    assert ev.validate("sandbox.walls_failed", {"word": "mxc.spawnfailed", **PC})["word"] == "mxc.spawnfailed"
    assert ev.validate("sandbox.cap_hit", {"kind": "sockets", "by": "watchdog"}) == {"kind": "sockets", "by": "watchdog"}
    assert ev.validate("sandbox.limits", {"what": "other", "by": "person"}) == {"what": "other", "by": "person"}


def test_sandbox_images_knows_the_row_actions() -> None:
    for kind in ("start", "remove", "image_remove", "other"):
        assert ev.validate("sandbox.images", {"kind": kind, "ok": True, **PC}) == {"kind": kind, "ok": "yes", **PC}
    assert "kind" not in ev.validate("sandbox.images", {"kind": "restart", "ok": True, **PC})


def test_perf_sample_takes_the_sandbox_numbers() -> None:
    out = ev.validate("perf.sample", {"sandbox_apps_mb": 250, "sandbox_vm_mb": 900, "sandbox_containers_n": 3})
    assert out == {"sandbox_apps": "500mb", "sandbox_vm": "2gb", "sandbox_containers": "2-4"}
    assert ev.validate("perf.sample", {"memory_mb": 300}) == {"memory": "500mb"}


if __name__ == "__main__":
    LIST.write_text(json.dumps(listed(), indent=1) + "\n", encoding="utf-8")
    print(f"{LIST.name}: {len(listed()['events'])} events")
