"""Store signatures and the compiled-plugin licence: Rust (`signing/`) agrees with
`backend/uefn_plugins/signing.py`. Python signs and Rust verifies, then the reverse, and
neither takes a tampered record. Test keys only (fixed seeds made up here).
"""

from __future__ import annotations

import base64
from typing import Any

import pytest
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

from .parity_harness import RustBackend, backend_exe

SEED = bytes([7] * 32)
OTHER_SEED = bytes([8] * 32)
RECORD = {"slug": "demo-plugin", "version": "1.2.0", "sha256": " ABCDEF ", "visibility": "private",
          "team_id": "space-1", "compiled": True, "issued_at": "1700000000", "extra": "not signed"}
ODD = {"compiled": "x", "issued_at": 12.9, "sha256": None, "slug": None, "version": 3, "visibility": True}


def _public(seed: bytes) -> str:
    raw = Ed25519PrivateKey.from_private_bytes(seed).public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)
    return base64.b64encode(raw).decode()


def _py_sign(record: dict[str, Any], seed: bytes = SEED) -> str:
    from backend.uefn_plugins import signing

    return base64.b64encode(Ed25519PrivateKey.from_private_bytes(seed).sign(signing.canonical_message(record))).decode()


@pytest.fixture
def rust(monkeypatch, tmp_path):
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend` in native_launcher/")
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    monkeypatch.delenv("DUCKY_SKIP_LICENSE_GATE", raising=False)
    backend = RustBackend(exe)

    def call(what: str, **body: Any) -> Any:
        status, reply = backend.request(f"/__rs/signing/{what}", body)
        if status == 404:
            pytest.skip("signing::routes is not merged in lib.rs yet")
        assert status == 200 and reply.get("ok") is True, (what, status, reply)
        return reply["result"]

    yield call
    backend.close()


def test_the_message_is_the_same(rust) -> None:
    from backend.uefn_plugins import signing

    for record in (RECORD, ODD, {}):
        assert rust("canonical", record=record) == signing.canonical_message(record).decode()


def test_python_signs_rust_verifies_and_back(rust) -> None:
    from backend.uefn_plugins import signing

    key, other = _public(SEED), _public(OTHER_SEED)
    py_sig = _py_sign(RECORD)
    assert rust("verify", record=RECORD, signature=py_sig, key=key) is True
    rs_sig = rust("sign", record=RECORD, seed=base64.b64encode(SEED).decode())
    assert rs_sig == py_sig  # Ed25519 is deterministic: same key, same message, same bytes
    assert signing.verify_signature(RECORD, rs_sig, key) is True

    tampered = {**RECORD, "version": "1.2.1"}
    for record, sig, pub in ((tampered, py_sig, key), (RECORD, py_sig, other), (RECORD, "", key),
                             (RECORD, "not base64!", key), (RECORD, py_sig, "AAAA")):
        assert rust("verify", record=record, signature=sig, key=pub) is False
        assert signing.verify_signature(record, sig, pub) is False
    # An unsigned field changes nothing.
    assert rust("verify", record={**RECORD, "extra": "other"}, signature=py_sig, key=key) is True


def test_download_records_and_checks(rust, monkeypatch) -> None:
    from backend.uefn_plugins import signing

    signed = {**RECORD, "signature": _py_sign(RECORD)}
    for meta in ({"signature": signed}, {"sig": 1, "signature": "s"}, {"signature": {"slug": "a"}},
                 {"signature": "s"}, [], None):
        assert rust("record_from_download", meta=meta) == signing.record_from_download(meta)

    key = _public(SEED)
    cases = [(signed, "abcdef"), (signed, ""), (signed, "123"), ({**signed, "version": "9"}, "abcdef"), (None, "x"), ({"slug": "a"}, "")]
    for pinned in ("", key):
        monkeypatch.setattr(signing, "STORE_SIGNING_PUBKEY", pinned)
        monkeypatch.setattr(signing, "built_in_public_key", lambda: "")
        for record, sha in cases:
            assert tuple(rust("verify_download", record=record, sha256=sha, key=pinned)) == signing.verify_download(record, sha), (pinned, record, sha)
        assert rust("release_key_problem", key=pinned) == signing.release_key_problem()


def test_installed_records_and_the_licence_gate(rust, monkeypatch, tmp_path) -> None:
    from backend.uefn_plugins import scopes, signing, store

    key = _public(SEED)
    plugins = tmp_path / "plugins"
    for name in ("demo-plugin", "rust-wrote", "wrong-slug", "tampered"):
        (plugins / name).mkdir(parents=True)
    signed = {**RECORD, "signature": _py_sign(RECORD)}
    signing.write_installed_record(plugins / "demo-plugin", signed)
    rs_record = {**RECORD, "slug": "rust-wrote"}
    rs_record["signature"] = rust("sign", record=rs_record, seed=base64.b64encode(SEED).decode())
    rust("write_record", root=str(plugins / "rust-wrote"), record=rs_record)
    signing.write_installed_record(plugins / "wrong-slug", signed)
    signing.write_installed_record(plugins / "tampered", {**signed, "slug": "tampered"})
    (plugins / "loose.txt").write_text("not a folder", encoding="utf-8")

    for name in ("demo-plugin", "rust-wrote", "tampered"):
        assert rust("read_record", root=str(plugins / name)) == signing.read_installed_record(plugins / name)
    assert rust("read_record", root=str(tmp_path / "missing")) is None
    assert rust("store_signed_slugs", root=str(plugins), key=key) == sorted(signing.store_signed_slugs(plugins, key)) == ["demo-plugin", "rust-wrote"]

    monkeypatch.setattr(store, "plugin_dir", lambda plugin_id: plugins / plugin_id)
    monkeypatch.setattr(signing, "release_public_key", lambda base_url="": key)
    for name in ("demo-plugin", "wrong-slug", "tampered", "nothing-here"):
        assert rust("installed_record_ok", root=str(plugins / name), plugin_id=name, key=key) == signing.installed_record_ok(name)

    spaces = {"space-1": "Team One"}
    monkeypatch.setattr(scopes, "space_access", lambda space: (True, spaces[space]) if space in spaces else (False, space))
    loads = [("demo-plugin", "1.2.0", "private", "", key), ("demo-plugin", "1.2.0", "private", "space-2", key),
             ("demo-plugin", "1.2.0", "", "space-2", key), ("demo-plugin", "1.3.0", "public", "", key),
             ("demo-plugin", "1.2.0", "public", "", _public(OTHER_SEED)), ("tampered", "1.2.0", "public", "", key),
             ("nothing-here", "1.2.0", "public", "", key), ("nothing-here", "1.2.0", "public", "", "")]
    for plugin_id, version, visibility, audience, pub in loads:
        try:
            signing.verify_installed_record(plugin_id, version, visibility, audience, pub)
            want = None
        except signing.LicenseError as exc:
            want = str(exc)
        got = rust("license", root=str(plugins / plugin_id), plugin_id=plugin_id, version=version,
                   visibility=visibility, audience=audience, key=pub, spaces=spaces)
        assert got == want, (plugin_id, version, visibility, audience)
