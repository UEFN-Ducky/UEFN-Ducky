"""Fixtures for parity tests: ``python``, ``rust`` and ``same(method, *args, ignore=())``."""

from __future__ import annotations

import json
import os
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest

from . import dev_pins
from .parity_harness import MIRROR, PythonBackend, RustBackend, backend_exe, check_same

# Words of a skip that only means "no backend to compare with": not built, or its test
# routes not mounted. CI sets DUCKY_PARITY_REQUIRED=1, where such a skip is a failure: about
# 35 tests skipped silently without a built backend and CI stayed green. "does not serve X
# yet" (a route not ported) stays a skip, but is never silent: the run ends with their list.
_BACKEND_SKIP_WORDS = ("not built", "is not mounted")
_NOT_PORTED: list[str] = []


def not_ported(reason: str) -> bool:
    """A skip that says the Rust side isn't there yet ("does not serve … yet", "… is not in
    tools::table() yet", "is not joined yet", "is not merged in lib.rs yet")."""
    return " yet" in str(reason)


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item, call):
    outcome = yield
    report = outcome.get_result()
    if not report.skipped:
        return
    reason = report.longrepr[-1] if isinstance(report.longrepr, tuple) else str(report.longrepr)
    if not_ported(reason):
        _NOT_PORTED.append(f"{item.nodeid}: {reason}")
    if os.environ.get("DUCKY_PARITY_REQUIRED") != "1":
        return
    if any(word in str(reason) for word in _BACKEND_SKIP_WORDS):
        report.outcome = "failed"
        report.longrepr = f"DUCKY_PARITY_REQUIRED=1 turns this skip into a failure: {reason}"


def pytest_terminal_summary(terminalreporter):
    """Name every parity test the Rust side can't answer yet: a route that went missing again
    shows here instead of hiding among ordinary skips."""
    if _NOT_PORTED:
        terminalreporter.section(f"{len(_NOT_PORTED)} parity tests wait on an unported Rust side")
        for line in sorted(set(_NOT_PORTED)):
            terminalreporter.write_line(line)

# Every backend these tests start leaves the app's `rust_mcp.json` alone (and its `/mcp`
# tokenless); the MCP tests publish by route, in their own data folder.
os.environ.setdefault("DUCKY_MCP_PUBLISH", "off")

# Dec 11 2026: a .venv without tiktoken and with newer pytest and pydantic failed 20 meter
# tests (Python guessed the token counts) instead of saying the packages were wrong.
_DIFFER = [*dev_pins.pins_differ(), *filter(None, [dev_pins.tiktoken_problem()])]
if _DIFFER:
    pytest.exit("The parity tests need requirements-dev.txt's packages: " + "; ".join(_DIFFER)
                + f". Run: {sys.executable} -m pip install -r requirements-dev.txt", returncode=4)


def _closed_port() -> str:
    """A loopback port nothing listens on (bound, then let go)."""
    import socket

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return str(sock.getsockname()[1])


_CLOSED_PORT = _closed_port()

@pytest.fixture(autouse=True)
def _one_mime_table():
    """Python reads extra types from this PC's registry; some Windows images map .ts to an
    MPEG stream. The backend keeps one table: these tests compare with that table. Per
    test: another test on this worker may have run ``mimetypes.init()`` again."""
    if sys.platform == "win32":
        import mimetypes

        if not mimetypes.inited:
            mimetypes.init()
        mimetypes.add_type("text/plain", ".ts")


@pytest.fixture
def tmp_path(tmp_path):
    """macOS hands out /var/folders/..., a link to /private/var: Rust reads the real path,
    as it does for a person's own folders. Both sides start from the real one."""
    return tmp_path.resolve() if sys.platform == "darwin" else tmp_path


@pytest.fixture(autouse=True)
def _no_perf_ticks(monkeypatch):
    """An earlier test on this worker may have started the perf writer thread: its tick would store
    rows and a report in the middle of a comparison."""
    from frontend import perf_trace

    monkeypatch.setattr(perf_trace, "_report_if_changed", lambda: None)


@pytest.fixture(autouse=True)
def _no_earlier_notices():
    """An earlier test on this worker (a workflow that failed) may have left notices waiting for
    their batch: sent in the middle of a comparison, they are more calls to the fake site."""
    from frontend import notifications

    notifications.reset_for_tests()


@pytest.fixture(autouse=True)
def _default_lane_roots(monkeypatch):
    """Full-path lanes are read against the app's own project list. Some other tests install
    their own list with ``set_project_roots_source`` and leave it for the next test on the worker."""
    from backend.workspace import lanes

    monkeypatch.setattr(lanes, "_roots_source", lanes._default_project_roots)


@pytest.fixture(autouse=True)
def _no_running_app(monkeypatch):
    """Neither backend reaches the app it was started from: a Ducky terminal carries the
    app's panel port and open project. Its child flags stay: they keep Python's
    background threads off, without them a full run runs out of threads."""
    for name in ("UEFN_DUCKY_PANEL_PORT", "UEFN_DUCKY_PROJECT_ROOT"):
        monkeypatch.delenv(name, raising=False)
    # ponytail: off Windows Python hides UEFN-only tools when no UEFN can run here; Rust lists
    # them all (no Proton / linked-PC route yet). Both answer as with a local UEFN.
    monkeypatch.setenv("UEFN_DUCKY_UEFN_ROUTE", "local")


@pytest.fixture
def uefn_closed(monkeypatch):
    """The person's open UEFN answers on 4200, which both backends try by default (Rust's listener
    reads PORT, a started tool server UEFN_DUCKY_LISTENER_PORT): a closed port reads as "UEFN closed".
    ponytail: only for tests that need UEFN closed; Python's in-process modules keep 4200, so
    tests comparing the port itself would differ if this were autouse."""
    monkeypatch.setenv("PORT", _CLOSED_PORT)
    monkeypatch.setenv("UEFN_DUCKY_LISTENER_PORT", _CLOSED_PORT)


@pytest.fixture
def python() -> PythonBackend:
    return PythonBackend()


@pytest.fixture
def rust_store(tmp_path, monkeypatch):
    """A Rust backend on a fresh ducky.db that this process's Python store shares.

    The app data folder is a temp one for both (the backend inherits the environment),
    and Python opens the file first, as in the app: it creates the schema.
    """
    from backend.store import db
    from backend.store.repos import settings

    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend --features parity-tests` in native_launcher/")
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    # Neither backend's scheduler loop runs: the tests tick by hand.
    monkeypatch.setenv("DUCKY_WORKFLOW_SCHEDULER", "off")
    # No agent is woken with a team note: Python's tests send none either.
    monkeypatch.setenv("DUCKY_TEAM_NOTICES", "off")
    # Neither backend looks for islands in the person's own Documents folder.
    monkeypatch.setenv("UEFN_DUCKY_DOCUMENTS_DIR", str(tmp_path / "Documents"))
    db.reset_for_tests()
    settings.reset_for_tests()
    db.connect()
    from backend.automations import files

    # Python keeps the media signing key per process: this test's folder has its own
    monkeypatch.setattr(files, "_key_cache", b"")
    from backend.agent import secrets

    # Python also keeps the secrets it read per process: an earlier test's PC key would win
    # over the one the backend saves in this test's ducky.db (test_ducky_link on macOS).
    secrets.clear_memory_cache()
    if sys.platform != "win32":
        # Linux / macOS seal under a master key, which Python keeps for the whole process: the
        # backend reads this test's key file (it wins over the keyring), so both seal alike.
        key_file = secrets.master_key_path()
        key_file.parent.mkdir(parents=True, exist_ok=True)
        key_file.write_bytes(secrets._linux_master_key())
        key_file.chmod(0o600)
    backend = RustBackend(exe)
    MIRROR.append(backend)
    yield backend
    MIRROR.remove(backend)
    backend.close()  # before the folder goes: it holds ducky.db open
    db.reset_for_tests()
    settings.reset_for_tests()


_SENT = ("authorization", "origin", "accept", "user-agent", "content-type", "cookie", "x-csrf-token")


class FakeSite:
    """The site, on this PC: answers every call with ``answer`` (status, headers, body), or
    with its path's own answer (or answers, one per call), and keeps what it was sent."""

    def __init__(self) -> None:
        self.answer: tuple[int, dict[str, Any], bytes] = (200, {}, b"{}")
        self.paths: dict[str, Any] = {}
        self.calls: list[dict[str, Any]] = []
        self.systems: list[Any] = []  # the system and chip each app-version call named
        self.hold = threading.Event()  # cleared: a request waits before it is answered
        self.hold.set()
        fake = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self) -> None:  # noqa: N802 - the server's name for it
                raw = self.rfile.read(int(self.headers.get("content-length") or 0))
                sent = {name: self.headers.get(name) for name in _SENT if self.headers.get(name) is not None}
                body = json.loads(raw or b"null")
                if self.path.endswith("/collect/app-version") and isinstance(body, dict):
                    fake.systems.append((body.pop("os", None), body.pop("arch", None)))  # the goldens' feed calls named none
                call = {"path": self.path, "headers": sent, "body": body}
                fake.calls.append(call if self.command == "POST" else {"method": self.command, **call})
                fake.hold.wait(30)
                answer = fake.paths.get(self.path, fake.answer)
                if isinstance(answer, list):  # one per call, the last one from then on
                    answer = answer.pop(0) if len(answer) > 1 else answer[0]
                status, headers, body = answer
                self.send_response(status)
                for name, values in {"Content-Type": "application/json", **headers}.items():
                    for value in values if isinstance(values, list) else [values]:  # a list: the header once per value
                        self.send_header(name, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            do_GET = do_DELETE = do_POST  # noqa: N815

            def log_message(self, *args: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def says(self, body: Any, status: int = 200, path: str = "", **headers: Any) -> None:
        """The answer to every call, or to ``path`` only."""
        raw = body if isinstance(body, bytes) else body.encode() if isinstance(body, str) else json.dumps(body).encode()
        answer = (status, {name.replace("_", "-"): value for name, value in headers.items()}, raw)
        if path:
            self.paths[path] = answer
        else:
            self.answer = answer

    def says_in_turn(self, path: str, *bodies: Any) -> None:
        """``path``'s answers, one per call; the last one stays."""
        self.paths[path] = [(200, {}, json.dumps(body).encode()) for body in bodies]

    def close(self) -> None:
        self.hold.set()
        self.server.shutdown()
        self.server.server_close()


@pytest.fixture
def fake(monkeypatch):
    """The fake site, started before the Rust backend. The app-version feed is asked there.
    Signed out, the account's calls go to it over https (which it does not speak), so that
    case never leaves this PC either."""
    fake = FakeSite()
    monkeypatch.setenv("DUCKYOS_BASE_URL", f"https://127.0.0.1:{fake.server.server_address[1]}")
    monkeypatch.setenv("DUCKY_UPDATE_BASE_URL", fake.url + "/")
    yield fake
    fake.close()


LOGIN = {"base_url": "https://uefnducky.org/", "email": " Alice@Example.com", "device_key": "device-token-1"}
ADK = bytes(range(100, 132))  # the account data key the "server" hands out


def _forget_login() -> None:
    """What this process remembers of the login: as if it had just started."""
    from backend.agent import secrets
    from backend.uefn_plugins import data_crypto, scopes
    from frontend import duckyos_account

    secrets.clear_memory_cache()
    secrets._FRESH.clear()
    secrets.forget_login_stamp()
    duckyos_account.forget_account_key()
    scopes.forget_claims()
    data_crypto.reset_for_tests()


@pytest.fixture
def login(rust_store, monkeypatch):
    """Signed out to start with; ``login(blob)`` stores a login row as the app does and
    returns the account id Python gives it. The server's data key is ``ADK``."""
    from backend.agent import secrets
    from backend.store.repos.secrets import LOGIN_NAME
    from backend.uefn_plugins import data_crypto, scopes
    from frontend import duckyos_account

    def sign_in(blob: dict) -> str:
        secrets.set_key(LOGIN_NAME, json.dumps(blob))
        secrets.forget_login_stamp()
        duckyos_account.forget_account_key()
        return scopes.account_id()

    _forget_login()
    monkeypatch.setattr(data_crypto, "_fetch_adk", lambda: ADK)
    yield sign_in
    _forget_login()


@pytest.fixture(params=["signed-out", "signed-in"])
def account(request, login) -> str:
    """The account both backends act as: ``_local``, or a signed-in one whose data key
    Python has fetched and cached (so Rust has it too)."""
    from backend.uefn_plugins import data_crypto

    if request.param == "signed-out":
        return "_local"
    account = login(LOGIN)
    assert data_crypto.adk(account) == ADK
    return account


@pytest.fixture(scope="session")
def rust():
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend --features parity-tests` in native_launcher/")
    backend = RustBackend(exe)
    yield backend
    backend.close()


@pytest.fixture
def same(python, rust):
    return lambda method, *args, ignore=(): check_same(python, rust, method, *args, ignore=ignore)
