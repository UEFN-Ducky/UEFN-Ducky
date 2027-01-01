"""Give freed heap back to Windows after a big free.

After a peak (a big chat load, a large plugin reply) the Windows process heap keeps the freed
memory committed: Nov 5 2026 the app held 1,043 MB of heap with 291 MB in use, and Task Manager
counted all of it. ``trim()`` runs a gc pass, then ``HeapCompact`` on every process heap and the
CRT's ``_heapmin()``, which decommit the free ranges.

On Linux the same is glibc's ``malloc_trim(0)``, measured with /proc/self/status. Elsewhere it
is a no-op.

``keep_giving_back()`` is for the plugin host, which runs agents for days without a quiet
moment: a thread that hands freed blocks back every GIVE_BACK_S (the backend does the same,
``app/src/main.rs``), and, once ``turn_ended()`` said a turn is over, compacts too. Every
FORGET_EVERY_S it drops the opened chat and file texts nobody used since the last time. It never runs a
gc pass: that one stops every thread for up to a second.
"""

from __future__ import annotations

import gc
import sys
import threading
import time
from typing import Any

MB = 1024 * 1024
GIVE_BACK_S = 5.0
GIVE_BACK_LINUX_S = 60.0  # malloc_trim walks every arena
COMPACT_EVERY_S = 60.0  # HeapCompact holds the heap's lock while it runs
FORGET_EVERY_S = 300.0  # a chat's opened texts go 5 to 10 minutes after their last use


def _linux() -> bool:
    return sys.platform.startswith("linux")  # read per call: tests set sys.platform


_lock = threading.Lock()  # one trim at a time


def _k32() -> Any:
    import ctypes
    from ctypes import wintypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.GetProcessHeaps.argtypes = [wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE)]
    k32.GetProcessHeaps.restype = wintypes.DWORD
    k32.HeapCompact.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    k32.HeapCompact.restype = ctypes.c_size_t
    return k32


def _heaps(k32: Any) -> list[Any]:
    import ctypes
    from ctypes import wintypes

    n = int(k32.GetProcessHeaps(0, None) or 0)
    if n <= 0:
        return []
    arr = (wintypes.HANDLE * n)()
    n = int(k32.GetProcessHeaps(n, arr) or 0)
    return list(arr[:n])


def _private_bytes() -> int:
    if _linux():
        from frontend.memory_report import proc_status

        status = proc_status()
        return int(status.get("RssAnon") or status.get("VmRSS") or 0)
    try:
        import psutil

        mem = psutil.Process().memory_info()
        return int(getattr(mem, "private", 0) or mem.rss)
    except Exception:
        return 0


def _optimize_resources(k32: Any) -> None:
    """HeapSetInformation(NULL, HeapOptimizeResources): decommit free pages from every heap,
    the low-fragmentation buckets included (Windows 8.1+). HeapCompact alone never touches
    those, and they hold most of what a peak of small Python objects leaves behind."""
    import ctypes
    from ctypes import wintypes

    class Info(ctypes.Structure):
        _fields_ = [("Version", wintypes.DWORD), ("Flags", wintypes.DWORD)]

    info = Info(1, 0)
    k32.HeapSetInformation.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, ctypes.c_size_t]
    k32.HeapSetInformation.restype = wintypes.BOOL
    k32.HeapSetInformation(None, 3, ctypes.byref(info), ctypes.sizeof(info))


def _compact() -> None:
    k32 = _k32()
    try:
        _optimize_resources(k32)
    except Exception:
        pass
    for h in _heaps(k32):
        try:
            k32.HeapCompact(h, 0)
        except Exception:
            pass
    try:
        import ctypes

        ctypes.CDLL("ucrtbase")._heapmin()
    except Exception:
        pass


_turn_over = threading.Event()
_giving: threading.Thread | None = None


def turn_ended() -> None:
    """A turn is over: what it held is free now, and goes back with the next round."""
    _turn_over.set()


def _give_back(compact: bool) -> None:
    if _linux():
        _malloc_trim()
    elif compact:
        _compact()
    else:
        _optimize_resources(_k32())


def _forget_unused() -> None:
    for name in ("backend.store.repos.chats", "backend.store.account_rows", "frontend.ui_web.verse_editor.io"):
        module = sys.modules.get(name)  # not loaded: it holds nothing
        if module is not None:
            module.forget_unused()
    crypto = sys.modules.get("backend.uefn_plugins.data_crypto")
    if crypto is not None:  # the last four big texts, about 80 ms each to open again
        crypto._open_big.cache_clear()


def _give_back_loop(stop: threading.Event) -> None:
    every = GIVE_BACK_LINUX_S if _linux() else GIVE_BACK_S
    compacted = -COMPACT_EVERY_S
    forgot = time.monotonic()
    while not stop.wait(every):
        now = time.monotonic()
        if now - forgot >= FORGET_EVERY_S:
            forgot = now
            try:
                _forget_unused()
            except Exception:  # noqa: BLE001 — a cache kept a little longer hurts nobody
                pass
            _turn_over.set()
        compact = _turn_over.is_set() and now - compacted >= COMPACT_EVERY_S
        if compact:
            _turn_over.clear()
            compacted = now
        try:
            _give_back(compact)
        except Exception:  # noqa: BLE001 — never hurt the host; the next round tries again
            pass


def keep_giving_back(stop: threading.Event | None = None) -> bool:
    """Start the thread (once). False where there is nothing to call (macOS)."""
    global _giving
    if sys.platform != "win32" and not _linux():
        return False
    if _giving is None or not _giving.is_alive():
        _giving = threading.Thread(target=_give_back_loop, args=(stop or threading.Event(),), name="heap-give-back",
                                   daemon=True)
        _giving.start()
    return True


def _malloc_trim() -> None:
    import ctypes

    ctypes.CDLL(None).malloc_trim(ctypes.c_size_t(0))


def trim() -> dict[str, Any]:
    """gc, then give the heaps' free ranges back: ``{"freed_mb", "took_ms"}`` (private bytes
    before minus after). Off Windows: ``{"freed_mb": 0.0, "took_ms": 0.0, "skipped": "not win32"}``."""
    if _linux():
        return _trim_with(_malloc_trim)
    if sys.platform != "win32":
        return {"freed_mb": 0.0, "took_ms": 0.0, "skipped": "not win32"}
    with _lock:
        t0 = time.perf_counter()
        before = _private_bytes()
        gc.collect()
        try:
            _compact()
        except Exception as exc:  # noqa: BLE001 — a failed trim must never hurt the caller
            return {"freed_mb": 0.0, "took_ms": round((time.perf_counter() - t0) * 1000, 1), "error": str(exc)[:200]}
        after = _private_bytes()
        return {"freed_mb": round(max(before - after, 0) / MB, 1),
                "took_ms": round((time.perf_counter() - t0) * 1000, 1)}


def _trim_with(compact: Any) -> dict[str, Any]:
    """trim() on Linux: the same steps with glibc's malloc_trim(0) as the compaction."""
    with _lock:
        t0 = time.perf_counter()
        before = _private_bytes()
        gc.collect()
        try:
            compact()
        except Exception as exc:  # noqa: BLE001 — musl has no malloc_trim; never hurt the caller
            return {"freed_mb": 0.0, "took_ms": round((time.perf_counter() - t0) * 1000, 1), "error": str(exc)[:200]}
        after = _private_bytes()
        return {"freed_mb": round(max(before - after, 0) / MB, 1),
                "took_ms": round((time.perf_counter() - t0) * 1000, 1)}
