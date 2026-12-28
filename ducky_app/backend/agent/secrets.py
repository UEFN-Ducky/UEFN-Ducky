"""Encrypted API key storage: DPAPI on Windows, AES-GCM under a keyring master key on
Linux (Secret Service) and macOS (Keychain), see :func:`_linux_seal`. Other OS keep secrets
in memory only."""

from __future__ import annotations

import json
import logging
import os
import struct
import sys
import threading
import time
from pathlib import Path
from typing import Any, Callable, TypeVar

from frontend.settings import default_app_data_dir

_MAGIC = b"UMCP"
_VERSION = 1
_ENTROPY = b"UEFN-Ducky-v1-credentials"

_memory_cache: dict[str, str] | None = None
_T = TypeVar("_T")


def credentials_path() -> Path:
    return default_app_data_dir() / "credentials.dat"


def _is_linux() -> bool:
    return sys.platform.startswith("linux")


def _uses_keyring_seal() -> bool:
    """Linux and macOS seal with AES-GCM under a keyring master key (macOS keyring = Keychain)."""
    return _is_linux() or sys.platform == "darwin"


def _dpapi_available() -> bool:
    """Secrets can be sealed and persisted here (DPAPI on Windows, the keyring seal on Linux/macOS)."""
    return sys.platform == "win32" or _uses_keyring_seal()


# --- Linux seal: AES-GCM with a 32-byte master key kept in Secret Service --------------
_LINUX_SEAL_VERSION = 1
_KEYRING_SERVICE = "UEFN-Ducky"
_KEYRING_USER = "master-key"
_KEYRING_NOTE = b"Ducky's master key is in this computer's keyring, not in a file here.\n"
_master_key: bytes | None = None
_master_lock = threading.Lock()  # two threads never ask for the keyring's password at once
# (monotonic time, why): each try asks for that password again, so not for every sealed row.
_refused: tuple[float, str] | None = None
_REFUSED_S = 60.0
_log = logging.getLogger(__name__)


def master_key_path() -> Path:
    """0600 fallback key file, used only when no keyring answers (headless, no D-Bus)."""
    return default_app_data_dir() / "master.key"


def _keyring_note_path(path: Path) -> Path:
    """Beside the key file: says the key is in the keyring, for a start where none answers."""
    return path.with_name(path.name + ".in-keyring")


def _no_keyring(exc: Exception) -> bool:
    """No keyring can be reached, or it has no collection and takes no new one: no key of ours
    is in it. Anything else comes from a keyring that is there and may hold the key."""
    if isinstance(exc, (ImportError, AttributeError, RuntimeError)):  # NoKeyringError is a RuntimeError
        return True
    try:
        from keyring.errors import InitError
        from secretstorage.exceptions import ItemNotFoundException
    except ImportError:
        return False
    return isinstance(exc, InitError) and isinstance(exc.__cause__, ItemNotFoundException)


def _keyring_master_key() -> bytes | None:
    """The key in the keyring, made there when it has none. None when there is no keyring or it
    takes no new entry; on Linux ``OSError`` when it is there and doesn't give the key out
    (locked), since a key may be in it (``seal.rs`` ``keyring_master_key``)."""
    import base64

    try:
        import keyring

        stored = keyring.get_password(_KEYRING_SERVICE, _KEYRING_USER)
    except Exception as exc:
        # The Keychain also fails here when a Mac has none: a key file.
        if _is_linux() and not _no_keyring(exc):
            raise OSError(
                f"this computer's keyring didn't give out Ducky's key ({exc}). Unlock the keyring, then try again."
            ) from exc
        _log.debug("keyring unavailable: %s", exc)
        return None
    try:
        if stored:
            key = base64.b64decode(stored)
            if len(key) == 32:
                return key
        key = os.urandom(32)
        text = base64.b64encode(key).decode("ascii")
        keyring.set_password(_KEYRING_SERVICE, _KEYRING_USER, text)
        # Read back: some backends accept a write and keep nothing.
        if keyring.get_password(_KEYRING_SERVICE, _KEYRING_USER) == text:
            return key
    except Exception as exc:
        _log.debug("keyring takes no key: %s", exc)
    return None


def _look_for_keyrings_again() -> None:
    """``keyring`` looks for a keyring once per process: without this, one that starts later
    is only found after a restart."""
    try:
        from keyring import backend, core

        core._keyring_backend = None
        backend.get_all_keyring.reset()
    except (ImportError, AttributeError, KeyError):  # KeyError: it never looked, so nothing is kept
        pass


def _read_master_key(path: Path) -> bytes:
    """The key file's 32 bytes. A file of any other size is never replaced: every sealed
    secret needs that key, so it is kept as ``master.key.bad`` and the open fails loudly
    (``seal.rs`` ``file_master_key``)."""
    key = path.read_bytes()
    if len(key) != 32:
        bad = path.with_name(path.name + ".bad")
        try:
            bad.write_bytes(key)
        except OSError:
            pass
        raise RuntimeError(
            f"the master key file {path} is damaged ({len(key)} bytes, not 32), so sealed keys and chats can't be "
            f"opened. A copy is at {bad}: restore the file from a backup, or delete it to start over."
        )
    return key


def _write_private(path: Path, data: bytes) -> None:
    """A new 0600 file, linked in and never renamed over: what another process just wrote
    there stays, and both use it."""
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + f".{os.getpid()}.{os.urandom(4).hex()}.tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | getattr(os, "O_BINARY", 0), 0o600)
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(data)
            fh.flush()
            os.fsync(fh.fileno())
        os.link(tmp, path)
    except FileExistsError:
        pass
    finally:
        try:
            os.unlink(tmp)
        except OSError:
            pass


def _file_master_key(path: Path) -> bytes:
    if not path.exists():
        _write_private(path, os.urandom(32))
    return _read_master_key(path)


def _find_master_key(path: Path) -> bytes:
    """A key file that already exists wins (sticky, so blobs sealed while the keyring was down
    stay readable); else the keyring; else a new file. On Linux a note is left when the key is
    in the keyring: at a start where none answers, a new file would win from then on, and
    nothing sealed before would open again."""
    if path.is_file():
        return _file_master_key(path)
    key = _keyring_master_key()
    note = _keyring_note_path(path)
    if key is not None:
        if _is_linux() and not note.exists():
            try:
                _write_private(note, _KEYRING_NOTE)
            except OSError as exc:
                _log.warning("could not note that the key is in the keyring: %s", exc)
        return key
    if _is_linux() and note.exists():
        _look_for_keyrings_again()
        raise OSError(
            f"Ducky's key is in this computer's keyring, which doesn't answer. Start the keyring, then try again. "
            f"To start over with a new key, delete {note} (what was saved before then stays closed)."
        )
    _log.warning("No keyring (Secret Service / Keychain) available: secrets sealed with key file %s", path)
    return _file_master_key(path)


def _linux_master_key() -> bytes:
    """The process's master key, found once; a refusal is kept for a minute."""
    global _master_key, _refused
    if _master_key is not None:
        return _master_key
    with _master_lock:
        if _master_key is not None:
            return _master_key
        if _refused is not None and time.monotonic() - _refused[0] < _REFUSED_S:
            raise OSError(_refused[1])
        try:
            _master_key = _find_master_key(master_key_path())
        except OSError as exc:
            _refused = (time.monotonic(), str(exc))
            raise
        _refused = None
        return _master_key


def _linux_seal(data: bytes, entropy: bytes | None, *, protect: bool) -> bytes:
    """DPAPI's contract on Linux: ``version | nonce(12) | AES-GCM(ciphertext+tag)``, the
    entropy bound as associated data, so the wrong entropy fails with ``OSError``."""
    from cryptography.exceptions import InvalidTag
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM

    aad = b"\x00" if entropy is None else b"\x01" + _ENTROPY + entropy
    aes = AESGCM(_linux_master_key())
    if protect:
        nonce = os.urandom(12)
        return bytes([_LINUX_SEAL_VERSION]) + nonce + aes.encrypt(nonce, data, aad)
    if len(data) < 29 or data[0] != _LINUX_SEAL_VERSION:
        raise OSError("Unseal failed: not a sealed blob")
    try:
        return aes.decrypt(data[1:13], data[13:], aad)
    except InvalidTag:
        raise OSError("Unseal failed") from None


def seal(data: bytes, entropy: bytes | None = b"") -> bytes:
    """Seal for this OS user: DPAPI on Windows, the Linux seal on Linux."""
    return _dpapi(data, entropy, protect=True)


def unseal(blob: bytes, entropy: bytes | None = b"") -> bytes:
    """Inverse of :func:`seal`; ``OSError`` on a wrong key or entropy."""
    return _dpapi(blob, entropy, protect=False)


def _dpapi(data: bytes, entropy: bytes | None, *, protect: bool) -> bytes:
    """One CryptProtectData / CryptUnprotectData call. Windows hands the result back in a
    LocalAlloc buffer the caller must LocalFree: kept, every sealed chat save and read
    leaked its whole ciphertext or plaintext into the process heap (GBs an hour)."""
    if _uses_keyring_seal():
        return _linux_seal(data, entropy, protect=protect)
    if not _dpapi_available():
        raise OSError("Credential persist requires Windows DPAPI")
    import ctypes
    import ctypes.wintypes

    class DATA_BLOB(ctypes.Structure):
        _fields_ = [
            ("cbData", ctypes.wintypes.DWORD),
            ("pbData", ctypes.c_void_p),
        ]

    def _blob(raw: bytes) -> tuple[DATA_BLOB, Any]:
        buf = ctypes.create_string_buffer(raw, len(raw))  # one copy, not one int per byte
        blob = DATA_BLOB()
        blob.cbData = len(raw)
        blob.pbData = ctypes.addressof(buf)  # cast() would tie buf into a cycle only gc frees
        return blob, buf  # the buffer must outlive the call

    in_blob, _in_buf = _blob(data)
    # entropy None: plain user DPAPI, the way Chromium seals its cookie key.
    ent_blob, _ent_buf = _blob(_ENTROPY + entropy) if entropy is not None else (None, None)
    out_blob = DATA_BLOB()
    fn = ctypes.windll.crypt32.CryptProtectData if protect else ctypes.windll.crypt32.CryptUnprotectData
    if not fn(
        ctypes.byref(in_blob),
        None,
        ctypes.byref(ent_blob) if ent_blob is not None else None,
        None,
        None,
        0x01,  # CRYPTPROTECT_UI_FORBIDDEN
        ctypes.byref(out_blob),
    ):
        raise OSError("CryptProtectData failed" if protect else "CryptUnprotectData failed")
    try:
        return ctypes.string_at(out_blob.pbData, out_blob.cbData)
    finally:
        local_free = ctypes.windll.kernel32.LocalFree
        local_free.argtypes = [ctypes.c_void_p]
        local_free(out_blob.pbData)


def _protect(plaintext: bytes, entropy: bytes = b"") -> bytes:
    return _dpapi(plaintext, entropy, protect=True)


def _unprotect(ciphertext: bytes, entropy: bytes = b"") -> bytes:
    return _dpapi(ciphertext, entropy, protect=False)


def protect_text(value: str) -> bytes:
    """DPAPI-encrypt one secret value (per-row storage, ADR 0003)."""
    return _MAGIC + struct.pack("B", _VERSION) + _protect(value.encode("utf-8"))


def unprotect_text(blob: bytes) -> str:
    if len(blob) < 5 or blob[:4] != _MAGIC or blob[4] != _VERSION:
        raise ValueError("Invalid secret blob")
    return _unprotect(blob[5:]).decode("utf-8")


def protect_bytes(data: bytes, entropy: bytes) -> bytes:
    """DPAPI for this Windows user, plus ``entropy`` as a second secret (e.g. an
    account data key): both are needed to decrypt."""
    return _protect(data, entropy)


def unprotect_bytes(blob: bytes, entropy: bytes) -> bytes:
    """Inverse of :func:`protect_bytes`; raises ``OSError`` on the wrong entropy."""
    return _unprotect(blob, entropy)


def protect_plain(data: bytes) -> bytes:
    """User DPAPI with no entropy (what Chromium's ``os_crypt.encrypted_key`` holds)."""
    return _dpapi(data, None, protect=True)


def unprotect_plain(blob: bytes) -> bytes:
    return _dpapi(blob, None, protect=False)


def open_or_never(work: Callable[[], _T]) -> _T | None:
    """What ``work`` opens. When it fails: ``OSError`` in words for the person if the seal opens
    nothing at all now (a locked keyring), None if only this doesn't open and never will here
    (another user's, a copied profile, damaged). A keyring's refusal is kept for a minute, so
    the probe asks for no password again."""
    try:
        return work()
    except (OSError, ValueError, RuntimeError):
        pass
    try:
        unseal(seal(b"probe"))
    except (OSError, RuntimeError) as exc:
        why = str(exc)
        if sys.platform == "win32" and not _uses_keyring_seal():
            why = "Windows doesn't open what Ducky saved right now. Restart the computer, then try again."
        raise OSError(why) from exc
    try:
        return work()  # the keyring may have been unlocked in between
    except (OSError, ValueError, RuntimeError):
        return None


def _use_db() -> bool:
    from backend.store.switch import use_db

    return use_db("secrets")


def _serialize_keys(keys: dict[str, str]) -> bytes:
    payload = json.dumps(keys, separators=(",", ":")).encode("utf-8")
    return _MAGIC + struct.pack("B", _VERSION) + _protect(payload)


def _deserialize_keys(data: bytes) -> dict[str, str]:
    if len(data) < 5 or data[:4] != _MAGIC:
        raise ValueError("Invalid credentials file")
    version = data[4]
    if version != _VERSION:
        raise ValueError(f"Unsupported credentials version: {version}")
    raw = _unprotect(data[5:])
    parsed = json.loads(raw.decode("utf-8"))
    if not isinstance(parsed, dict):
        raise ValueError("Invalid credentials payload")
    return {str(k): str(v) for k, v in parsed.items() if v}


def _open_row(blob: bytes) -> str | None:
    """A row's value; None when it doesn't open now (locked keyring, another user's, damaged)."""
    try:
        return unprotect_text(blob)
    except (OSError, ValueError, RuntimeError):
        return None


def _import_old_file() -> None:
    """``credentials.dat`` into the rows, once. One that can't come in now is tried again
    later; until then the rows count, and nothing goes to the file."""
    from backend.store.importers import phase1

    try:
        phase1.ensure("secrets")
    except OSError as exc:
        _log.debug("credentials.dat waits: %s", exc)


def load_keys(*, use_cache: bool = True) -> dict[str, str]:
    global _memory_cache
    if use_cache and _memory_cache is not None:
        return dict(_memory_cache)
    if not _dpapi_available():
        # ponytail: Windows-only persist; tests/dev keep the process cache.
        _memory_cache = {} if _memory_cache is None else _memory_cache
        return dict(_memory_cache)
    if _use_db():
        try:
            from backend.store.repos import secrets as repo

            _import_old_file()
            keys = {}
            for name, blob in repo.all_blobs().items():
                value = _open_row(blob)
                if value:
                    keys[name] = value
            _memory_cache = keys
            return dict(keys)
        except (OSError, RuntimeError):
            pass
    _memory_cache = _load_file()
    return dict(_memory_cache)


def _load_file() -> dict[str, str]:
    path = credentials_path()
    if not path.is_file():
        return {}
    try:
        return _deserialize_keys(path.read_bytes())
    except (OSError, ValueError):
        return {}


def _save_file(keys: dict[str, str]) -> None:
    path = credentials_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + f".{os.getpid()}.tmp")
    tmp.write_bytes(_serialize_keys(keys))
    if path.is_file():
        try:
            _deserialize_keys(path.read_bytes())
        except (OSError, ValueError):  # the keys in it couldn't be carried over: keep it
            os.replace(path, path.with_name(path.name + ".bad"))
    os.replace(tmp, path)


def save_keys(keys: dict[str, str]) -> None:
    """Make ``keys`` what is saved. A row that doesn't open stays unless ``keys`` names it: the
    caller can't have seen it, so leaving it out is no wish to delete it."""
    global _memory_cache
    cleaned = {k: v.strip() for k, v in keys.items() if v and v.strip()}
    _memory_cache = dict(cleaned)
    if not _dpapi_available():
        return
    if _use_db():
        try:
            from backend.store.repos import secrets as repo

            _import_old_file()
            current = repo.all_blobs()
            for name in set(current) - set(cleaned):
                if name in keys or _open_row(current[name]) is not None:
                    repo.delete(name)
            for name, value in cleaned.items():
                blob = current.get(name)
                if blob is None or _open_row(blob) != value:
                    repo.set_blob(name, protect_text(value))
            return
        except (OSError, RuntimeError):
            pass
    _save_file(cleaned)


def set_key(provider: str, value: str) -> None:
    """Save one key; an empty value clears it. Only its own row is touched: the others may not
    open now, and another process may be writing them."""
    global _memory_cache
    v = value.strip()
    if _dpapi_available() and _use_db():
        sealed = protect_text(v) if v else b""
        try:
            from backend.store.repos import secrets as repo

            _import_old_file()
            blob = repo.get_blob(provider)
            if not v:
                if blob is not None:
                    repo.delete(provider)
            elif blob is None or _open_row(blob) != v:
                repo.set_blob(provider, sealed)
            _memory_cache = None
            return
        except (OSError, RuntimeError):
            pass
        keys = _load_file()
    else:
        keys = load_keys(use_cache=False)
    keys.pop(provider, None)
    if v:
        keys[provider] = v
    _memory_cache = dict(keys)
    if _dpapi_available():
        _save_file(keys)


def clear_key(provider: str) -> None:
    set_key(provider, "")


def get_key(provider: str) -> str | None:
    """The key as stored now. A key saved in Settings after this process started counts at
    once: the plugin host lives as long as the app, and its start-time copy called a new
    OpenAI key "not set up" and kept sending a replaced one (401) until Ducky restarted."""
    return get_key_fresh(provider)


def _cached_key(provider: str) -> str | None:
    return load_keys().get(provider)


_FRESH: dict[str, tuple[bytes, str]] = {}


def get_key_fresh(provider: str) -> str | None:
    """One key as stored now, not as this process cached it at start.

    The MCP bridge is its own process: after the app signs in as another DuckyOS
    account, the bridge's next call must act as the new account (plan rule 0.6).
    One row read per call; DPAPI decrypts only when the stored blob changed.
    ponytail: the files backend / non-Windows keep the process cache.
    """
    if not (_dpapi_available() and _use_db()):
        return _cached_key(provider)
    try:
        from backend.store.repos import secrets as repo

        _import_old_file()
        blob = repo.get_blob(provider)
    except (OSError, RuntimeError):
        return _cached_key(provider)
    if blob is None:
        _FRESH.pop(provider, None)
        return None
    hit = _FRESH.get(provider)
    if hit and hit[0] == blob:
        return hit[1]
    try:
        value = unprotect_text(blob)
    except (OSError, ValueError):
        return None
    _FRESH[provider] = (blob, value)
    return value


def stored_key(name: str) -> str | None:
    """One key for who writes a new value when there is none: an entry that doesn't open now, or
    an old key file that can't be imported yet, is an ``OSError`` in words for the person."""
    if not _dpapi_available():
        return _cached_key(name)
    if _use_db():
        from backend.store.importers import phase1
        from backend.store.repos import secrets as repo

        blob = repo.get_blob(name)
        if blob is None:
            phase1.ensure("secrets")
            blob = repo.get_blob(name)
        return None if blob is None else open_or_never(lambda: unprotect_text(blob)) or None
    path = credentials_path()
    if not path.is_file():
        return None
    data = path.read_bytes()
    return (open_or_never(lambda: _deserialize_keys(data)) or {}).get(name)


# ((db path, db generation, login writes in this process), stamp, monotonic read time).
# Every chat save asks who is signed in; the meta read behind it cost 33 ms in the slow 5%
# of in-reply checkpoints under load. A login written here changes the key at once; one
# written by another process (the app, seen from a bridge) is seen within STAMP_TTL_S.
_STAMP: tuple[tuple[str, int, int], tuple[str, str], float] | None = None
STAMP_TTL_S = 1.0


def login_stamp() -> tuple[str, str] | None:
    """``(ducky.db path, meta login_version)``: changes whenever the login row is written,
    in any process. None when keys don't live in ducky.db (then nothing may be cached)."""
    global _STAMP
    if not (_dpapi_available() and _use_db()):
        return None
    try:
        from backend.store import db
        from backend.store.repos import secrets as repo

        _import_old_file()
        memo = (str(db.db_path()), db.generation(), repo.login_writes())
        now = time.monotonic()
        hit = _STAMP
        if hit is not None and hit[0] == memo and now - hit[2] < STAMP_TTL_S:
            return hit[1]
        stamp = (memo[0], repo.login_version())
        _STAMP = (memo, stamp, now)
        return stamp
    except (OSError, RuntimeError):
        return None


def forget_login_stamp() -> None:
    global _STAMP
    _STAMP = None


def has_key(provider: str) -> bool:
    """A key for ``provider``: its Default slot, or any other key account (Settings' API keys
    table can hold the only key in "Key 2" while Default is empty)."""
    if get_key(provider):
        return True
    try:
        from backend.agent.accounts import any_account_key
    except Exception:
        return False
    return any_account_key(provider)


def clear_memory_cache() -> None:
    global _memory_cache
    _memory_cache = None


def reject_api_key_fields(data: dict[str, Any]) -> dict[str, Any]:
    """Strip accidental *_api_key fields from panel settings JSON."""
    banned = ("anthropic_api_key", "openai_api_key", "google_api_key", "api_key", "gemini_api_key")
    return {k: v for k, v in data.items() if k not in banned and not k.endswith("_api_key")}
