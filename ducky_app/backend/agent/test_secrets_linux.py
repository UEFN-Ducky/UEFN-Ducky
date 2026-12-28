"""The Linux seal (secrets._linux_seal): runs on any OS by forcing the Linux branch."""

from __future__ import annotations

import os
import subprocess
import sys
import textwrap
import types
from pathlib import Path

import pytest

from backend.agent import secrets as sec

APP_ROOT = Path(__file__).resolve().parents[2]


@pytest.fixture
def linux(monkeypatch, tmp_path):
    monkeypatch.setattr(sec, "_is_linux", lambda: True)
    monkeypatch.setattr(sec, "master_key_path", lambda: tmp_path / "master.key")
    monkeypatch.setattr(sec, "_master_key", None)
    monkeypatch.setattr(sec, "_refused", None)
    return tmp_path


class KeyringLocked(Exception):
    """keyring.errors.KeyringLocked: no RuntimeError, unlike NoKeyringError."""


def _fake_keyring(monkeypatch, store: dict | None, *, broken: bool = False, locked: bool = False) -> None:
    mod = types.ModuleType("keyring")

    def get_password(service, user):
        if locked:
            raise KeyringLocked("Failed to unlock the collection!")
        if broken:
            raise RuntimeError("No recommended backend was available")
        return store.get((service, user))

    def set_password(service, user, value):
        if broken:
            raise RuntimeError("No recommended backend was available")
        store[(service, user)] = value

    mod.get_password, mod.set_password = get_password, set_password
    monkeypatch.setitem(sys.modules, "keyring", mod)


def test_round_trip_with_keyring_and_wrong_entropy_fails(linux, monkeypatch) -> None:
    store: dict = {}
    _fake_keyring(monkeypatch, store)
    blob = sec.protect_bytes(b"payload", b"adk:1")
    assert blob[0] == 1 and sec.unprotect_bytes(blob, b"adk:1") == b"payload"
    with pytest.raises(OSError):
        sec.unprotect_bytes(blob, b"adk:2")
    assert sec.unprotect_text(sec.protect_text("sk-openai")) == "sk-openai"
    assert sec.unprotect_plain(sec.protect_plain(b"k")) == b"k"
    with pytest.raises(OSError):  # None entropy and b"" entropy are different seals, like DPAPI
        sec.unseal(sec.seal(b"x", None), b"")
    assert len(store) == 1 and not (linux / "master.key").exists()
    # A new process reads the key back from the keyring.
    monkeypatch.setattr(sec, "_master_key", None)
    assert sec.unprotect_bytes(blob, b"adk:1") == b"payload"


def test_no_keyring_falls_back_to_0600_key_file(linux, monkeypatch, caplog) -> None:
    _fake_keyring(monkeypatch, None, broken=True)
    with caplog.at_level("WARNING"):
        blob = sec.seal(b"secret")
    key_file = linux / "master.key"
    assert key_file.read_bytes() and len(key_file.read_bytes()) == 32
    assert "No keyring" in caplog.text
    if os.name == "posix":
        assert key_file.stat().st_mode & 0o777 == 0o600
    # Keyring comes back later: the existing key file still wins, old blobs stay readable.
    _fake_keyring(monkeypatch, {})
    monkeypatch.setattr(sec, "_master_key", None)
    assert sec.unseal(blob) == b"secret"


def _restart(monkeypatch) -> None:
    monkeypatch.setattr(sec, "_master_key", None)
    monkeypatch.setattr(sec, "_refused", None)


def test_a_locked_keyring_is_an_error_and_makes_no_key_file(linux, monkeypatch) -> None:
    store: dict = {}
    _fake_keyring(monkeypatch, store, locked=True)
    with pytest.raises(OSError, match="Unlock the keyring, then try again"):
        sec.seal(b"secret")
    assert list(linux.glob("master.key*")) == []
    # The refusal is kept for a minute: the next sealed row doesn't ask for the password again.
    _fake_keyring(monkeypatch, store)
    with pytest.raises(OSError, match="Unlock the keyring"):
        sec.seal(b"secret")
    at, why = sec._refused
    monkeypatch.setattr(sec, "_refused", (at - sec._REFUSED_S, why))
    assert sec.unseal(sec.seal(b"secret")) == b"secret"
    assert not (linux / "master.key").exists()


def test_a_keyring_that_is_away_at_one_start_makes_no_new_key(linux, monkeypatch) -> None:
    store: dict = {}
    _fake_keyring(monkeypatch, store)
    blob = sec.seal(b"secret")
    note = linux / "master.key.in-keyring"
    assert note.read_bytes() == sec._KEYRING_NOTE and list(linux.glob("master.key*")) == [note]
    if os.name == "posix":
        assert note.stat().st_mode & 0o777 == 0o600

    _fake_keyring(monkeypatch, None, broken=True)
    _restart(monkeypatch)
    with pytest.raises(OSError, match="doesn't answer") as refused:
        sec.unseal(blob)
    assert str(note) in str(refused.value) and not (linux / "master.key").exists()

    note.write_text("mine")
    _fake_keyring(monkeypatch, store)
    _restart(monkeypatch)
    assert sec.unseal(blob) == b"secret"
    assert note.read_text() == "mine", "written once"

    note.unlink()  # the person starts over
    _fake_keyring(monkeypatch, None, broken=True)
    _restart(monkeypatch)
    sec.seal(b"new")
    assert (linux / "master.key").is_file() and not note.exists()


def test_keyrings_are_looked_for_again_whether_or_not_it_ever_looked() -> None:
    backend = pytest.importorskip("keyring.backend")
    for looked in (False, True, False):
        vars(backend.get_all_keyring).pop("saved_result", None)
        if looked:
            backend.get_all_keyring()
        sec._look_for_keyrings_again()
        assert "saved_result" not in vars(backend.get_all_keyring)


def test_a_damaged_key_file_is_kept_and_refused_never_replaced(linux, monkeypatch) -> None:
    _fake_keyring(monkeypatch, {})
    key_file = linux / "master.key"
    key_file.write_bytes(b"\x07" * 31)
    with pytest.raises(RuntimeError, match=r"damaged \(31 bytes"):
        sec.seal(b"secret")
    assert key_file.read_bytes() == b"\x07" * 31, "untouched"
    assert (linux / "master.key.bad").read_bytes() == b"\x07" * 31


def test_two_starts_at_once_end_on_one_key(linux) -> None:
    import threading

    keys: list[bytes] = []
    runs = [threading.Thread(target=lambda: keys.append(sec._file_master_key(linux / "master.key"))) for _ in range(8)]
    for run in runs:
        run.start()
    for run in runs:
        run.join()
    assert len(keys) == 8 and len(set(keys)) == 1
    assert (linux / "master.key").read_bytes() == keys[0]


def test_restart_new_process_reads_old_blob(linux, monkeypatch) -> None:
    _fake_keyring(monkeypatch, None, broken=True)
    blob = sec.protect_text("sk-after-restart")
    child = textwrap.dedent(
        f"""
        import sys, types
        from pathlib import Path
        sys.modules["keyring"] = types.ModuleType("keyring")  # no keyring: file fallback
        from backend.agent import secrets as sec
        sec._is_linux = lambda: True
        sec.master_key_path = lambda: Path({str(linux / "master.key")!r})
        print(sec.unprotect_text(bytes.fromhex({blob.hex()!r})))
        """
    )
    out = subprocess.run([sys.executable, "-c", child], cwd=APP_ROOT, capture_output=True, text=True, timeout=120)
    assert out.returncode == 0, out.stderr
    assert out.stdout.strip() == "sk-after-restart"


@pytest.fixture(params=["this OS", "Linux"])
def rows(request, monkeypatch, tmp_path):
    """The rows in ducky.db, sealed as on this OS (DPAPI on Windows) and as on Linux."""
    from backend.store import db
    from backend.store.importers import phase1
    from backend.store.repos import secrets as repo

    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.delenv("DUCKY_STORE_BACKEND", raising=False)
    monkeypatch.delenv("DUCKY_STORE_BACKEND_SECRETS", raising=False)
    if request.param == "Linux":
        monkeypatch.setattr(sec, "_is_linux", lambda: True)
    monkeypatch.setattr(sec, "master_key_path", lambda: tmp_path / "master.key")
    _fake_keyring(monkeypatch, {})
    _restart(monkeypatch)

    def reset() -> None:
        db.reset_for_tests()
        phase1.reset_for_tests()
        sec.clear_memory_cache()
        sec._FRESH.clear()

    reset()
    yield repo
    reset()


CLOSED = b"UMCP\x01sealed under a key that is not here now"


def test_saving_or_clearing_one_key_leaves_a_row_that_does_not_open(rows) -> None:
    sec.set_key("openai", "sk-1")
    rows.set_blob("anthropic", CLOSED)
    sec.set_key("google", " sk-2 ")
    sec.set_key("openai", "")
    assert sec.load_keys(use_cache=False) == {"google": "sk-2"} == sec.load_keys()
    assert rows.all_blobs()["anthropic"] == CLOSED
    # Its own row goes, or is replaced, when that is what was asked.
    sec.clear_key("anthropic")
    assert list(rows.all_blobs()) == ["google"]
    rows.set_blob("anthropic", CLOSED)
    sec.set_key("anthropic", "sk-3")
    assert sec.get_key("anthropic") == "sk-3"


def test_saving_the_whole_list_deletes_only_rows_the_caller_could_see(rows) -> None:
    sec.save_keys({"openai": "sk-1", "google": "sk-2"})
    rows.set_blob("anthropic", CLOSED)
    sec.save_keys({"google": "sk-2"})
    assert sorted(rows.all_blobs()) == ["anthropic", "google"]
    sec.save_keys({"google": "sk-2", "anthropic": ""})
    assert list(rows.all_blobs()) == ["google"]


def test_a_locked_keyring_loses_no_saved_key(linux, rows, monkeypatch) -> None:
    monkeypatch.setattr(sec, "_is_linux", lambda: True)
    store: dict = {}
    _fake_keyring(monkeypatch, store)
    sec.set_key("openai", "sk-1")
    before = rows.all_blobs()
    _fake_keyring(monkeypatch, store, locked=True)
    _restart(monkeypatch)
    with pytest.raises(OSError, match="Unlock the keyring"):
        sec.set_key("google", "sk-2")
    assert rows.all_blobs() == before and not sec.credentials_path().exists()
    _fake_keyring(monkeypatch, store)
    _restart(monkeypatch)
    assert sec.get_key("openai") == "sk-1"


_REAL_SEAL = sec._dpapi


def _refuse(monkeypatch, refuses: bool) -> None:
    """The whole seal stops answering, as DPAPI or a locked keyring does."""

    def refused(*_args, **_kwargs):
        raise OSError("Unlock the keyring, then try again.")

    monkeypatch.setattr(sec, "_dpapi", refused if refuses else _REAL_SEAL)


def test_a_stored_key_that_does_not_open_now_is_an_error_and_one_that_never_will_is_none(rows, monkeypatch) -> None:
    assert sec.stored_key("a") is None
    sec.set_key("a", "one")
    assert sec.stored_key("a") == "one"
    _refuse(monkeypatch, True)
    with pytest.raises(OSError, match="then try again"):
        sec.stored_key("a")
    assert sec.stored_key("b") is None, "no row is no row"
    _refuse(monkeypatch, False)
    assert sec.stored_key("a") == "one"
    rows.set_blob("a", CLOSED)
    assert sec.stored_key("a") is None


def test_a_copied_profile_gets_a_new_identity_and_a_refusal_changes_none(rows, monkeypatch) -> None:
    from frontend import remote_trust as rt

    for name in (rt.PC_KEY, rt.VIEWERS_KEY, rt.PINNED_KEY):
        rows.set_blob(name, CLOSED)
    me = rt.pc_pub_b64()
    vid = rt.approve(me, "Phone")
    before = rows.all_blobs()
    assert CLOSED not in (before[rt.PC_KEY], before[rt.VIEWERS_KEY])
    _refuse(monkeypatch, True)
    for change in (rt.pc_pub_b64, lambda: rt.approve(me, "Other"), lambda: rt.revoke(vid), lambda: rt.pin_pc("k", me)):
        with pytest.raises(rt.TrustError, match="then try again"):
            change()
    assert rt.approved() == {} and rows.all_blobs() == before
    _refuse(monkeypatch, False)
    assert rt.pc_pub_b64() == me and list(rt.approved()) == [vid]


def test_old_keys_that_do_not_open_now_come_in_later(rows, monkeypatch) -> None:
    from backend.store import db
    from backend.store.importers import phase1
    from backend.store.repos import kv

    old = db.app_root() / "credentials.dat"
    old.parent.mkdir(parents=True, exist_ok=True)
    data = sec._serialize_keys({"openai": "before", "remote_pc_key": "mine"})
    old.write_bytes(data)
    _refuse(monkeypatch, True)
    with pytest.raises(OSError, match="then try again"):
        phase1.ensure("secrets")
    with pytest.raises(OSError, match="then try again"):
        sec.stored_key("remote_pc_key")
    assert sec.load_keys(use_cache=False) == {}
    with pytest.raises(OSError):
        sec.set_key("openai", "since")
    assert kv.meta_get("imported:secrets") is None and rows.all_blobs() == {}
    assert old.read_bytes() == data, "nothing is written over the old file"

    _refuse(monkeypatch, False)
    sec.set_key("openai", "since")  # the import waits a few seconds: this goes to the rows
    assert old.read_bytes() == data and sec.get_key("openai") == "since"
    phase1.reset_for_tests()  # the next start
    assert sec.stored_key("remote_pc_key") == "mine"
    assert sec.load_keys(use_cache=False) == {"openai": "since", "remote_pc_key": "mine"}
    assert kv.meta_get("imported:secrets") is not None and not old.exists()


def test_an_old_key_file_another_program_holds_comes_in_later(rows, monkeypatch) -> None:
    from backend.store import db
    from backend.store.importers import phase1
    from backend.store.repos import kv

    old = db.app_root() / "credentials.dat"
    old.parent.mkdir(parents=True, exist_ok=True)
    old.write_bytes(sec._serialize_keys({"openai": "before"}))
    real = Path.read_bytes

    def held(self):
        if self == old:
            raise PermissionError(13, "used by another process")
        return real(self)

    with monkeypatch.context() as m:
        m.setattr(Path, "read_bytes", held)
        with pytest.raises(OSError, match="can't be read right now"):
            phase1.ensure("secrets")
        assert kv.meta_get("imported:secrets") is None
    phase1.reset_for_tests()
    assert sec.get_key("openai") == "before"


def test_an_old_key_file_of_another_user_is_left_in_place_for_good(rows) -> None:
    from backend.store import db
    from backend.store.importers import phase1
    from backend.store.repos import kv

    old = db.app_root() / "credentials.dat"
    old.parent.mkdir(parents=True, exist_ok=True)
    old.write_bytes(CLOSED)
    assert phase1.ensure_report("secrets")["error"] == "unreadable; left in place"
    assert old.read_bytes() == CLOSED and kv.meta_get("imported:secrets") is not None


def test_a_keys_file_that_does_not_open_is_kept_beside_the_new_one(linux, monkeypatch) -> None:
    _fake_keyring(monkeypatch, {})
    monkeypatch.setattr(sec, "_use_db", lambda: False)
    path = linux / "credentials.dat"
    monkeypatch.setattr(sec, "credentials_path", lambda: path)
    sec.clear_memory_cache()
    try:
        path.write_bytes(CLOSED)
        sec.set_key("openai", "sk-1")
        assert sec.load_keys(use_cache=False) == {"openai": "sk-1"}
        assert (linux / "credentials.dat.bad").read_bytes() == CLOSED
    finally:
        sec.clear_memory_cache()


def test_keys_persist_across_restart(linux, monkeypatch) -> None:
    """The OpenAI key is still set after a restart (files backend)."""
    _fake_keyring(monkeypatch, {})
    monkeypatch.setattr(sec, "_use_db", lambda: False)
    monkeypatch.setattr(sec, "credentials_path", lambda: linux / "credentials.dat")
    sec.clear_memory_cache()
    try:
        sec.set_key("openai", "sk-live")
        raw = (linux / "credentials.dat").read_bytes()
        assert raw[:5] == b"UMCP\x01" and b"sk-live" not in raw
        sec.clear_memory_cache()
        monkeypatch.setattr(sec, "_master_key", None)
        assert sec.get_key("openai") == "sk-live"
    finally:
        sec.clear_memory_cache()
