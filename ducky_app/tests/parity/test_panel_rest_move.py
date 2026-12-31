"""Settings > Move to Linux (``panel_rest/move_pc.rs``): its scrypt, the archive it writes and
the archives it reads. The archive format is written out here (``_seal``, ``_open``), so an
archive an older Ducky made keeps opening. Everything stays in the test's own temp folder."""

from __future__ import annotations

import base64
import hashlib
import json
import zipfile
import zlib
from pathlib import Path
from typing import Any

import pytest
from cryptography.hazmat.primitives.ciphers.aead import AESGCM

PASS = "correct horse"


def _move(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/move_pc/{what}", body)
    assert status == 200, (what, reply)
    return reply


def _key(passphrase: str, kdf: dict[str, Any]) -> bytes:
    return hashlib.scrypt(passphrase.encode(), salt=base64.b64decode(kdf["salt"]), n=kdf["n"], r=kdf["r"], p=kdf["p"],
                          maxmem=256 * 1024 * 1024, dklen=32)


def _seal(path: Path, data: dict[str, Any], passphrase: str = PASS, **manifest: Any) -> str:
    """An archive as Ducky writes them since format 1."""
    kdf = {"name": "scrypt", "n": 2**15, "r": 8, "p": 1, "salt": base64.b64encode(b"s" * 16).decode()}
    cipher = {"name": "AES-256-GCM", "nonce": base64.b64encode(b"n" * 12).decode()}
    head = json.dumps({"format": 1, "app_version": "1.2.500", "os": "windows", "created": 1.0, "kdf": kdf,
                       "cipher": cipher, "counts": {}, **manifest}, indent=1).encode()
    body = zlib.compress(json.dumps(data, ensure_ascii=False).encode(), 6)
    with zipfile.ZipFile(path, "w", zipfile.ZIP_STORED) as zf:
        zf.writestr("manifest.json", head)
        zf.writestr("payload.bin", AESGCM(_key(passphrase, kdf)).encrypt(b"n" * 12, body, head))
    return str(path)


def _open(path: str, passphrase: str = PASS) -> tuple[dict[str, Any], dict[str, Any]]:
    with zipfile.ZipFile(path) as zf:
        head, sealed = zf.read("manifest.json"), zf.read("payload.bin")
    manifest = json.loads(head)
    nonce = base64.b64decode(manifest["cipher"]["nonce"])
    return manifest, json.loads(zlib.decompress(AESGCM(_key(passphrase, manifest["kdf"])).decrypt(nonce, sealed, head)))


@pytest.mark.parametrize("n,r,p", [(2, 1, 1), (16, 1, 1), (1024, 8, 2), (1024, 8, 16)])
def test_scrypt_matches_hashlib(rust_store, n, r, p):
    salt = b"NaCl-salt-16byte"
    theirs = _move(rust_store, "scrypt", **{"pass": "pässword", "salt": base64.b64encode(salt).decode(), "n": n, "r": r, "p": p})
    ours = hashlib.scrypt("pässword".encode(), salt=salt, n=n, r=r, p=p, maxmem=256 * 1024 * 1024, dklen=32)
    assert theirs == {"ok": True, "result": base64.b64encode(ours).decode()}


def test_scrypt_refuses_bad_parameters(rust_store):
    for n, r in ((3, 1), (1, 1), (1 << 20, 8)):
        assert _move(rust_store, "scrypt", **{"pass": "x", "salt": "", "n": n, "r": r, "p": 1})["ok"] is False


def test_an_export_holds_this_pcs_things_sealed(rust_store, tmp_path):
    from backend.agent import secrets
    from backend.store.repos import chats

    secrets.save_keys({"openai_api_key": "sk-move-test", "remote_pc_key": "stays-here"})
    chats.conv_save("p1", {"id": "c1", "title": "Goblin arena", "created": 1.0, "updated": 2.0},
                    messages=[{"role": "user", "text": "hello goblins", "ts": 1.0}])
    out = _move(rust_store, "move", action="export", path=str(tmp_path), passphrase=PASS)
    assert out["ok"] is True and out["counts"]["chats"] == 1 and out["counts"]["keys"] == 1, out
    path = Path(out["path"])
    assert path.parent == tmp_path and path.name.startswith("ducky-move-") and path.suffix == ".zip"
    raw = path.read_bytes()
    assert b"sk-move-test" not in raw and b"Goblin" not in raw

    manifest, data = _open(out["path"])
    assert manifest["format"] == 1 and manifest["app_version"] and manifest["counts"] == out["counts"]
    assert manifest["kdf"]["name"] == "scrypt" and manifest["cipher"]["name"] == "AES-256-GCM"
    assert data["keys"] == {"openai_api_key": "sk-move-test"}  # this PC's Remote identity stays here
    assert data["chats"][0]["project_id"] == "p1" and data["chats"][0]["doc"]["title"] == "Goblin arena"
    assert data["chats"][0]["doc"]["messages"][0]["text"] == "hello goblins"


def test_an_archive_from_another_pc_comes_in_and_overwrites_nothing(rust_store, tmp_path):
    from backend.agent import secrets
    from backend.automations import bundles
    from backend.automations import store as wf_store
    from backend.store.repos import chats, plans, settings

    secrets.save_keys({"anthropic": "sk-mine"})
    chats.conv_save("p1", {"id": "mine", "title": "Mine", "created": 5.0, "updated": 5.0}, messages=[])
    wf_store.save_workflow({"id": "w1", "name": "Nightly", "graph": {"nodes": [], "edges": []}})
    had = len(wf_store.all_workflows())
    path = _seal(tmp_path / "old.zip", {
        "chats": [
            {"project_id": "p1", "doc": {"id": "c1", "title": "Goblin arena", "created": 1.0, "updated": 2.0, "pinned": True,
                                         "folder_id": "f1", "messages": [{"role": "user", "text": "hello goblins", "ts": 1.0}]}},
            {"project_id": "p1", "doc": {"id": "mine", "title": "Theirs", "created": 1.0, "updated": 1.0, "messages": []}},
        ],
        "folders": [{"project_id": "p1", "folders": [{"id": "f1", "name": "Work"}]}],
        "settings": {"theme": "dark"},
        "plans": [{"project_id": "_no_project", "key": "c1", "kind": "project", "doc": {"id": "p1", "title": "Arena plan", "status": "open"}}],
        "workflows": bundles.export_folder("", ""),
        "keys": {"anthropic": "sk-theirs", "openai_api_key": "sk-new", "remote_pc_key": "never"},
    })
    out = _move(rust_store, "move", action="import", path=path, passphrase=PASS)
    assert out["ok"] is True, out
    assert out["imported"] == {"chats": 1, "settings": 1, "plans": 1, "workflows": 1, "keys": 1}
    assert out["skipped"] == {"chats": 1, "plans": 0, "keys": 1} and out["skipped_chats"] == ["mine"]
    assert out["source_os"] == "windows" and out["summary"] == "1 chats, 1 keys imported, 2 skipped"

    doc = chats.conv_get("c1")
    assert doc["title"] == "Goblin arena" and doc["pinned"] is True and doc["messages"][0]["text"] == "hello goblins"
    assert chats.conv_get("mine")["title"] == "Mine"
    assert [f["name"] for f in chats.folders_get("p1") if f["id"] == "f1"] == ["Work"]
    assert settings.load_fields()["theme"] == "dark"
    assert plans.plan_get("_no_project", "c1")["title"] == "Arena plan"
    assert len(wf_store.all_workflows()) == had + 1
    secrets.clear_memory_cache()
    assert secrets.load_keys(use_cache=False) == {"anthropic": "sk-mine", "openai_api_key": "sk-new"}

    again = _move(rust_store, "move", action="import", path=path, passphrase=PASS)
    assert again["skipped"] == {"chats": 2, "plans": 1, "keys": 2} and again["imported"]["chats"] == 0


def test_refusals_say_why(rust_store, tmp_path):
    good = _seal(tmp_path / "good.zip", {"chats": []})
    newer = _seal(tmp_path / "newer.zip", {}, format=2)
    edited = _seal(tmp_path / "edited.zip", {"chats": []})
    with zipfile.ZipFile(edited) as zf:
        head, body = zf.read("manifest.json"), zf.read("payload.bin")
    with zipfile.ZipFile(edited, "w") as zf:
        zf.writestr("manifest.json", head.replace(b"windows", b"elsewhere"))
        zf.writestr("payload.bin", body)
    (tmp_path / "junk.zip").write_bytes(b"not a zip")
    wrong, foreign = "Wrong passphrase, or the archive was changed.", "This file isn't a Ducky move archive."
    for action, path, passphrase, why in (
        ("export", str(tmp_path), "short", "Use a passphrase of at least 8 characters."),
        ("import", good, "the wrong one", wrong),
        ("import", edited, PASS, wrong),
        ("import", newer, PASS, "This archive is format 2; update Ducky to import it."),
        ("import", str(tmp_path / "junk.zip"), PASS, foreign),
        ("import", str(tmp_path / "missing.zip"), PASS, foreign),
        ("wipe", "", "", "unknown action: wipe"),
    ):
        assert _move(rust_store, "move", action=action, path=path, passphrase=passphrase) == {"ok": False, "error": why}
