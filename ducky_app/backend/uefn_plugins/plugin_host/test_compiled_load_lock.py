"""Compiled plugin backends load one at a time across the process, and name themselves first."""

from __future__ import annotations

import importlib.machinery
import json
import sys
import threading
import types
from pathlib import Path

import pytest

from backend.uefn_plugins.plugin_host import backends, loader_platform, state

_TRACKER = "_compiled_load_lock_probe"

# A fake compiled backend: Python source, loaded the way the host loads an extension. Its
# init counts how many inits run at once and reads the crash record while it runs.
_FAKE_INIT = f"""
import sys, time
t = sys.modules[{_TRACKER!r}]
with t.guard:
    t.active += 1
    t.peak = max(t.peak, t.active)
    t.seen.append(t.record_path.read_text(encoding="utf-8") if t.record_path.is_file() else "")
time.sleep(0.2)
with t.guard:
    t.active -= 1

def register():
    return __name__
"""


@pytest.fixture
def fake_compiled(tmp_path, monkeypatch):
    tracker = types.ModuleType(_TRACKER)
    tracker.guard = threading.Lock()
    tracker.active = 0
    tracker.peak = 0
    tracker.seen = []
    tracker.record_path = tmp_path / "markers" / "native-init.test.native"
    monkeypatch.setitem(sys.modules, _TRACKER, tracker)
    monkeypatch.setattr(importlib.machinery, "ExtensionFileLoader", importlib.machinery.SourceFileLoader)
    monkeypatch.setattr(loader_platform, "check_loadable", lambda manifest: None)
    monkeypatch.setattr(backends, "_restore_compiled_from_quarantine", lambda pid, root: None)
    monkeypatch.setattr(backends, "_native_init_record_path", lambda: tracker.record_path)
    monkeypatch.setattr(
        backends, "_compiled_backend_pyd",
        lambda root, manifest, base: root / manifest["backend"]["compiled"],
    )

    made: list[str] = []

    def make(pid: str) -> tuple[Path, dict]:
        root = tmp_path / pid
        root.mkdir()
        name = f"uefn_plugin_{pid.replace('-', '_')}_v1"
        pyd = root / f"{name}.cp313-win_amd64.pyd"
        pyd.write_text(_FAKE_INIT, encoding="utf-8")
        made.extend([name, f"uefn_plugin_{pid.replace('-', '_')}"])
        return root, {"compiled": True, "version": "1.0.0",
                      "backend": {"compiled": pyd.name, "module": name}}

    yield tracker, make
    for key in made:
        sys.modules.pop(key, None)
        state._COMPILED_LOADED.pop(key, None)


def test_two_compiled_plugins_from_two_threads_never_init_together(fake_compiled) -> None:
    tracker, make = fake_compiled
    plugins = {pid: make(pid) for pid in ("lock-account", "lock-google")}
    start = threading.Barrier(len(plugins))
    loaded: dict[str, object] = {}
    errors: list[BaseException] = []

    def load(pid: str) -> None:
        root, manifest = plugins[pid]
        start.wait()
        try:
            loaded[pid] = backends._import_compiled_backend(pid, root, manifest)
        except BaseException as exc:  # noqa: BLE001 — reported by the assert below
            errors.append(exc)

    threads = [threading.Thread(target=load, args=(pid,)) for pid in plugins]
    for t in threads:
        t.start()
    for t in threads:
        t.join(10)

    assert not errors
    assert set(loaded) == set(plugins)
    assert tracker.peak == 1  # the second init waited for the first
    assert len(tracker.seen) == 2


def test_the_crash_record_names_the_file_during_its_init_and_goes_after(fake_compiled) -> None:
    tracker, make = fake_compiled
    root, manifest = make("lock-record")

    mod = backends._import_compiled_backend("lock-record", root, manifest)

    assert mod.register() == "uefn_plugin_lock_record_v1"
    record = json.loads(tracker.seen[0])
    assert record["plugin"] == "lock-record"
    assert record["version"] == "1.0.0"
    assert record["file"] == "uefn_plugin_lock_record_v1.cp313-win_amd64.pyd"
    assert not tracker.record_path.exists()  # the init finished: nothing to blame


def test_a_failed_init_clears_the_record_and_frees_the_lock(fake_compiled) -> None:
    tracker, make = fake_compiled
    root, manifest = make("lock-broken")
    (root / manifest["backend"]["compiled"]).write_text("raise ValueError('broken init')\n", encoding="utf-8")

    with pytest.raises(ValueError, match="broken init"):
        backends._import_compiled_backend("lock-broken", root, manifest)

    assert not tracker.record_path.exists()
    # Another thread can take the lock: the failed load released it (an RLock is always
    # free to the thread that holds it, so the check must run elsewhere).
    acquired: list[bool] = []

    def take() -> None:
        ok = backends._COMPILED_INIT_LOCK.acquire(timeout=1)
        acquired.append(ok)
        if ok:
            backends._COMPILED_INIT_LOCK.release()

    t = threading.Thread(target=take)
    t.start()
    t.join(5)
    assert acquired == [True]
