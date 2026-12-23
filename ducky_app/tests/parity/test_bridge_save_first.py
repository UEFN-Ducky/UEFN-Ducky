"""A Verse build or push saves UEFN's unsaved packages first, Python's
(``workflow/client.py::_presave_dirty_packages``) and Rust's (``bridge::save_first``).

Only the stand-in listener from ``test_bridge`` is reached; neither side looks at or
presses a window on this PC (Python's watchdog is not run, Rust's is off under tests).
"""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from .test_bridge import FakeListener, PythonBridge, _free_port, _rust_backend


class PythonSaveFirst(PythonBridge):
    def around(self, port: int, command: str) -> None:
        from frontend.ui_web.verse_editor.workflow import client as workflow

        self.client.set_port_override(port)
        if command in ("compileProject", "pushChanges"):
            workflow._presave_dirty_packages()


    def reload(self, port: int) -> dict | None:
        from backend.tools.core import uefn_popups

        self.client.set_port_override(port)
        return uefn_popups.reload_level_after_clean_build()


class RustSaveFirst:
    def __init__(self, backend) -> None:
        self.backend = backend

    def around(self, port: int, command: str) -> None:
        status, reply = self.backend.request("/__rs/bridge/save_first", {"port": port, "command": command})
        assert status == 200 and reply == {"ran": True}, reply

    def reload(self, port: int) -> dict | None:
        status, reply = self.backend.request("/__rs/bridge/save_first", {"port": port, "reload": True})
        assert status == 200, reply
        return reply["reloaded"]

    def close(self) -> None:
        self.backend.close()


@pytest.fixture
def listener():
    fake = FakeListener()
    yield fake
    fake.close()


@pytest.fixture(params=["python", "rust"])
def side(request, monkeypatch, tmp_path):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    made = PythonSaveFirst(monkeypatch) if request.param == "python" else RustSaveFirst(_rust_backend(monkeypatch, tmp_path))
    yield made
    made.close()


def _saves(listener) -> list:
    return [(c["command"], c.get("params")) for c in listener.calls]


@pytest.mark.parametrize("command", ["compileProject", "pushChanges"])
def test_a_build_or_push_saves_every_dirty_package_first(side, listener, command) -> None:
    side.around(listener.port, command)
    assert _saves(listener) == [("save_all_dirty", {"content": True, "maps": True})]


def test_other_commands_save_nothing(side, listener) -> None:
    side.around(listener.port, "getBuildState")
    assert listener.calls == []


def test_no_listener_still_builds(side) -> None:
    side.around(_free_port(), "compileProject")  # no answer to the health check: nothing sent, no error


def _opened_past_verse_errors(tmp_path) -> Path:
    skip = tmp_path / "UEFN-Ducky" / "uefn_verse_skip.json"
    skip.parent.mkdir(parents=True, exist_ok=True)
    skip.write_text(json.dumps({"at": 1}), encoding="utf-8")  # no recorded UEFN: the skip holds
    return skip


def test_a_level_opened_past_verse_errors_is_not_saved(side, listener, tmp_path) -> None:
    _opened_past_verse_errors(tmp_path)
    side.around(listener.port, "compileProject")
    assert listener.calls == []


def test_a_clean_build_reloads_that_level_and_saving_works_again(side, listener, tmp_path) -> None:
    assert side.reload(listener.port) is None and listener.calls == []  # nothing was skipped
    skip = _opened_past_verse_errors(tmp_path)
    listener.answers["execute_python"] = {"result": {"level": "/Isle/Isle", "loaded": False}, "stdout": "", "stderr": "no such level"}
    assert side.reload(listener.port) == {"loaded": False, "error": "no such level"}
    assert skip.exists()  # still not safe to save
    listener.answers["execute_python"] = {"result": {"level": "/Isle/Isle", "loaded": True}, "stdout": "", "stderr": ""}
    assert side.reload(listener.port) == {"level": "/Isle/Isle", "loaded": True}
    assert "level_sub.load_level(path)" in listener.calls[-1]["params"]["code"]
    side.around(listener.port, "compileProject")
    assert _saves(listener)[-1] == ("save_all_dirty", {"content": True, "maps": True})
