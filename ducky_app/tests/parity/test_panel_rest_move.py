"""Settings > Move to Linux in Rust (``panel_rest/move_pc.rs``): its scrypt, the archive it
writes and the archive it reads match ``backend/store/migrate_export.py``. Everything
stays in the test's own temp folder."""

from __future__ import annotations

import base64
import hashlib
from typing import Any

import pytest


def _move(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/move_pc/{what}", body)
    assert status == 200, (what, reply)
    return reply


def _python(action: str, path: str, passphrase: str) -> dict:
    from backend.store import migrate_export

    try:
        if action == "export":
            return {"ok": True, **migrate_export.export_archive(path, passphrase)}
        return {"ok": True, **migrate_export.import_archive(path, passphrase)}
    except Exception as exc:  # noqa: BLE001 - the method's own catch-all
        return {"ok": False, "error": str(exc)}


@pytest.mark.parametrize("n,r,p", [(2, 1, 1), (16, 1, 1), (1024, 8, 2), (1024, 8, 16)])
def test_scrypt_matches_hashlib(rust_store, n, r, p):
    salt = b"NaCl-salt-16byte"
    theirs = _move(rust_store, "scrypt", **{"pass": "pässword", "salt": base64.b64encode(salt).decode(), "n": n, "r": r, "p": p})
    ours = hashlib.scrypt("pässword".encode(), salt=salt, n=n, r=r, p=p, maxmem=256 * 1024 * 1024, dklen=32)
    assert theirs == {"ok": True, "result": base64.b64encode(ours).decode()}


def test_scrypt_refuses_bad_parameters(rust_store):
    for n, r in ((3, 1), (1, 1), (1 << 20, 8)):
        assert _move(rust_store, "scrypt", **{"pass": "x", "salt": "", "n": n, "r": r, "p": 1})["ok"] is False


def test_each_side_opens_the_others_archive(rust_store, tmp_path):
    from backend.agent import secrets
    from backend.store import migrate_export

    secrets.set_key("openai_api_key", "sk-move-test")
    (tmp_path / "py").mkdir()
    (tmp_path / "rs").mkdir()
    ours = _python("export", str(tmp_path / "py"), "correct horse")
    theirs = _move(rust_store, "move", action="export", path=str(tmp_path / "rs"), passphrase="correct horse")
    assert theirs["ok"] is True and theirs["counts"] == ours["counts"], (theirs, ours)
    assert theirs["path"].startswith(str(tmp_path / "rs")) and theirs["path"].endswith(".zip")

    manifest, data = migrate_export.open_archive(theirs["path"], "correct horse")
    _, mine = migrate_export.open_archive(ours["path"], "correct horse")
    assert manifest["format"] == 1 and manifest["kdf"]["name"] == "scrypt" and manifest["cipher"]["name"] == "AES-256-GCM"
    assert data["keys"] == mine["keys"] and data["keys"]["openai_api_key"] == "sk-move-test"
    for part in ("settings", "plans", "folders", "chats"):
        assert data[part] == mine[part], part

    # Back into the same store: nothing is overwritten, both say so the same way.
    for path in (ours["path"], theirs["path"]):
        assert _move(rust_store, "move", action="import", path=path, passphrase="correct horse") == _python("import", path, "correct horse")


def test_refusals_read_the_same(rust_store, tmp_path):
    (tmp_path / "out").mkdir()
    good = _python("export", str(tmp_path / "out"), "long enough")["path"]
    (tmp_path / "junk.zip").write_bytes(b"not a zip")
    cases = [
        ("export", str(tmp_path / "out"), "short"),
        ("import", good, "the wrong one"),
        ("import", str(tmp_path / "junk.zip"), "long enough"),
        ("import", str(tmp_path / "missing.zip"), "long enough"),
    ]
    for action, path, passphrase in cases:
        theirs = _move(rust_store, "move", action=action, path=path, passphrase=passphrase)
        ours = _python(action, path, passphrase)
        assert theirs["ok"] is False and theirs == ours, (action, path)
    assert _move(rust_store, "move", action="wipe", path="", passphrase="") == {"ok": False, "error": "unknown action: wipe"}
