"""The same panel call against the Python backend and the Rust one (Ducky-Backend).

A call moves to Rust only when a test gets the same ``(status, reply)`` from both.
``PythonBackend`` runs the call the way the ``/__panel_api/<method>`` route does, in this
process; ``RustBackend`` posts it to a Ducky-Backend it started. Build that with
``cargo build -p backend --features parity-tests`` in native_launcher/, or point DUCKY_BACKEND_EXE at one.

Most files here test Rust: against Python's saved answers (``goldens/``) or answers written in
the test. They stay when Python goes. Only the files in ``LIVE_PYTHON`` run a Python store
module beside Rust; a comparison is deleted in the same commit as its module.
"""

from __future__ import annotations

import base64
import gzip
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path
from typing import Any
from urllib.parse import quote, unquote

import urllib3

_REPO = Path(__file__).resolve().parents[3]
_EXE = "Ducky-Backend.exe" if sys.platform == "win32" else "Ducky-Backend"

Answer = tuple[int, Any]

# the test files that still run Python's store next to Rust's (through callers())
LIVE_PYTHON = {"test_store_docs", "test_store_kv", "test_store_plugin_data", "test_store_plugin_kv",
               "test_store_usage_history_projects"}


def backend_exe() -> Path | None:
    """DUCKY_BACKEND_EXE, else the newest Ducky-Backend under native_launcher/target."""
    pinned = os.environ.get("DUCKY_BACKEND_EXE")
    if pinned:
        return Path(pinned) if Path(pinned).is_file() else None
    built = [p for p in (_REPO / "native_launcher" / "target").glob(f"*/{_EXE}") if p.is_file()]
    return max(built, key=lambda p: p.stat().st_mtime, default=None)


def uefn_installed() -> bool:
    """Whether Rust's ``editor_launch_in`` finds an editor here. Without one (a CI runner, any
    PC off Windows) Rust answers "not found" before anything a UEFN-PC golden recorded."""
    if sys.platform != "win32":
        return False
    data = Path(os.environ.get("PROGRAMDATA") or r"C:\ProgramData") / "Epic"
    roots = [Path(os.environ.get("PROGRAMFILES") or r"C:\Program Files") / "Epic Games" / "Fortnite"]
    # ponytail: install folders from Epic's manifests and launcher lists, not Studio's own exe line
    for item in (data / "EpicGamesLauncher" / "Data" / "Manifests").glob("*.item"):
        try:
            roots.append(Path(json.loads(item.read_text(encoding="utf-8", errors="replace"))["InstallLocation"]))
        except (OSError, ValueError, KeyError, TypeError):
            pass
    for dat in (data / "UnrealEngineLauncher" / "LauncherInstalled.dat", data / "EpicGamesLauncher" / "Data" / "LauncherInstalled.dat"):
        try:
            roots += [Path(row["InstallLocation"]) for row in json.loads(dat.read_text(encoding="utf-8", errors="replace"))["InstallationList"]]
        except (OSError, ValueError, KeyError, TypeError):
            pass
    exes = ("FortniteGame/Binaries/Win64/UnrealEditorFortnite-Win64-Shipping.exe", "Engine/Binaries/Win64/UnrealEditorFortnite.exe")
    return any((root / exe).is_file() for root in roots for exe in exes)


_GOLDENS = Path(__file__).resolve().parent / "goldens"


def _golden_file(test_id: str) -> tuple[Path, str]:
    path, _, name = test_id.partition("::")
    return _GOLDENS / f"{Path(path).stem}.json.gz", name.replace(_version(), _VERSION)


# The app's version in a golden: a release bump must not turn every recorded answer stale.
_VERSION = "<VERSION>"


def _version() -> str:
    from frontend import __version__

    return __version__


def _load(path: Path) -> dict:
    return json.loads(gzip.decompress(path.read_bytes())) if path.is_file() else {}


def _paths(raw: bool = False) -> list[tuple[str, str]]:
    """(machine path as written in JSON, placeholder): no golden holds this PC's paths.
    ``<BASE>`` is pytest's base temp folder, the parent of the test's app data folder.
    ``raw``: the paths as plain text (not JSON), native and forward-slash only."""
    roots = [(_REPO, "<REPO>")]
    if os.environ.get("DUCKY_TESTS_ISOLATED_APPDATA"):
        roots.insert(0, (Path(os.environ["LOCALAPPDATA"]).parent, "<BASE>"))
    # one mark per spelling: native, forward slashes, and both URL-quoted (media links)
    out: list[tuple[str, str]] = []
    for root, mark in roots:
        native, posix = str(root), root.as_posix()
        # "2": a path inside a JSON text that is itself a string (a meta row's value)
        spellings = ((native, ""), (posix, "/")) if raw else (
            (json.dumps(native)[1:-1], "2"), (native, ""), (posix, "/"), (quote(posix, safe=""), "%/"),
            (quote(native, safe=""), "%"))
        for form, tag in spellings:
            form = form if raw else json.dumps(form)[1:-1]
            # every mark stays: on Linux native == posix, and a Windows golden's <BASE/> must still fill in
            out.append((form, f"{mark[:-1]}{tag}>"))
    return out


# /workflow-media/<token>/<base64url of the file's path>/: kept as b64:<quoted path with marks>
_MEDIA = re.compile(r"(/workflow-media/[0-9a-f]+/)([A-Za-z0-9_-]+)(?=/)")
_MEDIA_MARKED = re.compile(r"(/workflow-media/[0-9a-f]+/)b64:([^/\"]+)")


def _mark_media(match: re.Match) -> str:
    try:
        path = base64.urlsafe_b64decode(match[2] + "=" * (-len(match[2]) % 4)).decode()
    except ValueError:
        return match[0]
    for form, mark in _paths(raw=True):
        path = path.replace(form, mark)
    return f"{match[1]}b64:{quote(path, safe='')}"


def _unmark_media(match: re.Match) -> str:
    path = unquote(match[2])
    if sys.platform != "win32":
        # a Windows recording's path after a mark: off Windows its separators are "/"
        path = re.sub(r"(<(?:BASE|REPO)[^>]*>)(.*)", lambda m: m[1] + m[2].replace("\\", "/"), path)
    for form, mark in _paths(raw=True):
        path = path.replace(mark, form)
    head = match[1]
    if sys.platform != "win32":
        # the link's sig is an HMAC of the path: re-sign the path this OS spells
        from backend.automations import files

        head = f"/workflow-media/{files._sign(path)}/"
    return head + base64.urlsafe_b64encode(path.encode()).decode().rstrip("=")


def _record(test_id: str, key: str, answer: Answer) -> None:
    path, name = _golden_file(test_id)
    goldens = _load(path)
    text = _MEDIA.sub(_mark_media, json.dumps(list(answer), default=str))
    for form, mark in _paths():
        text = text.replace(form, mark)
    goldens.setdefault(name, {})[key] = json.loads(text.replace(_version(), _VERSION))
    path.parent.mkdir(exist_ok=True)
    data = (json.dumps(goldens, indent=1, sort_keys=True) + "\n").encode()
    path.write_bytes(gzip.compress(data, mtime=0))  # mtime=0: same answers, same bytes


def _replay(test_id: str, key: str, missing_ok: bool = False) -> Answer | None:
    path, name = _golden_file(test_id)
    goldens = _load(path)
    if key not in goldens.get(name, {}):
        if missing_ok:
            return None
        raise AssertionError(f"{test_id}: Python has no {key.partition('#')[0]} and no golden {key} in {path.name}")
    text = json.dumps(goldens[name][key])
    if os.environ.get("DUCKY_TESTS_ISOLATED_APPDATA"):
        # pytest numbers a test's folder by run order (test_x0, test_x1, one per worker):
        # the recording's number is the one this run gave the same test.
        here = Path(os.environ["LOCALAPPDATA"]).name
        stem = re.escape(re.sub(r"\d+$", "", here))
        text = re.sub(rf"(<BASE[^>]*>(?:\\\\\\\\|\\\\|/|%2F|%5C)){stem}\d+(?![\w-])", lambda m: m[1] + here, text)
    if sys.platform != "win32":
        # a Windows recording's path after a native mark: off Windows its separators are "/"
        # ("2" mark: a path in a JSON text kept as a string, its separators escaped twice)
        text = re.sub(r'(<(?:BASE|REPO)2?>)((?:(?:\\\\)+[^\\"]*)+)', lambda m: m[1] + re.sub(r"(?:\\\\)+", "/", m[2]), text)
    for form, mark in _paths():
        text = text.replace(mark, form)
    text = text.replace(_VERSION, _version())
    status, reply = json.loads(_MEDIA_MARKED.sub(_unmark_media, text))
    return status, reply


# The test's Rust backend on the shared ducky.db (conftest's rust_store). A method gone from
# Python is also run there, so what Python wrote (a saved workflow, a run log) is there for
# the next call to read, as it was when Python ran it.
MIRROR: list[Any] = []
# Kept in the backend's own memory (mail bursts, the one queued pick, the settings it holds)
# or asked of the shell, not only ducky.db: running them on Rust too would count twice.
_NO_MIRROR = frozenset({"agent_send", "agent_broker_call", "queue_file_pick", "pick_workflow_files",
                        "pick_workflow_folder", "set_video_settings", "consume_pending_open_files",
                        "consume_pending_deep_links", "bridge_job_start", "bridge_job_poll",
                        "open_project_file", "open_asset_in_uefn", "open_mcp_plugins_folder"})


# a clock, or an id with an optional kind prefix (custom:<hex>, run-<uuid>)
_FRESH = re.compile(r"\d{10}(\.\d+)?|\d{4}-\d\d-\d\dT[\d:.]+(Z|[+-]\d\d:?\d\d)?|(?:[A-Za-z][\w.-]*[:/_-])?(?:[0-9a-f]{10,64}|"
                    r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})")


# clocks, ids, local ports; hex before digits, or a hash that starts with 10 digits leaves its tail
_TOKEN = re.compile(r"\d{4}-\d\d-\d\d(?:[ T]\d\d:\d\d:\d\d)?|[0-9a-f]{10,64}|\d{10,19}|(?<=127\.0\.0\.1:)\d+")


def _is_fresh(value: Any) -> bool:
    """A clock (epoch seconds or ms, ISO time) or an id made on the spot (hex, uuid)."""
    if isinstance(value, bool):
        return False
    if isinstance(value, (int, float)):
        return 1e9 < value < 1e10 or 1e12 < value < 1e13 or 1e18 < value < 1e19
    return isinstance(value, str) and bool(_FRESH.fullmatch(value))


def _fresh(golden: Any, live: Any) -> Any:
    """Python's recorded answer, with each clock or new id the mirrored call made now in
    its place: the recording's were made at recording time. Everything else stays Python's."""
    if isinstance(golden, dict) and isinstance(live, dict):
        return {k: _fresh(v, live[k]) if k in live else v for k, v in golden.items()}
    if isinstance(golden, list) and isinstance(live, list) and len(golden) == len(live):
        if not all(isinstance(row, dict) for row in golden + live):
            return [_fresh(g, v) for g, v in zip(golden, live)]
        # rows listed in fresh-id order come back in another order: pair each recorded row
        # with the live row sharing the most equal fields (ponytail: O(n^2), lists are short)
        left = list(live)
        out = []
        for row in golden:
            best = max(left, key=lambda cand: sum(cand.get(k) == v for k, v in row.items()))
            left.remove(best)
            out.append(_fresh(row, best))
        return out
    if golden != live and _is_fresh(golden) and _is_fresh(live):
        return live
    # a text holding clocks or ids (a fingerprint, a slugged URL): the live one when only they differ
    if isinstance(golden, str) and isinstance(live, str) and _TOKEN.sub("#", golden) == _TOKEN.sub("#", live):
        return live
    return golden


_SHORT_ID = re.compile(r"[0-9a-f]{4,9}")


def _short_ids(golden: Any, live: Any, out: dict[str, str]) -> None:
    """``out[golden id] = live id`` for each ``id`` field made on the spot but too short to
    look fresh by itself (a gateway account's 4-hex id)."""
    if isinstance(golden, dict) and isinstance(live, dict):
        for k, v in golden.items():
            w = live.get(k)
            if k == "id" and isinstance(v, str) and isinstance(w, str) and v != w and _SHORT_ID.fullmatch(v) and _SHORT_ID.fullmatch(w):
                out[v] = w
            else:
                _short_ids(v, w, out)
    elif isinstance(golden, list) and isinstance(live, list) and len(golden) == len(live):
        for g, v in zip(golden, live):
            _short_ids(g, v, out)


class PythonBackend:
    """Python's answer, from ``goldens/<test file>.json``: Python's own answers, recorded by a
    run with ``PARITY_RECORD=<defining module>,...`` (e.g. ``panel_api_store``). The Python
    panel is imported only to record, or for a call that has no golden yet."""

    name = "python"

    def __init__(self, test_id: str = "") -> None:
        self._panel: Any = None
        # pytest's own name for the running test, "<file>::<test> (call)", when none is given
        self.test_id = test_id or os.environ.get("PYTEST_CURRENT_TEST", "").rpartition(" ")[0]
        self._calls: dict[str, int] = {}
        self._ids: dict[str, str] = {}  # a recorded short id -> the one the mirror made now

    @property
    def api(self) -> Any:
        if self._panel is None:
            from frontend.ui_web.panel_api import PanelApi

            self._panel = PanelApi.__new__(PanelApi)  # no __init__: no plugins, models or window
            # and no pushes: a window an earlier test left open would reach __init__'s push lock
            self._panel._all_windows = lambda: []
        return self._panel

    def call(self, method: str, *args: Any) -> Answer:
        self._calls[method] = self._calls.get(method, 0) + 1
        key = f"{method}#{self._calls[method]}"
        # recording: Python answers live, except a method it no longer has
        recording = bool(os.environ.get("PARITY_RECORD")) and bool(self.test_id)
        live = recording and getattr(type(self.api), method, None) is not None
        # PARITY_RECORD=<this test file> records a method Python no longer has again, from Rust
        # (below): its old golden is not replayed, or it could never be refreshed.
        again = recording and not live and bool(MIRROR) and _golden_file(self.test_id)[0].name.split(".")[0] in os.environ["PARITY_RECORD"].split(",")
        if not live and not again and (golden := _replay(self.test_id, key, missing_ok=True)) is not None:
            if MIRROR and method not in _NO_MIRROR:
                live = list(MIRROR[-1].call(method, *args))
                _short_ids(list(golden), live, self._ids)
                text = json.dumps(list(golden))
                for old, new in self._ids.items():
                    text = text.replace(f'"{old}"', f'"{new}"')
                status, reply = _fresh(json.loads(text), live)
                return status, reply
            return golden
        import inspect

        from frontend.duckyos_account import call_panel_method

        fn = getattr(type(self.api), method, None)
        record = os.environ.get("PARITY_RECORD", "").split(",")
        if fn is None:
            # Python's body is gone: PARITY_RECORD=<this test file> records Rust's answer as the golden
            if recording and MIRROR and _golden_file(self.test_id)[0].name.split(".")[0] in record:
                answer = MIRROR[-1].call(method, *args)
                _record(self.test_id, key, answer)
                return answer
            return 404, {"ok": False, "error": "method not allowed"}  # PanelApi's answer to a name it lacks
        try:
            answer = 200, {"ok": True, "result": call_panel_method(self.api, method, list(args))}
        except AttributeError:
            answer = 404, {"ok": False, "error": "method not allowed"}
        except Exception as exc:  # noqa: BLE001 -- a refusal is an answer too
            answer = 200, {"ok": False, "error": str(exc)}
        if recording and inspect.unwrap(fn).__module__.rpartition(".")[2] in record:
            _record(self.test_id, key, answer)
        return answer

    def after(self, method: str, read: Any) -> Any:
        """``read()`` of what Python's last ``method`` call left behind (rows, files), or its
        golden when one was recorded."""
        self._calls[f"{method}:after"] = n = self._calls.get(f"{method}:after", 0) + 1
        key = f"{method}:after#{n}"
        recording = bool(os.environ.get("PARITY_RECORD")) and bool(self.test_id)
        live = recording and getattr(type(self.api), method, None) is not None
        if not live and (golden := _replay(self.test_id, key, missing_ok=True)) is not None:
            return golden[1]
        value = read()
        if live:
            _record(self.test_id, key, (0, value))
        return value

    def old(self, name: str, read: Any = None) -> Any:
        """What a Python function that is gone from the app answered in this test: its golden.
        ``read()`` asks the function while it is still there (``PARITY_RECORD`` records it)."""
        self._calls[f"{name}:old"] = n = self._calls.get(f"{name}:old", 0) + 1
        if read is not None and os.environ.get("PARITY_RECORD"):
            _record(self.test_id, f"{name}:old#{n}", (0, read()))
        answer = _replay(self.test_id, f"{name}:old#{n}")
        assert answer is not None
        return answer[1]


class RustBackend:
    name = "rust"

    def __init__(self, exe: Path) -> None:
        # the folder Python's goldens were recorded in: a relative path resolves the same
        self.proc = subprocess.Popen([str(exe)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                                     encoding="utf-8", errors="replace", cwd=_REPO / "ducky_app")
        assert self.proc.stdout is not None
        hello = json.loads(self.proc.stdout.readline())
        # a test backend never publishes /mcp: its hello hands over the token /mcp asks for
        self.origin, self.mcp_token = hello["origin"], hello.get("mcp_token", "")
        # Kept-alive connections. urllib opened one per call and closed it, and the backend's
        # side of each sat in TIME_WAIT: thousands a parity run, until Windows refused a new
        # loopback connect with WinError 10048 (Dec 2026, a run beside an Android build).
        self._http = urllib3.connection_from_url(self.origin, timeout=30, retries=False)

    def request(self, path: str, body: Any = None) -> Answer:
        # The local secret of the Ducky under test (this run's isolated app data), when written.
        from backend.uefn_plugins.plugin_host.events import local_secret_headers

        data = None if body is None else json.dumps(body).encode()
        resp = self._http.request("GET" if data is None else "POST", path, body=data,
                                  headers={"Content-Type": "application/json", **local_secret_headers()})
        if 200 <= resp.status < 300:
            return resp.status, json.loads(resp.data or b"null")
        try:
            return resp.status, json.loads(resp.data)
        except ValueError:
            return resp.status, resp.data.decode(errors="replace")

    def call(self, method: str, *args: Any) -> Answer:
        return self.request(f"/__panel_api/{method}", {"args": list(args)})

    def serves(self, method: str) -> bool:
        """Whether the page's own route answers ``method``, asked without running it: a body
        that is no JSON is a 400 there, and a 404 for a name it lacks. The shipped app answers
        this too, which has no ``/__rs`` test probes."""
        from backend.uefn_plugins.plugin_host.events import local_secret_headers

        resp = self._http.request("POST", f"/__panel_api/{method}", body=b"no json",
                                  headers={"Content-Type": "application/json", **local_secret_headers()})
        assert resp.status in (400, 404), (method, resp.status, resp.data[:300])
        return resp.status == 400

    def store(self, repo: str, function: str, **args: Any) -> Any:
        """One repo function of the Rust store (``/__rs/store/<repo>/<function>``)."""
        status, reply = self.request(f"/__rs/store/{repo}/{function}", args)
        assert status == 200 and reply.get("ok") is True, f"{repo}.{function}{args}: {status} {reply}"
        return reply["result"]

    def close(self) -> None:
        self._http.close()  # no kept-alive connection outlives the backend
        if self.proc.stdin is not None:
            self.proc.stdin.close()  # the backend's signal to quit
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:  # a slow CI runner still stopping its terminals
            self.proc.kill()
            self.proc.wait(timeout=10)
        if self.proc.stdout is not None:
            self.proc.stdout.close()


def wait_for_boot_record() -> None:
    """Until the backend's start is done with ``crash/boot.json``. It writes it three times in the
    background: its record, the "hello" stage, the first heartbeat (the next beat is 30 s off)."""
    from frontend import appdata_maintenance

    boot = appdata_maintenance.default_app_data_dir() / "crash" / "boot.json"
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        try:
            if '"heartbeat"' in boot.read_text(encoding="utf-8"):
                return
        except OSError:  # not written yet, or being swapped in
            pass
        time.sleep(0.05)


def callers(rust_store: Any, repo: str, module: Any) -> tuple[Any, Any]:
    """``(python, rust)``: each a ``call(function, **args)`` on one repo module."""
    return (lambda function, **args: getattr(module, function)(**args)), (
        lambda function, **args: rust_store.store(repo, function, **args)
    )


def plain(value: Any) -> Any:
    """A Python result as it looks after JSON: tuples are lists, sets are sorted lists."""
    return json.loads(json.dumps(value, default=sorted))


def _without(answer: Answer, ignore: tuple[str, ...]) -> Answer:
    status, reply = answer
    result = reply.get("result") if isinstance(reply, dict) else None
    if ignore and isinstance(result, dict):
        reply = {**reply, "result": {k: v for k, v in result.items() if k not in ignore}}
    return status, reply


def check_same(python: Any, rust: Any, method: str, *args: Any, ignore: tuple[str, ...] = ()) -> Answer:
    """Both backends' answers to one call, equal but for ``ignore`` (top-level result keys
    that differ by nature: timestamps, ids). Returns the Python answer."""
    theirs = _without(python.call(method, *args), ignore)
    ours = _without(rust.call(method, *args), ignore)
    assert ours == theirs, f"{method}{args}: rust {ours} != python {theirs}"
    return theirs
