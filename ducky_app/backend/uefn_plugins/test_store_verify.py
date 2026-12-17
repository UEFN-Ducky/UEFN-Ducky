"""The download tamper check: a check that errors refuses the install, never skips it."""

from __future__ import annotations

import hashlib
import io
import json
import zipfile

import pytest

from backend.store import db
from backend.uefn_plugins import signing, store


def _zip(pid: str, **extra) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr("plugin.json", json.dumps({"id": pid, "kind": "plugin", "version": "1.0.0", "label": pid, **extra}))
        zf.writestr("backend/__init__.py", "def register(api):\n    pass\n")
    return buf.getvalue()


@pytest.fixture
def signed_store(tmp_path, monkeypatch: pytest.MonkeyPatch):
    for var in ("LOCALAPPDATA", "USERPROFILE", "HOME"):
        monkeypatch.setenv(var, str(tmp_path))
    monkeypatch.setattr(store, "appdata_dir", lambda: tmp_path / "app")
    monkeypatch.setattr(signing, "STORE_SIGNING_PUBKEY", "test-key")  # signing is live
    monkeypatch.setattr(signing, "verify_signature", lambda record, sig, *_a: sig == "good")
    db.reset_for_tests()
    yield
    db.reset_for_tests()


def _record(data: bytes, signature: str) -> dict:
    return {"slug": "verifydemo", "sha256": hashlib.sha256(data).hexdigest(), "signature": signature}


def test_an_error_in_the_check_refuses_the_install(signed_store) -> None:
    out = store.import_plugin_from_bytes(_zip("verifydemo"), source="store", signed_record="yes")  # type: ignore[arg-type]
    assert out == {"ok": False, "error": "Could not verify this download. Try again."}
    assert not store.plugin_dir("verifydemo").exists()


def test_a_good_signature_installs(signed_store) -> None:
    data = _zip("verifydemo")
    out = store.import_plugin_from_bytes(data, source="store", signed_record=_record(data, "good"))
    assert out.get("ok"), out
    assert (store.plugin_dir("verifydemo") / "plugin.json").is_file()


def test_a_bad_signature_is_refused_as_before(signed_store) -> None:
    data = _zip("verifydemo")
    out = store.import_plugin_from_bytes(data, source="store", signed_record=_record(data, "forged"))
    assert out == {"ok": False, "error": "This download's signature is invalid — refusing to install."}
    assert not store.plugin_dir("verifydemo").exists()


def test_a_crash_mid_write_keeps_the_old_json(tmp_path, monkeypatch) -> None:
    from frontend import atomic_json

    path = tmp_path / "d" / "plugin.json"
    store._write_json(path, {"id": "old"})
    assert path.read_bytes() == (json.dumps({"id": "old"}, indent=2) + "\n").encode()

    def boom(src, dst):
        raise OSError("killed mid-write")

    monkeypatch.setattr(atomic_json.os, "replace", boom)
    monkeypatch.setattr(atomic_json.time, "sleep", lambda _s: None)
    with pytest.raises(OSError):
        store._write_json(path, {"id": "new"})
    assert store._read_json(path) == {"id": "old"}
    assert sorted(p.name for p in path.parent.iterdir()) == ["plugin.json"]


def test_an_unsigned_compiled_store_copy_is_refused(signed_store) -> None:
    # Its compiled backend would fail the load-time license check (Tripo 1.0.5, Dec 9 2026).
    out = store.import_plugin_from_bytes(_zip("verifydemo", compiled=True), source="store", signed_record=None)
    assert out["ok"] is False and "isn't signed" in out["error"]
    assert not store.plugin_dir("verifydemo").exists()
    # Plain-source Store items without a record still install (legacy).
    assert store.import_plugin_from_bytes(_zip("verifydemo"), source="store", signed_record=None).get("ok")


def test_a_local_draft_without_a_record_installs_as_before(signed_store) -> None:
    out = store.import_plugin_from_bytes(_zip("verifydemo"), source="local", signed_record=None)
    assert out.get("ok"), out
    assert (store.plugin_dir("verifydemo") / "plugin.json").is_file()


def test_a_panel_install_is_local_whatever_it_claims(signed_store, monkeypatch) -> None:
    import base64

    from backend.uefn_plugins.plugin_host import panel_methods

    monkeypatch.setattr(panel_methods, "_push", lambda *_a, **_k: None)
    out = panel_methods.install_uefn_plugin_bytes(base64.b64encode(_zip("claimdemo")).decode(), "store")
    assert out.get("ok"), out
    manifest = json.loads((store.plugin_dir("claimdemo") / "plugin.json").read_text(encoding="utf-8"))
    assert manifest["source"] == "local"
    # A sideload waits for the person: turning it on asks for their trust first.
    assert store.set_uefn_plugin_enabled("claimdemo", True).get("needs_trust") is True


def test_a_member_that_could_leave_its_folder_is_never_unpacked() -> None:
    assert store._member_parts("skills/my/SKILL.md") == ("skills", "my", "SKILL.md")
    assert store._member_parts("skills\\my\\SKILL.md") == ("skills", "my", "SKILL.md")
    for bad in ("skills/C:evil.md", "C:/x/plugin.json", "/etc/x", "skills/../../x.md", "\\\\server\\share\\x", "skills/a.md:evil", ""):
        assert store._member_parts(bad) == (), bad


def test_a_drive_relative_skill_lands_nowhere(signed_store, tmp_path, monkeypatch) -> None:
    monkeypatch.chdir(tmp_path)
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr("plugin.json", json.dumps({"id": "slipdemo", "kind": "plugin", "version": "1.0.0", "label": "slipdemo"}))
        zf.writestr("skills/C:evil.md", "---\nname: evil\n---\nx\n")
    store.import_plugin_from_bytes(buf.getvalue(), source="local", signed_record=None)
    assert not list(tmp_path.glob("*evil*")), "a member landed in the working folder"
