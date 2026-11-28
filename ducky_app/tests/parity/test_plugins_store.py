"""Plugin installs and the scope ids, from both backends (``plugins/store.rs``, ``scopes.rs``).

The Rust side is reached through ``/__rs/plugins/...`` (parity tests only); until the
backend serves those paths the tests skip."""

from __future__ import annotations

import base64
import io
import json
import shutil
import zipfile
from pathlib import Path

import pytest

from backend.uefn_plugins import scopes, store


def _zip(files: dict[str, str]) -> bytes:
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as zf:
        for name, body in files.items():
            zf.writestr(name, body)
    return out.getvalue()


def _rust(rust_store, path: str, body: dict):
    status, reply = rust_store.request(path, body)
    if status == 404:
        pytest.skip(f"Ducky-Backend does not serve {path} yet")
    assert status == 200, reply
    return reply


def _tree(root: Path) -> dict[str, str]:
    return {p.relative_to(root).as_posix(): p.read_text(encoding="utf-8") for p in sorted(root.rglob("*")) if p.is_file()}


@pytest.mark.parametrize("function, values", [
    ("valid_plugin_id", ["demo", "blender-mcp.v2", ".x", "a..b", "A", "x" * 65, ""]),
    ("valid_doc_key", ["k", "k" * 128, "k" * 129, ".k", "a..b", "a/b"]),
    ("valid_asset_path", ["img/a.png", "img//a.png", "img/.a", "/a", "a/b/c.txt", "A.png"]),
    ("valid_space_id", ["Team_1", "personal", "_local", "a b", "x" * 64, "x" * 65]),
    ("account_id_for", ["", "https://uefnducky.org|alice@example.com"]),
])
def test_scope_ids_are_checked_the_same(rust_store, function, values) -> None:
    for value in values:
        assert _rust(rust_store, f"/__rs/plugins/scopes/{function}", {"value": value}) == getattr(scopes, function)(value), value


def test_canonical_doc_bytes_are_the_same(rust_store) -> None:
    for value in ({"b": [1, 2.5, None], "a": "é", "c": {"z": True, "y": 1e-07}}, [], "text", 3):
        assert _rust(rust_store, "/__rs/plugins/scopes/encode_doc", {"value": value}) == scopes.encode_doc(value).decode()


def test_an_install_writes_the_same_plugin(rust_store, monkeypatch, tmp_path) -> None:
    from backend.uefn_plugins import signing
    from backend.uefn_plugins.plugin_host import lifecycle

    monkeypatch.setattr(signing, "verify_download", lambda record, sha: (True, ""))
    monkeypatch.setattr(store, "set_uefn_plugin_enabled", lambda pid, on, **kw: {"ok": True})
    monkeypatch.setattr(store, "_reload_in_app_process", lambda pid: None)
    monkeypatch.setattr(store, "_refresh_plugin_skills_async", lambda: None)
    monkeypatch.setattr(lifecycle, "reload_single_plugin", lambda pid: None)
    monkeypatch.setattr(lifecycle, "invalidate_plugin_runtime", lambda pid: None)
    data = _zip({"demo/plugin.json": json.dumps({"id": "Demo", "version": "1.2.0", "label": "Démo", "default_enabled": False}),
                 "demo/backend/main.py": "def register(api):\n    pass\n", "demo/../evil.txt": "x"})
    root = store.appdata_uefn_plugins_dir()
    python = store.import_plugin_from_bytes(data, source="local")
    assert python["ok"] is True, python
    theirs = _tree(root / "demo")
    shutil.rmtree(root / "demo")
    rust = _rust(rust_store, "/__rs/plugins/store/install", {"zip_b64": base64.b64encode(data).decode(), "source": "local"})
    assert rust["ok"] is True and rust["id"] == python["id"] and Path(rust["path"]) == Path(python["path"])
    assert _tree(root / "demo") == theirs
    refused = _rust(rust_store, "/__rs/plugins/store/install", {"zip_b64": base64.b64encode(data).decode(), "source": "store"})
    assert refused == store.import_plugin_from_bytes(data, source="store")


def test_a_bad_zip_is_refused_the_same(rust_store) -> None:
    for data in (b"not a zip", _zip({"x.txt": "1"}), _zip({"plugin.json": json.dumps({"id": "9bad"})})):
        rust = _rust(rust_store, "/__rs/plugins/store/install", {"zip_b64": base64.b64encode(data).decode()})
        python = store.import_plugin_from_bytes(data)
        assert rust["ok"] is python["ok"] is False
        if not data.startswith(b"not"):  # the zip readers word a broken archive their own way
            assert rust["error"] == python["error"]
