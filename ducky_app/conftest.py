"""``@pytest.mark.windows_only("why")``: skips off Windows with that reason.
``@pytest.mark.pc_only("why")``: skips on macOS, where UEFN tools send the job to the account's PC.
The first test that fails because no Ducky-Backend can make ducky.db ends the whole run."""

import os
import sys

import pytest

# No test touches the real macOS Keychain: on a CI runner its locked login keychain hung
# SecItemAdd (test_self_check), and on a Mac it would be the person's own. The secrets vault
# falls back to its key file; tests that check the Keychain path fake ``keyring`` themselves.
if sys.platform == "darwin":
    os.environ.setdefault("PYTHON_KEYRING_BACKEND", "keyring.backends.fail.Keyring")

NO_BACKEND = ("Stopped: these tests need Ducky-Backend, which makes ducky.db. Set DUCKY_BACKEND_EXE to a built one "
              "(`cargo build -p backend` in native_launcher/ makes it).")
_xdist_worker = False


def _lacks_backend(exc):
    """backend.store.db found no Ducky-Backend: as this error, or as the cause of it."""
    seen = set()
    while exc is not None and id(exc) not in seen:
        seen.add(id(exc))
        if type(exc).__name__ == "StoreError" and "only Ducky-Backend upgrades it" in str(exc):
            return True
        exc = exc.__cause__ or exc.__context__
    return False


@pytest.hookimpl(wrapper=True)
def pytest_runtest_makereport(item, call):
    report = yield
    if report.failed and call.excinfo is not None and _lacks_backend(call.excinfo.value):
        report.lacks_backend = True  # xdist hands a report's fields on to the main process
    return report


def pytest_runtest_logreport(report):
    # Every later test would fail the same way, or call it something else ("access refused"). With
    # xdist the main process ends the run, and its workers with it.
    if getattr(report, "lacks_backend", False) and not _xdist_worker:
        pytest.exit(NO_BACKEND, returncode=1)


def pytest_configure(config):
    global _xdist_worker
    _xdist_worker = hasattr(config, "workerinput")
    config.addinivalue_line("markers", "windows_only(reason): test calls Windows APIs; skipped off Windows")
    config.addinivalue_line("markers", "pc_only(reason): UEFN-on-this-PC behaviour; skipped on macOS")


def pytest_collection_modifyitems(config, items):
    if sys.platform == "win32":
        return
    for item in items:
        for name in ("windows_only", "pc_only" if sys.platform == "darwin" else ""):
            marker = item.get_closest_marker(name) if name else None
            if marker is not None:
                why = marker.args[0] if marker.args else marker.kwargs.get("reason", "Windows API")
                item.add_marker(pytest.mark.skip(reason=f"{name}: {why}"))
                break
