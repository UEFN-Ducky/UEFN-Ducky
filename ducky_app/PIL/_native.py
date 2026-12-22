"""The Rust library behind this package: finding it, and one way to call it."""

from __future__ import annotations

import ctypes
import json
import os
import shutil
import subprocess
import sys
import threading
from pathlib import Path
from typing import Any

ABI = 2  # native_launcher/crates/pictures/src/lib.rs
LIB_NAME = {"win32": "ducky_pictures.dll", "darwin": "libducky_pictures.dylib"}.get(sys.platform, "libducky_pictures.so")


class PictureError(ValueError):
    """The library's own reason for refusing a call."""


class _Out(ctypes.Structure):
    _fields_ = [("picture", ctypes.c_void_p), ("bytes", ctypes.c_void_p), ("len", ctypes.c_size_t), ("failed", ctypes.c_uint8)]


class _About(ctypes.Structure):
    _fields_ = [("mode", ctypes.c_char * 8), ("w", ctypes.c_size_t), ("h", ctypes.c_size_t),
                ("data", ctypes.c_void_p), ("len", ctypes.c_size_t)]


def _from_source() -> Path:
    """A run from the repo: the newest cargo build, built first when missing or older than its code."""
    launcher = Path(__file__).resolve().parents[2] / "native_launcher"
    targets = [Path(t) for t in (os.environ.get("CARGO_TARGET_DIR"), launcher / "target") if t]
    built = [p for t in targets for p in (*t.glob(f"*/{LIB_NAME}"), *t.glob(f"*/*/{LIB_NAME}")) if p.is_file()]
    newest = max(built, key=lambda p: p.stat().st_mtime, default=None)
    code = max((p.stat().st_mtime for p in (launcher / "crates" / "pictures").rglob("*.rs")), default=0.0)
    if newest is not None and newest.stat().st_mtime >= code:
        return newest
    cargo = shutil.which("cargo")
    if cargo:
        done = subprocess.run([cargo, "build", "-p", "pictures", "--manifest-path", str(launcher / "Cargo.toml")],
                              capture_output=True, text=True, encoding="utf-8", errors="replace", creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        fresh = targets[0] / "debug" / LIB_NAME
        if done.returncode == 0 and fresh.is_file():
            return fresh
    if newest is not None:
        return newest
    raise ImportError("Ducky's picture library is not built: run `cargo build -p pictures` in native_launcher/")


def lib_path() -> Path:
    packed = getattr(sys, "_MEIPASS", None)
    if packed:  # the built app takes its own copy and nothing else
        return Path(packed) / LIB_NAME
    pinned = os.environ.get("DUCKY_PICTURES_LIB")
    return Path(pinned) if pinned else _from_source()


_libs: tuple[Any, Any] | None = None
_loading = threading.Lock()


def _load() -> tuple[Any, Any]:
    """The library twice: one lets other threads run meanwhile, one (for calls that change a
    picture in place) doesn't, so no Python thread sees it half changed."""
    global _libs
    with _loading:
        if _libs is None:
            path = str(lib_path())
            try:
                free, held = ctypes.CDLL(path), ctypes.PyDLL(path)
            except OSError as exc:
                raise ImportError(f"Ducky's picture library did not load: {exc}") from exc
            for lib in (free, held):
                size, ptr = ctypes.c_size_t, ctypes.c_void_p
                lib.ducky_pictures_call.argtypes = [ctypes.c_char_p, size, ctypes.c_char_p, size, ptr, size,
                                                    ctypes.c_char_p, size, ctypes.POINTER(_Out)]
                lib.ducky_pictures_call.restype = None
                lib.ducky_pictures_draw.argtypes = [ptr, ctypes.c_uint32, ptr, size, ctypes.c_char_p, size, ctypes.c_int64, ctypes.c_bool]
                lib.ducky_pictures_draw.restype = ctypes.c_bool
                lib.ducky_pictures_about.argtypes = [ptr, ctypes.POINTER(_About)]
                lib.ducky_pictures_about.restype = None
                lib.ducky_pictures_free.argtypes = [ptr]
                lib.ducky_pictures_free.restype = None
                lib.ducky_pictures_free_bytes.argtypes = [ptr, size]
                lib.ducky_pictures_free_bytes.restype = None
            if free.ducky_pictures_abi() != ABI:
                raise ImportError(f"Ducky's picture library at {path} belongs to another version of Ducky")
            _libs = (free, held)
    return _libs


class Picture:
    """One picture in the library's memory; freed with this object."""

    __slots__ = ("ptr", "mode", "size", "_data", "_len", "_free")

    def __init__(self, ptr: int, lib: Any) -> None:
        about = _About()
        lib.ducky_pictures_about(ptr, ctypes.byref(about))
        self.ptr, self._free = ptr, lib.ducky_pictures_free
        self.mode, self.size = about.mode.decode("ascii"), (about.w, about.h)
        self._data, self._len = about.data, about.len

    def view(self) -> memoryview:
        """The pixels themselves. Hold this Picture as long as the view."""
        if not self._len:
            return memoryview(bytearray())
        return memoryview((ctypes.c_ubyte * self._len).from_address(self._data)).cast("B")

    def __del__(self) -> None:
        ptr, self.ptr = self.ptr, None
        if ptr:
            self._free(ptr)


_CHANGES = frozenset({"draw", "paste", "put_alpha", "flood", "text"})


def call(op: str, args: dict[str, Any] | None = None, pics: Any = (), blob: Any = b"") -> Any:
    """Run one operation: a new Picture, or the bytes it answers with."""
    free, held = _libs or _load()
    lib = held if op in _CHANGES else free
    name, params, blob = op.encode(), json.dumps(args or {}).encode(), bytes(blob)
    handles = (ctypes.c_void_p * len(pics))(*[p.ptr for p in pics])
    out = _Out()
    lib.ducky_pictures_call(name, len(name), params, len(params), handles, len(pics), blob, len(blob), ctypes.byref(out))
    try:
        answer = ctypes.string_at(out.bytes, out.len) if out.len else b""
    finally:
        free.ducky_pictures_free_bytes(out.bytes, out.len)
    if out.failed:
        raise PictureError(answer.decode("utf-8", "replace"))
    return Picture(out.picture, free) if out.picture else answer


SHAPES = {"point": 0, "line": 1, "polygon": 2, "rectangle": 3, "ellipse": 4}


def draw(picture: Picture, shape: str, at: list[float], ink: bytes, width: int, blend: bool) -> bool:
    """A plain shape, the short way (``width`` -1 fills it). False: it was not drawn."""
    lib = (_libs or _load())[1]
    points = (ctypes.c_double * len(at))(*at)
    return lib.ducky_pictures_draw(picture.ptr, SHAPES[shape], points, len(at), ink, len(ink), width, blend)


def ask(op: str, args: dict[str, Any] | None = None, pics: Any = (), blob: Any = b"") -> Any:
    """An operation that answers with a value, not a picture."""
    return json.loads(call(op, args, pics, blob))
