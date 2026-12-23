"""App services (``native_launcher/crates/backend/src/app_services``) against the Python
modules they replace: ``frontend/uefn_project_beta.py`` and ``frontend/feedback_submit.py``."""

from __future__ import annotations

import json
import re
from typing import Any

import pytest

from .parity_harness import check_same, wait_for_boot_record

_SUBMIT = "/api/v1/plugins/custom-forms/collect/submit"


def _probe(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/app_services/{what}", body)
    assert status == 200, (what, reply)
    return reply


_ISLANDS = {
    "both": {"dataSets": {"experimental": {"pythonExperimental": {"bEnablePythonForProject": True},
                                           "toolsets": {"bEnableToolsetsForProject": True},
                                           "sceneGraph": {"bIsSceneGraphSystemAllowed": True}}}},
    "toolsets_only": {"dataSets": {"experimental": {"toolsets": {"bEnableToolsetsForProject": True}}}},
    "python_only": {"dataSets": {"experimental": {"pythonExperimental": {"bEnablePythonForProject": True}}}},
    "truthy_is_not_true": {"dataSets": {"experimental": {"pythonExperimental": {"bEnablePythonForProject": 1}}}},
    "bad_shapes": {"dataSets": {"experimental": []}},
    "a_list": [1, 2],
}


@pytest.mark.parametrize("name", sorted(_ISLANDS))
def test_beta_access_reads_the_same(rust_store, tmp_path, name):
    from frontend.uefn_project_beta import read_uefn_beta_access

    root = tmp_path / name
    root.mkdir()
    (root / "Island.uefnproject").write_text(json.dumps(_ISLANDS[name]), encoding="utf-8")
    assert _probe(rust_store, "uefn_beta", root=str(root)) == read_uefn_beta_access(str(root))


def test_beta_access_without_a_project_file_or_with_a_broken_one(rust_store, tmp_path):
    from frontend.uefn_project_beta import read_uefn_beta_access

    broken = tmp_path / "broken"
    broken.mkdir()
    (broken / "B.uefnproject").write_text("{not json", encoding="utf-8")
    (tmp_path / "empty").mkdir()
    for root in ("", "   ", str(tmp_path / "empty"), str(tmp_path / "missing"), str(broken), str(broken) + "/"):
        assert _probe(rust_store, "uefn_beta", root=root) == read_uefn_beta_access(root), root


def test_feedback_payload_is_the_same(rust_store):
    from frontend.feedback_submit import build_payload
    from frontend.support_dump import _redact

    long_log = "é" * 4001 + " tail"  # cut inside a two-byte character
    cases = [
        {"message": "  hi  ", "email": "", "error_log": "", "app_log": "", "app_version": "1.2.3", "platform": "windows-x64"},
        {"message": "x", "email": " a@b.c ", "error_log": "Bearer abc.def sk-12345678abcd api_key=zzz", "app_log": long_log,
         "app_version": " 9 ", "platform": ""},
        {"message": "y", "email": "", "error_log": "", "app_log": "   ", "app_version": "", "platform": ""},
    ]
    for case in cases:
        assert _probe(rust_store, "feedback_payload", **case) == build_payload(**case), case
    keys = ("AIzaSyA1b2C3d4E5f6G7h8I9j0KlmnOPQrs", "ghp_" + "a1B2" * 9, "github_pat_" + "x1_" * 10, "xoxb-1234567890-abcdef")
    for text in ("Bearer token123 and SK-abcdefghij", "api-key: hunter2", "C:/Users/someone/x.txt", *(f"key {k} end" for k in keys)):
        assert _probe(rust_store, "redact", text=text) == _redact(text)
    for key in keys:
        assert key not in _redact(f"key {key} end"), key


def _sent(fake) -> list:
    """What each backend sent, with the PC's memory and the start's seconds masked: each
    measures its own."""
    steady = lambda text: re.sub(r"\d+(?:\.\d+)?(?= [GM]B|s\b)", "#", text)  # noqa: E731
    bodies = [c["body"] for c in fake.calls if c["path"] == _SUBMIT]
    return [{**body, "error_log": steady(body["error_log"])} for body in bodies]


@pytest.mark.parametrize("answer", [
    (200, b"{}"), (200, b""), (200, b"<html>"), (403, b"{}"), (429, b"{}"),
    (400, b'{"error": "Message too long"}'), (422, b'{"message": "no"}'), (400, b"nope"), (502, b"{}"),
])
def test_submit_feedback_answers_and_sends_the_same(fake, login, rust_store, python, monkeypatch, answer):
    from frontend import feedback_submit

    login({"base_url": fake.url + "/", "device_key": "device-token-1", "email": "ducky@example.com"})
    monkeypatch.setattr(feedback_submit, "COLLECT_URL", fake.url + _SUBMIT)
    fake.says(answer[1], status=answer[0], path=_SUBMIT)
    payload = {"message": " Something broke ", "email": "me@example.com", "include_errors": False, "include_log": False}
    wait_for_boot_record()  # its start-up stages go with the feedback
    fake.calls.clear()
    theirs = check_same(python, rust_store, "submit_feedback", payload)
    bodies = _sent(fake)
    assert len(bodies) == 2 and bodies[0] == bodies[1]
    assert theirs[1]["result"]["ok"] is (answer[0] == 200 and answer[1] != b"<html>")


def test_submit_feedback_with_the_logs_sends_the_same(fake, login, rust_store, python, monkeypatch):
    from frontend import error_log, feedback_submit

    login({"base_url": fake.url + "/", "device_key": "device-token-1", "email": "ducky@example.com"})
    monkeypatch.setattr(feedback_submit, "COLLECT_URL", fake.url + _SUBMIT)
    error_log.record_error("tool", "it failed with Bearer secret-token")
    error_log.record_activity("panel", "opened settings")
    wait_for_boot_record()  # its start-up stages go with the feedback
    fake.calls.clear()
    check_same(python, rust_store, "submit_feedback", {"message": "logs", "include_errors": True, "include_log": True})
    first, second = _sent(fake)
    assert first == second and "Platform: " in first["error_log"] and "opened settings" in first["app_log"]


def test_an_empty_message_is_refused_the_same(rust_store, python):
    for payload in ({"message": "   "}, {}, None):
        check_same(python, rust_store, "submit_feedback", payload)
