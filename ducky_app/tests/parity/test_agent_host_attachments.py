"""``agent_host/attachments.rs`` parses a message's attachments, merges file text and sizes the
file budget as ``backend/agent/attachments.py`` does."""

from __future__ import annotations

import pytest

from backend.agent import attachments as py

_RAW = [
    {"kind": "IMAGE", "name": " shot.png ", "data_base64": "data:image/jpeg;base64,aGVsbG8=", "mime": "text/plain"},
    {"kind": "image", "data_base64": "not base64!"},
    {"kind": "image", "data_base64": ""},
    {"kind": "file", "name": "notes.md", "mime": "text/markdown", "text": "# hi"},
    {"kind": "file", "text": None},
    {"kind": "sound", "name": "x"},
    "not a dict",
]


def _dict(att) -> dict:
    row = {"kind": att.kind, "name": att.name, "mime": att.mime}
    row.update({"data_base64": att.data_base64} if att.kind == "image" else {"text": att.text})
    return row


def _rs(rust_store, body: dict) -> dict:
    status, out = rust_store.request("/__rs/agent_host/attachments", body)
    assert status == 200, out
    return out


def test_parse_matches_python(rust_store):
    want = [_dict(a) for a in py.parse_attachment_dicts(_RAW, current=True, enforce_image_cap=False)]
    assert _rs(rust_store, {"op": "parse", "raw": _RAW, "current": True, "max_images": 99}) == {"answer": want}


def test_image_cap_and_protected_files_refuse(rust_store):
    two = [{"kind": "image", "data_base64": "aGk="}] * 2
    with pytest.raises(ValueError) as caught:
        py.parse_attachment_dicts(two, current=True, provider="", model="")
    from backend.agent.video.limits import media_limits_for

    cap = media_limits_for("", "").max_images_per_message
    if cap >= 2:
        pytest.skip("default image cap allows two")
    assert _rs(rust_store, {"op": "parse", "raw": two, "current": True, "max_images": cap}) == {"error": str(caught.value)}


def test_protected_attachment(rust_store):
    raw = [{"kind": "file", "name": "secret.env", "text": "k"}]
    assert _rs(rust_store, {"op": "parse", "raw": raw, "current": True, "rules": ["*.env"]}) == {"error": "AI_FILE_IGNORED: this attachment is protected."}
    assert _rs(rust_store, {"op": "parse", "raw": raw, "current": False, "rules": ["*.env"]}) == {"answer": []}


def test_merge_matches_python(rust_store):
    atts = py.parse_attachment_dicts(_RAW)
    want = py.merge_file_text_into_content("  ask \n", atts)
    assert _rs(rust_store, {"op": "merge", "text": "  ask \n", "attachments": [_dict(a) for a in atts]}) == {"answer": want}


@pytest.mark.parametrize("ctx,in_parts", [(0, True), (200_000, True), (32_000, True), (128_000, False), (0, False)])
def test_budget_and_fits_match_python(rust_store, monkeypatch, ctx, in_parts):
    import frontend.ui_web.context_tokens as tokens

    monkeypatch.setattr(tokens, "context_limit_for_model", lambda *_a, **_k: ctx)
    monkeypatch.setattr(tokens, "count_tokens", lambda text, *_a, **_k: len(text))
    monkeypatch.setattr(py, "reads_files_in_parts", lambda *_a, **_k: in_parts)
    want = py.file_text_budget("openai", "m")
    assert _rs(rust_store, {"op": "budget", "context_tokens": ctx, "in_parts": in_parts}) == {"answer": want}

    files = [py.MessageAttachment(kind="file", name="big.txt", mime="", text="x" * 100_000)]
    try:
        py.check_file_text_fits(files, provider="openai", model="m")
        want_fit = {"answer": None}
    except ValueError as exc:
        want_fit = {"error": str(exc)}
    body = {"op": "fits", "attachments": [_dict(a) for a in files], "total_tokens": 100_000, "model": "m", "context_tokens": ctx, "in_parts": in_parts}
    assert _rs(rust_store, body) == want_fit
