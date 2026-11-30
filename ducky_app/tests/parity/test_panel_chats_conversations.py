"""``panel_chats/conversations.rs`` against ``panel_chats/conversations.py``: a new chat,
a ducky's config, skills and style, the ducky catalog with upload and delete, and the
custom Verse templates answer and store alike. Temp app data only (the ``rust_store``
fixture); skips until the backend serves these methods."""

from __future__ import annotations

import base64
import json
import re
from pathlib import Path

from backend.store.repos import chats

from .test_panel_chats_send import _flush, _seed, _skip_unless

_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
_TEMPLATE_ID = re.compile(r"custom:[0-9a-f]{12}\b")
_BASE = re.compile(r"http://127\.0\.0\.1:\d+/")
_PNG = base64.b64encode(b"\x89PNG\r\n\x1a\n" + b"0" * 8).decode()
_BUNDLED = json.loads((Path(__file__).resolve().parents[2] / "frontend" / "bundled_duckies.json").read_text(encoding="utf-8"))
_FIELDS = ("title", "folder_id", "ducky_style", "ducky_name", "profile_id", "ducky_personality", "tts_voice", "tts_speed",
           "thinking_effort", "disabled_packs", "enabled_subskills", "model", "provider", "coding_agent", "file_path")


def _scrub(value):
    """Ids and the page's port differ between the two runs."""
    text = json.dumps(value, sort_keys=True, ensure_ascii=False)
    for pattern, to in ((_UUID, "ID"), (_TEMPLATE_ID, "custom:TID"), (_BASE, "BASE/")):
        text = pattern.sub(to, text)
    return json.loads(text)


def _stored(cid: str) -> dict:
    _flush(cid)
    doc = chats.conv_get(cid, with_messages=False) or {}
    return {name: doc.get(name) for name in _FIELDS}


def test_a_new_chat_is_made_alike(rust_store, python) -> None:
    _skip_unless(rust_store, "get_custom_verse_template", "custom:000000000000")
    made = [
        (None, None, None),
        ("", "artist", "C:\\x\\y.verse", {"title": "  Hello there  ", "ducky_style": "", "tts_speed": 1.5, "thinking_effort": " HIGH ",
                                          "ducky_personality": " kind ", "disabled_packs": ["verse", "nope"], "enabled_subskills": {"uefn": ["core"]}}),
        ("f1", "custom:nope", "", {"coding_agent": "ducky", "favorite_models": [], "title": "x" * 130}),
    ]

    python.call("get_conversation_skills", "")  # the shipped packs, seeded before both runs

    def run(call) -> list:
        out = []
        for args in made:
            status, body = call("create_conversation", *args)
            cid = (body.get("result") or {}).get("id", "") if isinstance(body, dict) else ""
            out.append((status, body, _stored(cid) if cid else None))
        return _scrub(out)

    theirs, ours = run(python.call), run(rust_store.call)
    assert ours == theirs
    assert theirs[0][1]["result"]["title"] == "New ducky" and theirs[2][1]["result"]["title"] == "x" * 120


def test_a_duckys_config_skills_and_style_store_alike(rust_store, python) -> None:
    _skip_unless(rust_store, "apply_ducky_config", "nope", {})
    style = _BUNDLED["duckies"][-1]["id"]
    steps = [
        ("apply_ducky_config", "cfg", {"ducky_style": style.upper(), "ducky_name": " Quackers ", "ducky_personality": " calm ",
                                       "tts_voice": " v ", "tts_speed": 1.25, "thinking_effort": "High", "title": "  Renamed  "}),
        ("apply_ducky_config", "cfg", {"ducky_style": "custom:gone"}),
        ("apply_ducky_config", "cfg", {"disabled_packs": ["verse", "nope", "verse"], "enabled_subskills": {" uefn ": ["core", "core", ""]}}),
        ("apply_ducky_config", "cfg", {"title": "   ", "thinking_effort": "none"}),
        ("apply_ducky_config", "cfg", "not a dict"),
        ("apply_ducky_config", "nope", {}),
        ("set_conversation_skill_selection", "cfg", ["uefn"], {"uefn": ["core"]}),
        ("set_conversation_skills", "cfg", ["x"]),
        ("set_conversation_ducky_style", "cfg", style, " new self "),
        ("set_conversation_ducky_style", "cfg", "nope"),
        ("get_conversation_skills", "cfg"),
        ("get_conversation_skills", "nope"),
        ("set_default_skill_selection", ["uefn"], {}),
        ("set_default_enabled_skills", ["uefn"]),
    ]

    python.call("get_conversation_skills", "")  # the shipped packs, seeded before both runs

    def run(call) -> list:
        _seed("cfg")
        return _scrub([(method, call(method, *args), _stored("cfg")) for method, *args in steps])

    theirs, ours = run(python.call), run(rust_store.call)
    assert ours == theirs
    assert theirs[0][2]["ducky_name"] == "Quackers" and theirs[0][2]["thinking_effort"] == "high"


def test_the_ducky_catalog_uploads_and_deletes_alike(rust_store, python) -> None:
    _skip_unless(rust_store, "list_ducky_catalog")
    builtin = _BUNDLED["duckies"][0]["id"]
    uploads = [("my-duck.png", _PNG), ("C:\\pics\\Cool_Duck.jpg", "data:image/png;base64," + _PNG), ("bad name!.png", _PNG),
               (f"{builtin}.png", _PNG), ("x.png", "%%%"), ("y.png", base64.b64encode(b"GIF89a-not-png").decode())]

    def run(call) -> list:
        out = [call("upload_custom_ducky", name, data) for name, data in uploads]
        out.append(call("list_ducky_catalog"))
        out.extend(call("delete_custom_ducky", sid) for sid in ("custom:my-duck", "custom:cool_duck", "custom:my-duck", builtin, "custom:../x"))
        out.append(call("list_ducky_catalog"))
        return _scrub(out)

    theirs, ours = run(python.call), run(rust_store.call)
    assert ours == theirs
    assert theirs[0][1]["result"]["id"] == "custom:my-duck" and theirs[1][1]["result"]["file"] == "cool_duck.png"


def test_custom_verse_templates_answer_alike(rust_store, python) -> None:
    _skip_unless(rust_store, "list_custom_verse_templates")
    pack = json.dumps([{"path": "a.verse", "content": "a"}, {"path": "b.verse", "content": "b"}])

    def run(call) -> list:
        made = call("save_custom_verse_template", "Spinner", "🌀", "spin := 1")
        tid = made[1]["result"]["id"]
        out = [
            made,
            call("save_custom_verse_template", "Pack One", "📦", "", "", "", pack),
            call("save_custom_verse_template", "No icon", "", "c"),
            call("save_custom_verse_template", "", "x", "c"),
            call("save_custom_verse_template", "Edit", "x", "new", tid),
            call("list_custom_verse_templates"),
            call("get_custom_verse_template", tid),
            call("delete_custom_verse_template", tid),
            call("delete_custom_verse_template", tid),
            call("get_custom_verse_template", tid),
            call("delete_custom_verse_template", "store:x"),
        ]
        for row in call("list_custom_verse_templates")[1]["result"]:
            call("delete_custom_verse_template", row["id"])
        return _scrub(out)

    theirs, ours = run(python.call), run(rust_store.call)
    assert ours == theirs
    assert theirs[1][1]["result"]["folder"] == "PackOne"
    assert theirs[2][1] == {"ok": False, "error": "Template icon is required"}
    assert theirs[9][1]["result"] is None
