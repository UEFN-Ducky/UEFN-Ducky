"""Crash reports and the page's own error reports: both backends scrub the same text to
the same result, list, send and delete the same report files, and keep the same rows for
what the page reports. Reports go to a fake site on this PC; nothing reaches the real one."""

from __future__ import annotations

import json
import os
import shutil
import time
from pathlib import Path
from typing import Any

import pytest

from .parity_harness import plain

ROUTE = "/api/v1/plugins/custom-forms/collect/submit"
_LOGIN = {
    "email": "ducky@example.com", "device_key": "device-token-1", "device_key_id": "key-mine",
    "session_name": "duckyos_session_x", "session_value": "sess-1", "csrf_name": "duckyos_csrf_x", "csrf_value": "csrf-1",
}  # fmt: skip
_SECRETS = ("device-token-1", "sess-1", "csrf-1", "ducky@example.com")
QUEUE = "usage_queue"

# Text with each thing a report must never carry, and text that only looks like it.
_TEXTS = (
    "",
    "nothing personal here",
    "{home}\\Documents\\island.verse and {home_slashes}/x and {home_doubled}\\\\y",
    "{HOME_UPPER}\\Desktop",
    r"Plugin failed for someone@example.com at C:\Users\otherperson\Desktop\a.glb",
    r"c:/users/Other.Person/x D:\\Users\\bob\\y C:\Users\Public\z C:\Users\Default\z C:\Users\Defaults\z C:\Users\public2",
    'File "/home/alice/app.py", line 3 and /Users/pat/Library/x, /home/default/x, see https://example.com/home/page',
    "Authorization: Bearer abcdefghijklmnop and Basic dXNlcjpwYXNz and token ghp_BBBBBBBBBBBBBBBBBBBBBBBB",
    'api_key=supersecretvalue password: hunter22 {"client_secret": "abc123def"} PWD=x1 Cookie: sid=abcdef; token = "tok_12345"',
    "url=https://bob:pw123@host.example/x?X-Amz-Signature=deadbeef&size=3&code=abc#frag ftp://u:p@h/",
    "sk-proj-AAAAAAAAAAAAAAAAAAAA sk-ant-short sk_live_0123456789abcdef0123 github_pat_0123456789abcdefghij_x xoxb-123456789012-abc",
    "AKIAABCDEFGHIJKLMNOP AKIAABCDEFGHIJKLMNOPQ AIzaSyA0123456789abcdefghijklmnopqrstuv xai-abcdefghij0123456789",
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
    "from 203.0.113.7 via 127.0.0.1:4199, 0.0.0.0, 10.0.26300, 999.1.1.1, 1.2.3.4.5, 127.0.0.1.5 and 192.168.1.255",
    "UEFN Ducky 1.2.357 on Windows 10.0.26300",
    "[2026-10-09 10:00:00] (agent) max_tokens: 4096, tokens used 1200",
    "Ünïcödé someone@exämple.com at C:\\Users\\Zoë\\x — /home/josé/y",
    "line one\nC:\\Users\\bob\nsecret=abc\tnext\r\npassword=\n",
    "a@b.co " * 400 + "10.9.8.7 " * 400,
)
_ERRORS = (
    "", "all fine", "Timed out waiting for listener idle", "HTTP 503 overloaded", "[WinError 10013] forbidden", "session is closed",
    "Connection refused", "429 Too Many Requests", "401 Unauthorized", "prompt is too long", "image exceeds the size", "400 bad request",
    "502 Bad Gateway", "MemoryError", "Permission denied", "No such file", "tools didn't connect", "process exited", "Traceback (most recent call last)",
    "TIMEOUT", "İstanbul offline",
)  # fmt: skip
_SOURCES = ("", "ui", "  UI: Chat  load ", "MCP-bridge", "verse_lsp", "py.ValueError", "__", "a__b", "x" * 80, "Übung macht", "plugin/store.install")


def _home_spellings() -> dict[str, str]:
    home = str(Path.home())
    return {"home": home, "home_slashes": home.replace("\\", "/"), "home_doubled": home.replace("\\", "\\\\"), "HOME_UPPER": home.upper()}


def test_text_is_scrubbed_and_named_the_same(rust_store) -> None:
    from backend.util.privacy import scrub
    from frontend import usage_events

    def ours(what: str, text: str) -> Any:
        status, answer = rust_store.request(f"/__rs/reports/{what}", {"text": text})
        assert status == 200, answer
        return answer

    home = _home_spellings()
    for raw in _TEXTS:
        text = raw.format(**home) if "{home" in raw or "{HOME" in raw else raw
        assert ours("scrub", text) == scrub(text), text
    out = scrub(" ".join((_TEXTS[2].format(**home), _TEXTS[4], _TEXTS[6], _TEXTS[8])))
    for gone in (home["home"], "someone@example.com", "otherperson", "alice", "pat", "supersecretvalue", "hunter22", "abc123def"):
        assert gone not in out, gone
    for text in _ERRORS:
        assert ours("kind", text) == usage_events.kind_of(text), text
    for text in _SOURCES:
        assert ours("where", text) == usage_events.where_of(text), text
        assert ours("code", text) == usage_events.code_of(text), text


_REPORT = {"message": "UEFN Ducky closed by itself", "app_version": "1.2.3", "error_log": "Why: it ran out of memory\nNo crash trace"}
_FILES = {
    "kept-20261101-101010.json": json.dumps(_REPORT),
    "sent-20261102-090000.json": json.dumps({"message": "Sent before", "error_log": "x"}),
    "kept-20261103-000000-2.json": json.dumps({"message": "Zoë — ünïcödé", "app_version": 7, "error_log": ""}),
    "kept-20261103-000000.json": json.dumps({"error_log": "only a log"}),
    "kept-20261104-000000.json": "[1, 2]",
    "kept-20261105-000000.json": "not json",
    "sent-20261101-101010.json": "{}",
    # Not reports.
    "kept-2026110-101010.json": "{}", "held-20261101-101010.json": "{}", "kept-20261101-101010.txt": "{}", "boot.json": "{}",
    "kept-20261101-101010-.json": "{}", "xkept-20261101-101010.json": "{}",
}  # fmt: skip


@pytest.fixture
def crash(fake, rust_store, python, login, monkeypatch, tmp_path):
    """``crash.folder`` holds the report files; ``crash.fill()`` puts ``_FILES`` back;
    ``crash.names()`` lists it; ``crash.calls`` are the two backends."""
    from frontend import boot_report

    monkeypatch.setattr(boot_report, "COLLECT_URL", fake.url + ROUTE)  # Rust sends to the signed-in fake site
    login({"base_url": fake.url + "/", **_LOGIN})

    class Crash:
        folder = boot_report._dir()
        calls = (python.call, rust_store.call)
        site = fake

        @classmethod
        def fill(cls) -> None:
            cls.folder.mkdir(parents=True, exist_ok=True)
            for old in cls.files():
                old.unlink(missing_ok=True)
            for n, (name, text) in enumerate(_FILES.items()):
                (cls.folder / name).write_text(text, encoding="utf-8")
                os.utime(cls.folder / name, (1_795_000_000.123456 + n, 1_795_000_000.123456 + n))

        @classmethod
        def files(cls) -> list[Path]:
            # A dot-name is a write in flight: boot.json's heartbeat writes a temp copy beside it
            # and renames it, at any moment. Under -n auto it was listed, or gone before unlink.
            # The memory history's folder comes with a heartbeat too and is no report.
            return [path for path in cls.folder.iterdir() if not path.name.startswith(".") and path.name != "memory"]

        @classmethod
        def names(cls) -> list[str]:
            return sorted(path.name for path in cls.files())

    assert tmp_path in Crash.folder.parents
    return Crash


def test_reports_are_listed_the_same(crash) -> None:
    crash.fill()
    theirs, ours = (plain(call("crash_reports")) for call in crash.calls)
    assert ours == theirs
    reports = theirs[1]["result"]["reports"]
    assert [row["id"] for row in reports][:3] == ["kept-20261105-000000", "kept-20261104-000000", "kept-20261103-000000-2"]
    assert len(reports) == 7 and all(row["at"] > 1_795_000_000 for row in reports)
    by_id = {row["id"]: row for row in reports}
    assert by_id["kept-20261101-101010"] == {
        "id": "kept-20261101-101010", "sent": False, "at": by_id["kept-20261101-101010"]["at"], "message": "UEFN Ducky closed by itself",
        "text": "UEFN Ducky closed by itself\n\nApp 1.2.3\n\nWhy: it ran out of memory\nNo crash trace",
    }  # fmt: skip
    assert by_id["sent-20261102-090000"]["sent"] is True and by_id["sent-20261102-090000"]["text"] == "Sent before\n\nApp ?\n\nx"
    assert by_id["kept-20261103-000000-2"]["text"] == "Zoë — ünïcödé\n\nApp 7"
    assert by_id["kept-20261105-000000"]["text"] == by_id["kept-20261104-000000"]["text"] == "App ?"
    # No folder yet: no reports (a heartbeat may put boot.json back meanwhile; it is no report).
    shutil.rmtree(crash.folder, ignore_errors=True)
    assert [plain(call("crash_reports")) for call in crash.calls] == [[200, {"ok": True, "result": {"reports": []}}]] * 2


def test_a_kept_report_is_sent_once_and_any_report_is_deleted(crash) -> None:
    steps = [
        ("crash_report_send", "kept-20261101-101010"), ("crash_report_send", "kept-20261101-101010"), ("crash_report_send", "sent-20261102-090000"),
        ("crash_report_send", "kept-20261103-000000-2"), ("crash_report_send", "kept-20261105-000000"), ("crash_report_send", "kept-20991231-000000"),
        ("crash_report_send", "../boot"), ("crash_report_send", "boot"), ("crash_report_send", ""), ("crash_report_send", None), ("crash_report_send",),
        ("crash_report_send", 5), ("crash_report_send", "kept-20261104-000000\n"),
        ("crash_report_delete", "sent-20261101-101010"), ("crash_report_delete", "sent-20261101-101010"), ("crash_report_delete", "kept-20261104-000000"),
        ("crash_report_delete", "boot"), ("crash_report_delete", "..\\boot"), ("crash_report_delete", ""), ("crash_report_delete",),
        ("crash_report_delete", "KEPT-20261103-000000"),
    ]  # fmt: skip
    seen = []
    for call in crash.calls:
        crash.fill()
        crash.site.calls.clear()
        answers = [plain(call(*step)) for step in steps]
        sent = [{**row, "headers": {name: value for name, value in row["headers"].items() if name != "accept"}} for row in crash.site.calls]
        seen.append((answers, sent, crash.names()))
    theirs, ours = seen
    for name, mine, yours in zip(("answers", "what the site got", "files left"), ours, theirs):
        assert mine == yours, f"{name}:\n rust   {mine}\n python {yours}"
    answers, sent, left = theirs
    refused = {"ok": False, "error": "Couldn't send the report. Check your connection and try again."}
    said = [answer[1]["result"] for answer in answers]
    assert said[:5] == [{"ok": True}, refused, refused, {"ok": True}, {"ok": True}] and all(answer == refused for answer in said[5:13])
    assert said[13:] == [{"ok": True}, {"ok": False}, {"ok": True}] + [{"ok": False}] * 5
    # The file's own JSON, to the form, as nobody: no key and no cookie of the account.
    assert [row["path"] for row in sent] == [ROUTE] * 3 and sent[0]["body"] == _REPORT and sent[2]["body"] == {}
    assert sent[1]["body"] == {"message": "Zoë — ünïcödé", "app_version": 7, "error_log": ""}
    assert set(sent[0]["headers"]) == {"origin", "user-agent", "content-type"} and sent[0]["headers"]["origin"] == "https://uefnducky.org"
    assert sent[0]["headers"]["user-agent"].startswith("UEFN-Ducky/") and not any(secret in json.dumps(sent) for secret in _SECRETS)
    assert "sent-20261101-101010.json" not in left and "kept-20261104-000000.json" not in left and "boot.json" in left
    assert {"sent-20261103-000000-2.json", "sent-20261105-000000.json", "kept-20261103-000000.json"} <= set(left)

    # A site that says no, or is away: the report stays kept.
    for status in (500, 404, 302):
        crash.site.says({}, status=status, path=ROUTE)
        for call in crash.calls:
            crash.fill()
            assert plain(call("crash_report_send", "kept-20261101-101010")) == [200, {"ok": True, "result": refused}], status
            assert "kept-20261101-101010.json" in crash.names()


@pytest.fixture
def page(rust_store, python, monkeypatch):
    """``page.each(steps)``: the steps run by each backend from an empty log; per backend the
    answers, the rows kept per kind (without their times) and the usage events queued."""
    from backend.store.repos import events, settings
    from frontend import usage_stats

    monkeypatch.setattr(usage_stats, "_enabled_cache", None)

    def bare(row: dict) -> dict:
        row = {name: value for name, value in row.items() if name != "ts"}
        if isinstance(row.get("payload"), dict):
            row["payload"] = {name: value for name, value in row["payload"].items() if name != "ts"}
        return row

    class Page:
        @staticmethod
        def each(steps: list, on: bool = True) -> tuple[list, dict, list]:
            seen = []
            for call in (python.call, rust_store.call):
                settings.replace_all({} if on else {"usage_stats": False}, {})
                usage_stats._enabled_cache = None
                usage_stats.clear_queue()
                for kind in ("error", "ui_crash"):
                    events.clear(kind)
                answers = [plain(call(*step)) for step in steps]
                usage_stats.queued()  # the rows Python queued reach the table
                rows = {kind: [bare(row) for row in events.newest(kind, limit=100)] for kind in ("error", "ui_crash")}
                queued = [(row["payload"]["name"], row["payload"]["props"]) for row in events.oldest(QUEUE, limit=100)]
                seen.append((answers, rows, queued))
            theirs, ours = seen
            for name, mine, yours in zip(("answers", "rows", "usage events"), ours, theirs):
                assert mine == yours, f"{name}:\n rust   {mine}\n python {yours}"
            return theirs

    return Page


def test_the_pages_error_is_one_scrubbed_line(page) -> None:
    home = str(Path.home())
    steps = [
        ("report_ui_error", "UI: Chat!", f"  could not load {home}\\x for someone@example.com, token=abcdef  "),
        ("report_ui_error", "UI: Chat!", f"could not load {home}\\x for someone@example.com, token=abcdef"),  # the same line again
        ("report_ui_error", "", "Timed out waiting for the chat"), ("report_ui_error", None, "x"), ("report_ui_error", "!!!", "y"),
        ("report_ui_error", "S" * 40, "z" * 3000), ("report_ui_error", "plugin_store", "   "), ("report_ui_error", "ui", ""), ("report_ui_error", "ui", None),
        ("report_ui_error",), ("report_ui_error", 7, 404), ("report_ui_error", "ui", "x"),
    ]  # fmt: skip
    answers, rows, queued = page.each(steps)
    assert [answer[1]["result"]["ok"] for answer in answers] == [True, True, True, True, True, True, False, False, False, False, True, True]
    errors = rows["error"][::-1]
    assert errors[0] == {"source": "uichat", "message": "could not load ~\\x for [email], token=[redacted]"}
    assert [row["source"] for row in errors] == ["uichat", "ui", "ui", "ui", "s" * 32, "7", "ui"]
    assert errors[4]["message"] == "z" * 1000 and errors[5]["message"] == "404" and home not in json.dumps(rows)
    # Counted every time, the repeated line too; only words leave.
    assert len(queued) == 8 and queued[0][0] == "error.code" and queued[0][1]["code"] == "uichat" and queued[0][1]["where"] == "ui"
    assert queued[2][1]["kind"] == "timeout" and all("message" not in props for _name, props in queued)
    # Stats off: the line is still kept, nothing is counted.
    _answers, rows, queued = page.each(steps[:1], on=False)
    assert len(rows["error"]) == 1 and queued == []


def test_a_page_crash_is_kept_scrubbed(page) -> None:
    home = str(Path.home())
    crash = {
        "label": "Chat panel", "message": f"Cannot read {home}\\a.json (password=hunter22)", "stack": "at f (C:\\Users\\bob\\x.js:1)\n" * 400,
        "componentStack": "in Chat\n" * 2000, "appVersion": "9.9.9", "pluginId": "p" * 200, "surface": "S" * 200, "faultKind": "Render Error!" * 5,
        "faultAction": "reload", "extra": "dropped",
    }  # fmt: skip
    steps = [
        ("report_ui_crash", crash), ("report_ui_crash", {}), ("report_ui_crash",), ("report_ui_crash", None), ("report_ui_crash", "text"),
        ("report_ui_crash", {"label": "Only a label", "message": 5, "stack": None, "appVersion": 0}),
        ("report_ui_crash", {"surface": "plugin-panel", "label": "x", "message": "Zoë — ünïcödé"}),
    ]  # fmt: skip
    answers, rows, queued = page.each(steps)
    assert all(answer == [200, {"ok": True, "result": {"ok": True, "path": "ducky.db:events/ui_crash"}}] for answer in answers)
    first = rows["ui_crash"][-1]
    assert first["source"] == "S" * 128 and first["message"] == "Cannot read ~\\a.json (password=[redacted])"
    payload = first["payload"]
    assert list(payload) == ["version", "label", "message", "stack", "componentStack", "appVersion", "pluginId", "surface", "faultKind", "faultAction"]
    assert len(payload["stack"]) == 8000 and "bob" not in payload["stack"] and len(payload["componentStack"]) == 8000
    assert (payload["appVersion"], len(payload["pluginId"]), len(payload["faultKind"]), payload["faultAction"]) == ("9.9.9", 128, 32, "reload")
    assert [row["source"] for row in rows["ui_crash"][::-1]] == ["S" * 128, "", "", "", "", "Only a label", "plugin-panel"]
    assert rows["ui_crash"][0]["message"] == "Zoë — ünïcödé" and rows["ui_crash"][1]["payload"]["message"] == "5"
    assert [name for name, _props in queued] == ["ui.crash"] * 7 and queued[1][1] == {"code": "boundary"} and queued[6][1] == {"code": "plugin-panel"}


_STACK = "Thread 0x0000{n} (most recent call first):\n" + '  File "C:\\\\app\\\\mod{n}.py", line {n} in f{n}\n' * 30
_NATIVE = (
    "Windows fatal exception: access violation\n\nCurrent thread 0x01 (most recent call first):\n  File \"a.py\", line 1 in x\n\n"
    + "Windows fatal exception: code 0xc0000005\n\n"
    + "\n\n".join(_STACK.format(n=n) for n in range(2, 9))
    + "\n\nCurrent thread 0x09 (most recent call first):\n  File \"crash.py\", line 9 in boom\n  File \"run.py\", line 2 in go\n\n"
    + "Thread 0x10 (most recent call first):\n  File \"main.py\", line 1 in <module>\n"
)
_BEAT = {"at": 1_795_000_100, "free_gb": 0.4, "total_gb": 16, "commit_gb": 30, "commit_limit_gb": 32, "app_gb": 1.25, "webview_gb": 2.5,
         "agents": 3, "agents_n": 5, "agents_mb": 3000, "threads": 120, "top_other": [["C:\\Users\\bob\\game.exe", 9000], ["chrome", 700], "bad"]}  # fmt: skip
_PREVIOUS = {
    "version": "1.2.3", "started": 1_795_000_000.5, "pid": 4242, "os": "Windows 11", "python": "3.12.1", "state": "ok",
    "stages": [["launch", 0.0], ["window", 1.25], ["bad"], "x", ["api", "2.35"]],
}  # fmt: skip
_LAUNCHER = {"exit_code": 0, "exit_reason": "endsession", "started": 1_795_000_000, "backend_pid": 4242, "stages": [["hello", 0.5]], "error": "e" * 900}


def _boot_cases() -> list[dict]:
    p = _PREVIOUS
    return [
        {"previous": {}}, {"previous": {**p, "state": "closed"}}, {"previous": {**p, "state": "closed"}, "native": _NATIVE},
        {"previous": p}, {"previous": p, "restarted": True}, {"previous": {**p, "launcher": _LAUNCHER}},
        {"previous": {**p, "launcher": {**_LAUNCHER, "exit_reason": "window"}}},
        {"previous": {**p, "launcher": {**_LAUNCHER, "backend_pid": 1}}},
        {"previous": {**p, "launcher": _LAUNCHER, "launcher_carried": 1_795_000_000}},
        {"previous": {**p, "launcher": _LAUNCHER}, "dumps": [{"name": "a.dmp", "at": 1_795_000_200, "summary": "access violation", "cause": "WebView2"}]},
        {"previous": {**p, "state": "starting"}}, {"previous": {**p, "state": "fatal", "error": "Boom at C:\\Users\\bob\\x"}},
        {"previous": {**p, "state": "stuck", "reported": True}}, {"previous": {**p, "state": "stuck"}, "native": "  "},
        {"previous": {**p, "managed_error": "System.Exception: x", "permissions": {"mic": "granted", "screen": "no", "automation": "denied"}}},
        {"previous": {**p, "heartbeat": _BEAT}, "ended": 1_795_000_130.4}, {"previous": {**p, "heartbeat": _BEAT}},
        {"previous": {**p, "heartbeat": {"at": 1_795_000_100}, "beats": [{"at": 1_795_000_000, "app_gb": 1, "free_gb": 8}, {"at": 1_795_000_150, "app_gb": 2.5, "free_gb": 6}]}},
        {"previous": {**p, "beats": [{"at": 1}, {"at": 0}, "x"]}}, {"previous": {**p, "started": 0, "stages": None, "version": None}},
        {"previous": p, "native": _NATIVE}, {"previous": {**p, "state": "launching"}, "native": "Fatal Python error: Aborted\n\nThread 0x01:\n  in x"},
        {"previous": p, "native": "x" * 6000}, {"previous": p, "dumps": [{"name": f"d{n}.dmp", "summary": f"s{n}"} for n in range(5)]},
        {"previous": {**p, "launcher": {"exit_code": 3, "exit_reason": "killed"}, "error": "Zoë someone@example.com ünïcödé" * 400}},
    ]  # fmt: skip


def test_a_crash_report_is_built_the_same(rust_store) -> None:
    from frontend import boot_report

    loading = boot_report._dir().parent / "uefn_plugins" / ".loading"
    loading.mkdir(parents=True, exist_ok=True)
    (loading / "store-thing.4242.json").write_text(json.dumps({"plugin": "store-thing", "version": "1.0"}), encoding="utf-8")
    (loading / "other.4243.json").write_text(json.dumps({"plugin": "other"}), encoding="utf-8")

    def ours(what: str, case: dict) -> Any:
        status, answer = rust_store.request(f"/__rs/reports/{what}", {"text": json.dumps(case)})
        assert status == 200, answer
        return answer

    built = []
    for case in _boot_cases():
        args = {"restarted": case.get("restarted", False), "dumps": case.get("dumps", []), "ended": case.get("ended")}
        theirs = boot_report.build_report(case["previous"], case.get("native", ""), **args)
        assert ours("boot_report", case) == theirs, case
        assert ours("ended_on_purpose", case) == boot_report.ended_on_purpose(case["previous"], restarted=args["restarted"], dumps=args["dumps"]), case
        built.append(theirs)
    assert built[0] is None and built[1] is None and built[4] is None and built[5] is None and built[3]["source"] == "crash"
    assert "Loading when it closed: store-thing 1.0" in built[3]["error_log"] and "bob" not in json.dumps(built)
    for native, limit in ((_NATIVE, 5000), (_NATIVE, 1500), (_NATIVE, 300), ("", 5000), ("plain text", 5000), ("Windows fatal exception: x", 10)):
        assert ours("trim_native", {"native": native, "limit": limit}) == boot_report.trim_native(native, limit), (native[:40], limit)


@pytest.fixture
def logs(rust_store, python):
    """``logs.each(fill, steps)``: per backend from no rows, ``fill(folder)`` lays the files
    out, then the steps run; per backend the answers, the rows per kind and the files left."""
    from backend.store.importers import phase1
    from backend.store.repos import events
    from frontend import error_log

    from .test_store_account_rows import _meta, _sql

    folder = error_log._path("errors.jsonl").parent
    kinds = ("error", "activity", "agent_crash", "verse_stat")

    def files() -> dict:
        found = {path.relative_to(folder).as_posix(): path.read_text(encoding="utf-8") for path in folder.rglob("*.jsonl")}
        # The sandbox's job journal shares the folder and is no log: the running Rust backend
        # makes it whenever its job list is first read, in either half of the comparison.
        found.pop("sandbox-operations.jsonl", None)
        # Nor is the crash report's memory history: a heartbeat adds to it whenever one is due.
        return {name: text for name, text in sorted(found.items()) if not name.startswith("crash/memory/")}

    class Logs:
        @staticmethod
        def each(fill, steps: list, imported: bool = True) -> tuple:
            seen = []
            for call in (python.call, rust_store.call):
                for kind in kinds:
                    events.clear(kind)
                for path in folder.rglob("*.jsonl"):
                    path.unlink()
                if imported:
                    _sql("INSERT OR REPLACE INTO meta(key, value, updated) VALUES ('imported:logs', '{}', 0)")
                else:
                    _sql("DELETE FROM meta WHERE key='imported:logs'")
                phase1.reset_for_tests()
                fill(folder)
                answers = [plain(call(*step)) for step in steps]
                rows = {kind: events.newest(kind, limit=100) for kind in kinds}
                seen.append((answers, rows, files(), _meta("imported:logs")))
            theirs, ours = seen
            for name, mine, yours in zip(("answers", "rows", "files", "import report"), ours, theirs):
                assert mine == yours, f"{name}:\n rust   {mine}\n python {yours}"
            return theirs

    return Logs


def _jsonl(*rows: Any) -> str:
    return "".join((row if isinstance(row, str) else json.dumps(row)) + "\n" for row in rows)


def test_the_error_log_reads_folds_and_clears_the_same(logs) -> None:
    home = str(Path.home())
    at = int(time.time()) - 600 + 0.75  # inside the 24 h the reads keep

    def fill(folder: Path) -> None:
        folder.mkdir(parents=True, exist_ok=True)
        listener = [
            {"ts": at, "source": "listener", "message": f"failed in {home}\\x for someone@example.com"},
            {"ts": at + 1, "source": "listener", "message": ""}, "not json", "", "[1]", {"ts": at + 2, "message": 404},
            {"ts": at + 3, "source": None, "message": "Zoë ünïcödé"},
        ]  # fmt: skip
        (folder / "errors.jsonl").write_text(_jsonl(*listener), encoding="utf-8")
        (folder / "activity.jsonl").write_text(_jsonl({"ts": at, "source": "panel", "message": "opened"}), encoding="utf-8")

    steps = [("get_log_counts",), ("get_errors",), ("get_log",), ("get_errors",), ("clear_errors",), ("get_log_counts",), ("clear_log",), ("get_log",)]
    answers, rows, files, _report = logs.each(fill, steps)
    said = [answer[1]["result"] for answer in answers]
    assert said[0] == {"errors": 3, "log": 1} and said[4] == [] and said[5] == {"errors": 0, "log": 1} and said[7] == []
    assert len(said[1]) == 3 and said[1][0].endswith(" Zoë ünïcödé") and said[1][1].endswith(" 404")
    assert said[1][2].startswith("[") and "(listener) failed in ~\\x for [email]" in said[1][2] and home not in json.dumps(said)
    assert said[2] == [said[2][0]] and said[2][0].endswith("(panel) opened") and said[3] == said[1]
    assert rows["error"] == rows["activity"] == [] and files == {"activity.jsonl": "", "errors.jsonl": ""}


def test_the_old_log_files_are_imported_once_the_same(logs) -> None:
    recent = int(time.time()) - 60  # inside the 24 h the reads keep

    def fill(folder: Path) -> None:
        folder.mkdir(parents=True, exist_ok=True)
        (folder / "errors.jsonl").write_text(_jsonl({"ts": recent, "source": "old", "message": "kept from before"}, "bad", {"message": "no time"}), encoding="utf-8")
        (folder / "activity.jsonl").write_text(_jsonl({"ts": 6, "source": "panel", "message": "opened"}), encoding="utf-8")
        (folder / "agent_crashes.jsonl").write_text(_jsonl({"ts": 7, "agent": "claude", "code": 3}, {"x": 1}), encoding="utf-8")
        legacy = folder / "legacy" / "logs"
        legacy.mkdir(parents=True, exist_ok=True)
        (legacy / "agent_crashes.jsonl").write_text("an older copy\n", encoding="utf-8")

    _answers, rows, files, report = logs.each(fill, [("get_log_counts",), ("get_log_counts",)], imported=False)
    assert json.loads(report) == {"error": 2, "activity": 1, "agent_crash": 2}  # a line that is not JSON is skipped
    # A row with no time is stored at 0 and goes with the read's 24 h trim.
    assert [row["message"] for row in rows["error"]] == ["kept from before"] and rows["agent_crash"][1]["payload"] == {"x": 1}
    assert sorted(files) == ["legacy/logs/activity.jsonl", "legacy/logs/agent_crashes.jsonl", "legacy/logs/errors.jsonl"]
    assert files["legacy/logs/agent_crashes.jsonl"].startswith('{"ts": 7')


def _dump(code: int | None = None, params: tuple = (), ptype: str | None = None, modules: tuple = (("C:\\x\\KERNELBASE.dll", 0x7FF0_0000, 0x10000),),
          address: int = 0x7FF0_1234) -> bytes:
    """A minidump laid out as Windows and Crashpad write one: modules, an exception, Crashpad's annotations."""
    import struct

    blob = bytearray(8192)
    tail = [512]

    def put(raw: bytes) -> int:
        at = tail[0]
        blob[at : at + len(raw)] = raw
        tail[0] += (len(raw) + 7) & ~7
        return at

    def text(value: str, encoding: str) -> bytes:
        raw = value.encode(encoding)
        return struct.pack("<I", len(raw)) + raw

    streams = []
    names = [put(text(name, "utf-16-le")) for name, _base, _size in modules]
    rows = b"".join(struct.pack("<QIIII", base, size, 0, 0, name) + bytes(108 - 24) for (_n, base, size), name in zip(modules, names))
    streams.append((4, put(struct.pack("<I", len(modules)) + rows)))
    if code is not None:
        exc = struct.pack("<IIIIQQII", 1, 0, code, 0, 0, address, len(params), 0) + b"".join(struct.pack("<Q", p) for p in params)
        streams.append((6, put(exc)))
    if ptype is not None:
        pair = put(struct.pack("<III", 1, put(text("ptype", "utf-8")), put(text(ptype, "utf-8"))))
        streams.append((0x43500001, put(struct.pack("<I", 1) + bytes(32) + struct.pack("<IIII", 8, pair, 0, 0))))
    blob[:32] = struct.pack("<4sIIIIIQ", b"MDMP", 0, len(streams), 32, 0, 0, 0)
    for i, (kind, rva) in enumerate(streams):
        blob[32 + 12 * i : 44 + 12 * i] = struct.pack("<III", kind, 0, rva)
    return bytes(blob[: tail[0]])


_SIGNAL = json.dumps({"code": 11, "signal": "SIGSEGV", "module": "libwebkit2gtk.so", "process": "WebKitWebProcess"}).encode()


def test_a_crash_dump_is_read_the_same(rust_store) -> None:
    from frontend import minidump

    cases = [
        (_dump(0xC0000005, (0, 0x10)), False, False),
        (_dump(0xC0000005, (1, 0xDEAD), ptype="renderer"), False, True),
        (_dump(0xC0000005, (8,)), False, False),
        (_dump(0xE0000008, (3 * 1024**2 + 512 * 1024,), ptype="gpu-process"), False, False),
        (_dump(0xE0000008, (4096,), ptype="something-new"), False, True),
        (_dump(0xC0000017, ()), False, True),
        (_dump(0x12345678, (), address=0x10), False, False),
        (_dump(None, modules=(("/opt/msedgewebview2.exe", 0x1000, 0x10),)), False, False),
        (_dump(0xC0000409, (), modules=()), False, False),
        (_dump(0xC0000409, ())[:600], False, False),
        (b"MDMP", False, False),
        (b"\0" * 40, False, False),
        (_SIGNAL, True, False),
        (b'{"signal": "SIGABRT"}', True, False),
    ]
    for raw, signal, app in cases:
        info = minidump.read_signal(raw) if signal else minidump.parse(raw)
        theirs = {"info": info, "summary": minidump.summary(info), "cause": minidump.cause(info, app=app)}
        status, ours = rust_store.request("/__rs/reports/minidump", {"text": json.dumps({"bytes": list(raw), "signal": signal, "app": app})})
        assert status == 200 and ours == plain(theirs), (raw[:40], ours, theirs)


def test_what_else_held_memory_at_a_beat_is_counted_the_same(rust_store) -> None:
    from backend.util import proc_table
    from frontend import boot_report

    mb = 1024**2

    def proc(pid: int, ppid: int, name: str, size_mb: float) -> Any:
        return proc_table.Proc(pid, ppid, name, int(size_mb * mb), int(size_mb * mb), 1, 1, 0.0, 100.0)

    rows = [
        proc(0, 0, "System Idle Process", 0), proc(4, 0, "System", 3), proc(10, 4, "Registry", 90), proc(20, 1, "Ducky-Launcher.exe", 30),
        proc(21, 20, "Ducky-Backend.exe", 120), proc(22, 20, "msedgewebview2.exe", 800), proc(23, 21, "claude.exe", 400.5),
        proc(24, 23, "node.exe", 250), proc(30, 1, "chrome.exe", 700), proc(31, 1, "Chrome.EXE", 700), proc(32, 1, "UnrealEditorFortnite.exe", 9000),
        proc(33, 1, "code", 1500.5), proc(34, 1, "code", 0.5), proc(35, 1, "", 50),
    ]
    procs = {row.pid: row for row in rows}
    for root, launcher in ((20, 20), (21, None), (99, None)):
        theirs = boot_report.process_census(procs, root, launcher_pid=launcher)
        status, ours = rust_store.request("/__rs/reports/census", {"text": json.dumps({"procs": [row._asdict() for row in rows], "root": root, "launcher": launcher})})
        assert status == 200 and ours == plain(theirs), (root, ours, theirs)
