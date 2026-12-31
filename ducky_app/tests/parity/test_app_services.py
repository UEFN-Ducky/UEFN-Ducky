"""App services (``native_launcher/crates/backend/src/app_services``) against the Python
modules they replace: ``frontend/uefn_project_beta.py``, and what the feedback form sent."""

from __future__ import annotations

import json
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


def test_feedback_payload(rust_store):
    long_log = "é" * 4001 + " tail"  # cut inside a two-byte character
    form = {"formId": "uefn-ducky-feedback", "source": "desktop", "_hp": ""}
    cases = [
        ({"message": "  hi  ", "email": "", "error_log": "", "app_log": "", "app_version": "1.2.3", "platform": "windows-x64"},
         {**form, "message": "hi", "app_version": "1.2.3", "error_log": "Platform: windows-x64"}),
        ({"message": "x", "email": " a@b.c ", "error_log": "Bearer abc.def sk-12345678abcd api_key=zzz", "app_log": long_log,
          "app_version": " 9 ", "platform": ""},
         {**form, "message": "x", "app_version": "9", "email": "a@b.c", "error_log": "[redacted] [redacted] [redacted]", "app_log": "é" * 4000}),
        ({"message": "y", "email": "", "error_log": "", "app_log": "   ", "app_version": "", "platform": ""},
         {**form, "message": "y", "app_version": ""}),
    ]
    for case, sent in cases:
        assert _probe(rust_store, "feedback_payload", **case) == sent, case
    for text, said in (("Bearer token123 and SK-abcdefghij", "[redacted] and [redacted]"), ("api-key: hunter2", "[redacted]"),
                       ("C:/Users/someone/x.txt", "C:/Users/<user>/x.txt")):
        assert _probe(rust_store, "redact", text=text) == said
    for key in ("AIzaSyA1b2C3d4E5f6G7h8I9j0KlmnOPQrs", "ghp_" + "a1B2" * 9, "github_pat_" + "x1_" * 10, "xoxb-1234567890-abcdef"):
        assert _probe(rust_store, "redact", text=f"key {key} end") == "key [redacted] end"


_UNREACHED = "Could not send feedback — check your connection."


@pytest.mark.parametrize(("status", "body", "error"), [
    (200, b"{}", ""), (200, b"", ""), (200, b"<html>", _UNREACHED), (502, b"{}", _UNREACHED),
    (403, b"{}", "Could not reach the feedback form (blocked)."), (429, b"{}", "Too many submissions — try again in a minute."),
    (400, b'{"error": "Message too long"}', "Message too long"), (422, b'{"message": "no"}', "no"),
    (400, b"nope", "The form rejected that message."),
])
def test_submit_feedback_says_what_the_form_answered(fake, login, rust_store, status, body, error):
    login({"base_url": fake.url + "/", "device_key": "device-token-1", "email": "ducky@example.com"})
    fake.says(body, status=status, path=_SUBMIT)
    payload = {"message": " Something broke ", "email": "me@example.com", "include_errors": False, "include_log": False}
    wait_for_boot_record()  # its start-up stages go with the feedback
    fake.calls.clear()
    said = rust_store.call("submit_feedback", payload)[1]["result"]
    sent = [c["body"] for c in fake.calls if c["path"] == _SUBMIT]
    assert sent and all((b["message"], b["email"]) == ("Something broke", "me@example.com") for b in sent)
    assert said == ({"ok": False, "error": error} if error else {"ok": True})


def test_submit_feedback_sends_the_logs_redacted(fake, login, rust_store):
    from frontend import error_log

    login({"base_url": fake.url + "/", "device_key": "device-token-1", "email": "ducky@example.com"})
    error_log.record_error("tool", "it failed with Bearer secret-token")
    error_log.record_activity("panel", "opened settings")
    wait_for_boot_record()  # its start-up stages go with the feedback
    fake.calls.clear()
    rust_store.call("submit_feedback", {"message": "logs", "include_errors": True, "include_log": True})
    (sent,) = [c["body"] for c in fake.calls if c["path"] == _SUBMIT]
    assert "Platform: " in sent["error_log"] and "opened settings" in sent["app_log"]
    assert "secret-token" not in repr(sent)


def test_an_empty_message_is_refused_the_same(rust_store, python):
    for payload in ({"message": "   "}, {}, None):
        check_same(python, rust_store, "submit_feedback", payload)
