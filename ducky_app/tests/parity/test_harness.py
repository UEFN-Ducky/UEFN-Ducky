"""The harness itself, and the first answer both backends share: an unknown method."""

from __future__ import annotations

from pathlib import Path

import pytest

from .parity_harness import LIVE_PYTHON, backend_exe, check_same


def test_the_live_comparisons_are_listed() -> None:
    here = Path(__file__).resolve()
    live = {p.stem for p in here.parent.glob("test_*.py") if p != here and "callers(" in p.read_text(encoding="utf-8")}
    assert live == LIVE_PYTHON, "a new test of Rust states its answers; drop a file here when its comparison goes"


def test_python_answers_in_the_panel_api_envelope(python) -> None:
    assert python.call("has_any_api_key") in [(200, {"ok": True, "result": has}) for has in (True, False)]
    assert python.call("no_such_method") == (404, {"ok": False, "error": "method not allowed"})


def test_a_golden_keeps_no_machine_path_and_replays_it(monkeypatch, tmp_path) -> None:
    import base64
    import gzip

    from . import parity_harness as h

    monkeypatch.setattr(h, "_GOLDENS", tmp_path / "goldens")
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path / "app"))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    shot = tmp_path / "a b.png"
    b64 = base64.urlsafe_b64encode(str(shot).encode()).decode().rstrip("=")
    reply = {"path": str(shot), "posix": shot.as_posix(), "repo": str(h._REPO / "x"),
             "url": f"http://h/project-media/abs%3A{h.quote(shot.as_posix(), safe='')}",
             "media": f"http://h/workflow-media/ab12/{b64}/a%20b.png"}
    h._record("t.py::test_x", "m#1", (200, reply))
    stored = gzip.decompress((tmp_path / "goldens" / "t.json.gz").read_bytes()).decode()
    assert str(tmp_path.name) not in stored and h._REPO.name not in stored
    if h.sys.platform != "win32":
        # off Windows the replay re-signs the media link for the path as this OS spells it
        from backend.automations import files

        reply["media"] = reply["media"].replace("/ab12/", f"/{files._sign(str(shot))}/")
    assert h._replay("t.py::test_x", "m#1") == (200, reply)


def test_a_replayed_answer_takes_only_clocks_and_new_ids_from_the_mirror() -> None:
    from .parity_harness import _fresh

    golden = {"updated": 1796156112.1, "name": "Kept", "rows": [{"id": "custom:aaaaaaaaaaaa", "name": "A"},
                                                                {"id": "custom:bbbbbbbbbbbb", "name": "B"}]}
    live = {"updated": 1796157615.5, "name": "Other", "rows": [{"id": "custom:dddddddddddd", "name": "B"},
                                                               {"id": "custom:cccccccccccc", "name": "A"}]}
    assert _fresh(golden, live) == {"updated": 1796157615.5, "name": "Kept", "rows": [
        {"id": "custom:cccccccccccc", "name": "A"}, {"id": "custom:dddddddddddd", "name": "B"}]}
    assert _fresh({"n": 3, "flag": True}, {"n": 4, "flag": False}) == {"n": 3, "flag": True}
    # a slugged URL whose new hash starts with 10+ digits (Mac x64 CI)
    url = "http://127.0.0.1:4320/project-thumb/One_"
    assert _fresh(url + "6e9b65efea51c768", url + "1605302659861a37") == url + "1605302659861a37"


def test_rust_backend_starts_and_reports_health(rust) -> None:
    status, body = rust.request("/__rs/health")
    assert status == 200 and body["ok"] is True and body["pid"] == rust.proc.pid


def test_an_unknown_method_gets_the_same_answer_from_both(same) -> None:
    assert same("no_such_method") == (404, {"ok": False, "error": "method not allowed"})


def test_a_different_answer_fails_and_shows_both(python) -> None:
    class Wrong:
        name = "rust"

        def call(self, method, *args):
            return 200, {"ok": True, "result": ["chat:1"]}

    with pytest.raises(AssertionError, match=r"has_any_api_key\(\): rust .* != python "):
        check_same(python, Wrong(), "has_any_api_key")


def test_ignored_result_keys_do_not_count() -> None:
    class Fixed:
        def __init__(self, at):
            self.at = at

        def call(self, method, *args):
            return 200, {"ok": True, "result": {"name": "a", "at": self.at}}

    assert check_same(Fixed(1), Fixed(2), "m", ignore=("at",)) == (200, {"ok": True, "result": {"name": "a"}})
    with pytest.raises(AssertionError):
        check_same(Fixed(1), Fixed(2), "m")


def test_a_pinned_exe_that_is_missing_means_no_rust_backend(monkeypatch, tmp_path) -> None:
    monkeypatch.setenv("DUCKY_BACKEND_EXE", str(tmp_path / "nope"))
    assert backend_exe() is None
