"""Saved browser logins: the Python side writes the bytes and keeps the rules the Rust
unit tests in `api/account_vault.rs` assert (the vault has no panel method to call across,
so both sides check one fixed expectation).

A fake sealer stands in for Windows Hello: no prompt, nothing leaves the temp folder,
and the cookie key is made up.
"""

from __future__ import annotations

import base64
import json
import sys

import pytest

from frontend.ui_web import browser_vault as vault

KEY = bytes(range(32))
# The bytes `local_state_bytes_are_pythons` asserts in Rust.
STATE_BYTES = b'{"a":1,"b":[2],"c":"\\u00e9"}'


class FakeSealer:
    """The Rust test's `Fake`: HELLO + the key reversed; counts unlocks and creates."""

    def __init__(self, fail: bool = False) -> None:
        self.fail, self.asked, self.created = fail, 0, 0

    def encrypt(self, data: bytes) -> bytes:
        if self.fail:
            raise OSError("Locking with Windows Hello failed (0x80090030)")
        return b"HELLO" + data[::-1]

    def decrypt(self, data: bytes, hwnd: int = 0) -> bytes:
        self.asked += 1
        if self.fail:
            raise OSError("Unlocking with Windows Hello failed (0x800704C7)")
        return data[5:][::-1]

    def create(self, hwnd: int = 0) -> None:
        self.created += 1


def test_local_state_bytes(tmp_path):
    vault._write_state(tmp_path, {"a": 1, "b": [2], "c": "é"})
    assert (tmp_path / "EBWebView" / "Local State").read_bytes() == STATE_BYTES


@pytest.fixture
def profile(tmp_path, monkeypatch):
    if sys.platform != "win32":
        pytest.skip("DPAPI is Windows-only, as the Rust tests")
    from backend.agent.secrets import protect_plain

    monkeypatch.setattr(vault, "profile_dir", lambda mode: tmp_path / mode)
    monkeypatch.setattr(vault, "start_watcher", lambda: None)
    p = tmp_path / "saved"
    (p / "EBWebView" / "Default" / "Network").mkdir(parents=True)
    sealed = base64.b64encode(b"DPAPI" + protect_plain(KEY)).decode()
    state = {"os_crypt": {"encrypted_key": sealed, "audit_enabled": True}, "browser": {"x": "é"}}
    (p / "EBWebView" / "Local State").write_text(json.dumps(state), encoding="utf-8")
    return p


def _state(p):
    return json.loads((p / "EBWebView" / "Local State").read_text(encoding="utf-8"))


def test_lock_unlock_and_failures(profile):
    from backend.agent.secrets import unprotect_plain

    fake = FakeSealer()
    assert vault.unlock(0, fake) == "" and (fake.created, fake.asked) == (1, 0)
    assert "not locked" in vault.lock(FakeSealer(fail=True))
    assert "encrypted_key" in _state(profile)["os_crypt"] and not (profile / "logins.hello").exists()
    assert vault.lock(fake) == ""
    state = _state(profile)
    assert "encrypted_key" not in state["os_crypt"] and state["browser"] == {"x": "é"}
    assert KEY not in (profile / "logins.hello").read_bytes()
    assert "Windows Hello" in vault.unlock(0, FakeSealer(fail=True))
    assert vault.unlock(0, fake) == "" and fake.asked == 1
    blob = base64.b64decode(_state(profile)["os_crypt"]["encrypted_key"])
    assert blob[:5] == b"DPAPI" and unprotect_plain(blob[5:]) == KEY


def test_memory_mode_deletes_only_unlocked_logins(profile):
    cookies = profile / "EBWebView" / "Default" / "Network" / "Cookies"
    cookies.write_bytes(b"sqlite")
    vault.forget_unlocked_logins()
    assert not cookies.exists() and "encrypted_key" not in _state(profile)["os_crypt"]


@pytest.mark.parametrize(
    "prefs, want",
    [
        ({"browser": {"keepLogins": True}}, True),
        ({"browser": {"keepLogins": False}}, False),
        ({"browser": {}}, False),
        ({"other": {"keepLogins": True}}, False),
        ({}, False),
    ],
)
def test_keep_logins_is_the_browser_pref_or_false(monkeypatch, prefs, want):
    # api/account_vault.rs keep_logins_is_the_browser_pref_or_false
    from frontend.ui_web import plugin_host_api

    monkeypatch.setattr(plugin_host_api, "prefs_plugin_get", lambda pid: prefs.get(pid, {}))
    assert vault.keep_logins() is want


def test_keep_logins_is_false_when_prefs_fail(monkeypatch):
    from frontend.ui_web import plugin_host_api

    def broken(pid):
        raise RuntimeError("no prefs")

    monkeypatch.setattr(plugin_host_api, "prefs_plugin_get", broken)
    assert vault.keep_logins() is False
