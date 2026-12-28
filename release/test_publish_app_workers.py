"""The release runs fewer test workers while UEFN is open, and never waits for it to close."""

from __future__ import annotations

import importlib.util
from pathlib import Path

RELEASE = Path(__file__).resolve().parent


def _load():
    spec = importlib.util.spec_from_file_location("publish_app_workers_test", RELEASE / "publish_app.py")
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


def test_the_second_runs_tests_are_never_on_the_command_line(tmp_path) -> None:
    """2251 failed ids on one command line: [WinError 206] (Nov 10 2026)."""
    import pytest

    pa = _load()
    failed = [f"ducky_app/t.py::test_{n}" for n in range(pa.FLAKY_RERUN_MAX)]
    argv = pa.rerun_argv(tmp_path, failed, {"tests/u.py::test_x"}, "4")
    assert not any("::" in a for a in argv) and sum(len(a) + 3 for a in argv) < 2000
    assert set((tmp_path / "tests.txt").read_text(encoding="utf-8").split()) == {*failed, "tests/u.py::test_x"}
    assert (tmp_path / "files.txt").read_text(encoding="utf-8").split() == ["ducky_app/t.py", "tests/u.py"]
    assert "-n" not in argv  # one at a time
    assert "-n" in pa.rerun_argv(tmp_path, [], {f"t.py::t{n}" for n in range(5000)}, "4")  # not hours of waiting ones
    with pytest.raises(SystemExit, match="too many to be flaky"):
        pa.rerun_argv(tmp_path, ["x.py::t"] * (pa.FLAKY_RERUN_MAX + 1), set(), "4")


def _project(tmp_path, monkeypatch, **files: str):
    """publish_app on a tiny project of its own: its real pytest calls, two workers."""
    import os
    import shutil
    import sys

    root = tmp_path / "project"
    (root / "release").mkdir(parents=True)
    (root / "tests").mkdir()
    shutil.copy(RELEASE / "ran_tests.py", root / "release")
    (root / "pytest.ini").write_text("[pytest]\nmarkers =\n    slow: slow\n", encoding="utf-8")
    for name, text in files.items():
        (root / "tests" / f"test_{name}.py").write_text("import os, pathlib, time\nonce = pathlib.Path(__file__).with_suffix('.once')\n" + text, encoding="utf-8")
    pa = _load()
    monkeypatch.setattr(pa, "ROOT", root)
    monkeypatch.setattr(pa, "PYTEST_PATHS", ("tests",))
    monkeypatch.syspath_prepend(str(RELEASE))
    env = {k: v for k, v in os.environ.items() if not k.startswith("PYTEST_")}
    assert sys.executable
    return pa, root, lambda: pa.run_every_test("2", env)


# The worker of this file ends in its second test (as the time limit ends it), two more wait on it.
_ENDS = """
def test_1(): pass
def test_2():
    if {when}:
        once.touch()
        os._exit(1)
def test_3(): once.with_name('three').touch()
def test_4(): once.with_name('four').touch()
"""


def test_tests_a_dead_worker_left_waiting_run_in_the_second_run(tmp_path, monkeypatch, capsys) -> None:
    pa, root, run = _project(tmp_path, monkeypatch, ends=_ENDS.format(when="not once.exists()"))
    assert run() == "4 collected, 4 ran"
    assert "the 1 failed tests again and the 2 that never ran" in capsys.readouterr().out
    assert (root / "tests" / "three").exists() and (root / "tests" / "four").exists()


def test_tests_that_never_run_end_the_phase_red_with_their_names(tmp_path, monkeypatch, capsys) -> None:
    import json

    import pytest

    pa, root, run = _project(tmp_path, monkeypatch, ends=_ENDS.format(when="True"))
    with pytest.raises(SystemExit, match=r"red again on their own \(exit 1\); 2 tests never ran: tests/test_ends.py::test_3, tests/test_ends.py::test_4$"):
        run()
    assert "pytest: 4 collected, 2 ran" in capsys.readouterr().out
    record = json.loads((root / "dist" / "release-test-failed.json").read_text(encoding="utf-8"))
    assert {"tests/test_ends.py::test_3", "tests/test_ends.py::test_4"} <= set(record["failed"])  # the fix is tested on them
    assert pa.named({f"t{n:02}" for n in range(12)}) == "12 tests never ran: t00, t01, t02, t03, t04, t05, t06, t07, t08, t09 and 2 more"


def test_a_run_nothing_ends_counts_skipped_and_failed_tests_too(tmp_path, monkeypatch, capsys) -> None:
    import pytest

    text = "import pytest\ndef test_ok(): pass\n@pytest.mark.skip\ndef test_skipped(): pass\n@pytest.mark.slow\ndef test_slow(): assert False\n"
    pa, root, run = _project(tmp_path, monkeypatch, a=text, b="def test_flaky():\n    if not once.exists():\n        once.touch()\n        assert False\n")
    assert run() == "3 collected, 3 ran"  # the slow one is another call's
    assert "the 1 failed tests again ===" in capsys.readouterr().out
    (root / "tests" / "test_a.py").write_text("def test_red(): assert False\n", encoding="utf-8")
    with pytest.raises(SystemExit, match=r"^1 failed tests: red again on their own \(exit 1\)$"):
        run()


def test_a_run_that_writes_nothing_down_proves_nothing(monkeypatch) -> None:
    import types

    import pytest

    pa = _load()
    monkeypatch.syspath_prepend(str(RELEASE))
    monkeypatch.setattr(pa.subprocess, "run", lambda cmd, **kw: types.SimpleNamespace(returncode=0))
    with pytest.raises(SystemExit, match="wrote down no test"):
        pa.run_every_test("2", {})


def _vitest(monkeypatch, tmp_path, codes: list[int], failed: list[str]):
    """run_vitest with a fake npm: each call returns the next exit code, the full run's
    JSON report lists ``failed``."""
    import json

    pa = _load()
    web = tmp_path / "web"
    calls: list[list[str]] = []

    class _Done:
        def __init__(self, code: int) -> None:
            self.returncode = code

    def fake_run(cmd, **kw):
        calls.append([str(c) for c in cmd])
        out = next((c.split("=", 1)[1] for c in cmd if str(c).startswith("--outputFile=")), "")
        if out:
            results = [{"name": str(web / f), "status": "failed"} for f in failed]
            results.append({"name": str(web / "src/ok.test.ts"), "status": "passed"})
            Path(out).write_text(json.dumps({"testResults": results}), encoding="utf-8")
        return _Done(codes.pop(0))

    monkeypatch.setattr(pa.subprocess, "run", fake_run)
    return pa, web, calls


def test_a_vitest_file_that_fails_only_under_load_runs_again_alone(monkeypatch, tmp_path) -> None:
    pa, web, calls = _vitest(monkeypatch, tmp_path, [1, 0], ["src/a.test.tsx"])
    pa.run_vitest("npm", web, "4")
    assert calls[1] == ["npm", "test", "--", "--maxWorkers=1", "src/a.test.tsx"]


def test_a_vitest_file_that_fails_again_stops_the_release(monkeypatch, tmp_path) -> None:
    import pytest

    pa, web, calls = _vitest(monkeypatch, tmp_path, [1, 1], ["src/a.test.tsx"])
    with pytest.raises(SystemExit, match="failed again on their own"):
        pa.run_vitest("npm", web, "4")


def test_vitest_failing_outside_any_file_is_not_re_run(monkeypatch, tmp_path) -> None:
    import pytest

    pa, web, calls = _vitest(monkeypatch, tmp_path, [1], [])
    with pytest.raises(SystemExit, match="no failed test file"):
        pa.run_vitest("npm", web, "4")
    assert len(calls) == 1


def test_uefn_in_the_process_list_means_fewer_workers() -> None:
    pa = _load()
    with_uefn = ["System", "explorer.exe", "UnrealEditorFortnite-Win64-Shipping.exe", "python.exe"]
    assert pa.uefn_open(with_uefn)
    assert pa.pytest_workers(pa.uefn_open(with_uefn), cores=16) == "16"
    assert pa.pytest_workers(True, cores=1) == "2"  # never below 2


def test_without_uefn_half_the_cores() -> None:
    pa = _load()
    assert not pa.uefn_open(["System", "explorer.exe", "UEFN-Ducky.exe"])
    assert pa.pytest_workers(pa.uefn_open([]), cores=16) == "16"
    assert pa.pytest_workers(False, cores=2) == "2"  # never below 2


def test_an_upload_prints_percent_speed_and_time_left() -> None:
    pa = _load()
    now = [0.0]
    lines: list[str] = []
    progress = pa.UploadProgress("Setup.exe", 100_000_000, clock=lambda: now[0],
                                 out=lambda text, flush=False: lines.append(text))
    for _ in range(4):  # 10 MB every 10 s: 1 MB/s
        now[0] += 10.0
        progress.add(10_000_000)
    assert len(lines) == 4
    assert "40.0%" in lines[-1] and "40.0/100.0 MB" in lines[-1] and "977 KB/s" in lines[-1]
    assert "1m00s left" in lines[-1]
    progress.add(60_000_000)
    progress.done()
    assert "100.0%" in lines[-1] and "sent" in lines[-1] and "waiting for the server" in lines[-1]


def test_the_suite_and_build_use_the_scaled_settings(monkeypatch) -> None:
    pa = _load()
    calls: list[tuple[list[str], dict]] = []

    class _Done:
        returncode = 0

    def fake_run(cmd, **kw):
        calls.append(([str(c) for c in cmd], kw))
        return _Done()

    monkeypatch.setattr(pa, "uefn_open", lambda names=None: True)
    monkeypatch.setattr(pa.shutil, "which", lambda name: "npm")
    monkeypatch.setattr(pa.subprocess, "run", fake_run)
    monkeypatch.setattr(pa.os, "cpu_count", lambda: 16)
    # build_test_backend bound the real subprocess.run as its default; its own test covers it.
    monkeypatch.setattr(pa, "build_test_backend", lambda: None)
    monkeypatch.syspath_prepend(str(RELEASE))  # publish_app imports retry_scope by name
    import retry_scope

    # A real dist/release-test-failed.json from an earlier run must not turn this into a retry.
    monkeypatch.setattr(retry_scope, "retry_targets", lambda root: None)
    monkeypatch.setattr(retry_scope, "clear", lambda root: None)
    import ran_tests

    monkeypatch.setattr(ran_tests, "read", lambda path: ({"t"}, {"t"}))
    pa.run_regression_tests()
    pytest_cmd = next(cmd for cmd, _kw in calls if "pytest" in cmd and "-n" in cmd)
    assert pytest_cmd[pytest_cmd.index("-n") + 1] == "16"
    assert "--durations=25" in pytest_cmd
    assert pytest_cmd[-5:] == ["-m", "not slow", *pa.PYTEST_PATHS]
    assert any(cmd[:2] == ["npm", "test"] and "--maxWorkers=16" in cmd for cmd, _kw in calls)


def _slow(monkeypatch, codes: dict[str, list[int]]):
    """publish_app with a pytest that ends each slow file with its next code (else 0)."""
    pa = _load()
    ran: list[str] = []

    class _Done:
        def __init__(self, code: int) -> None:
            self.returncode = code

    def fake_run(cmd, **kw):
        if "pytest" not in cmd:
            return _Done(0)
        ran.append(cmd[-1])
        return _Done((codes.get(cmd[-1]) or [0]).pop(0))

    monkeypatch.syspath_prepend(str(RELEASE))
    import retry_scope

    recorded: list[str] = []
    monkeypatch.setattr(retry_scope, "record_failure", lambda root, failed: recorded.extend(failed))
    monkeypatch.setattr(pa.subprocess, "run", fake_run)
    monkeypatch.setattr(pa, "slow_test_files", lambda: ["a.py", "b.py", "c.py"])
    return pa, ran, recorded


def test_the_two_pytest_calls_together_run_every_test(monkeypatch) -> None:
    """The full run leaves out what is marked slow, the slow run takes nothing else: a slow test
    outside tests/perf would run in neither."""
    import re
    import subprocess
    import sys

    pa = _load()
    root = RELEASE.parent
    marked = {path.relative_to(root).as_posix() for folder in pa.PYTEST_PATHS for path in (root / folder).rglob("*.py")
              if "node_modules" not in path.parts and re.search(r"^\s*(pytestmark = |@|)pytest\.mark\.slow\b", path.read_text(encoding="utf-8"), re.M)}
    assert marked and marked <= set(pa.slow_test_files())

    def collected(*args: str) -> list[str]:
        out = subprocess.run([sys.executable, "-m", "pytest", "--collect-only", "-q", "-p", "no:cacheprovider", *args],
                             cwd=root, capture_output=True, text=True, encoding="utf-8").stdout
        return sorted(line for line in out.splitlines() if "::" in line)

    every = collected(pa.SLOW_TESTS)
    slow, quick = collected("-m", "slow", *pa.slow_test_files()), collected(*pa.NOT_SLOW, pa.SLOW_TESTS)
    assert slow and quick and sorted(slow + quick) == every


def test_a_slow_file_that_fails_runs_once_more_and_every_file_runs(monkeypatch) -> None:
    import pytest

    pa, ran, recorded = _slow(monkeypatch, {"a.py": [1, 0], "b.py": [5]})
    pa.run_slow_tests()
    assert ran == ["a.py", "a.py", "b.py", "c.py"] and recorded == []
    pa, ran, recorded = _slow(monkeypatch, {"a.py": [1, 1], "b.py": [3]})
    with pytest.raises(SystemExit, match="slow tests failed: a.py, b.py"):
        pa.run_slow_tests()
    assert ran == ["a.py", "a.py", "b.py", "c.py"] and recorded == ["a.py", "b.py"]  # exit 3 is no test: not tried again
    pa, ran, recorded = _slow(monkeypatch, {name: [5] for name in ("a.py", "b.py", "c.py")})
    with pytest.raises(SystemExit, match="no slow test"):
        pa.run_slow_tests()


def test_a_local_release_runs_the_slow_tests_last_and_github_in_their_own_job(monkeypatch) -> None:
    pa, ran, _recorded = _slow(monkeypatch, {})
    import ran_tests
    import retry_scope

    order: list[str] = []
    monkeypatch.setattr(ran_tests, "read", lambda path: ({"t"}, {"t"}))
    monkeypatch.setattr(pa, "uefn_open", lambda names=None: False)
    monkeypatch.setattr(pa.shutil, "which", lambda name: name)
    monkeypatch.setattr(pa, "build_test_backend", lambda: None)
    monkeypatch.setattr(pa, "run_cargo_tests", lambda: order.append("cargo") or order.extend(ran))
    monkeypatch.setattr(retry_scope, "clear", lambda root: None)
    for retry in (None, retry_scope.Retry(since="a" * 9, targets=["tests/test_x.py"])):
        monkeypatch.setattr(retry_scope, "retry_targets", lambda root, retry=retry: retry)
        for elsewhere in ("", "1"):
            ran.clear()
            order.clear()
            monkeypatch.setenv(pa.SLOW_TESTS_ELSEWHERE, elsewhere)
            pa.run_regression_tests()
            assert order[0] == "cargo" and not {"a.py", "b.py", "c.py"} & set(order)  # none before the last other test
            assert [name for name in ran if name in ("a.py", "b.py", "c.py")] == ([] if elsewhere else ["a.py", "b.py", "c.py"])


def test_pytest_gets_the_ffmpeg_bundle_when_it_exists(tmp_path, monkeypatch) -> None:
    pa = _load()
    monkeypatch.delenv("DUCKY_FFMPEG_DIR", raising=False)
    assert "DUCKY_FFMPEG_DIR" not in pa.pytest_env(tmp_path)
    bundle = tmp_path / "build" / "ffmpeg-bundle"
    bundle.mkdir(parents=True)
    assert pa.pytest_env(tmp_path)["DUCKY_FFMPEG_DIR"] == str(bundle)
    monkeypatch.setenv("DUCKY_FFMPEG_DIR", "C:/mine")
    assert pa.pytest_env(tmp_path)["DUCKY_FFMPEG_DIR"] == "C:/mine"  # never overridden


def _flaky_upload(pa, monkeypatch, failures: list) -> list:
    """Each call raises the next failure; returns ok when they run out. Gives the waits made."""
    waits: list = []
    monkeypatch.setattr(pa.time, "sleep", waits.append)

    def once(_base, _key, _path):
        if failures:
            raise failures.pop(0)
        return {"ok": True}

    monkeypatch.setattr(pa, "_upload_app_release_once", once)
    return waits


def test_a_dropped_connection_waits_and_tries_again(monkeypatch) -> None:
    pa = _load()
    failures = [pa.UploadDropped("reset"), pa.UploadDropped("reset")]
    waits = _flaky_upload(pa, monkeypatch, failures)
    assert pa.upload_app_release("https://x", "k", Path("Setup.exe")) == {"ok": True}
    assert waits == [pa.UPLOAD_DROP_WAIT_S, pa.UPLOAD_DROP_WAIT_S * 2]


def test_a_connection_that_keeps_dropping_stops_with_a_clear_message(monkeypatch) -> None:
    pa = _load()
    failures = [pa.UploadDropped("reset") for _ in range(pa.UPLOAD_DROP_TRIES)]
    _flaky_upload(pa, monkeypatch, failures)
    try:
        pa.upload_app_release("https://x", "k", Path("Setup.exe"))
    except SystemExit as exc:
        assert "dropped 5 times" in str(exc) and "finish after a failed upload" in str(exc)
    else:
        raise AssertionError("expected it to give up")
    assert failures == []


def test_an_expired_ticket_still_gets_three_tries_and_other_errors_none(monkeypatch) -> None:
    pa = _load()
    failures = [SystemExit("ticket expired") for _ in range(pa.UPLOAD_TRIES + 1)]
    _flaky_upload(pa, monkeypatch, failures)
    try:
        pa.upload_app_release("https://x", "k", Path("Setup.exe"))
    except SystemExit:
        pass
    assert len(failures) == 1
    failures[:] = [SystemExit("Presigned PUT HTTP 403: no"), SystemExit("never reached")]
    try:
        pa.upload_app_release("https://x", "k", Path("Setup.exe"))
    except SystemExit as exc:
        assert "403" in str(exc)
    assert len(failures) == 1


def test_a_file_the_server_could_not_store_is_sent_again_three_times_at_most(monkeypatch) -> None:
    pa = _load()
    lost = SystemExit("process failed: S3 copy failed: HTTP 404")
    waits = _flaky_upload(pa, monkeypatch, [lost])
    assert pa.upload_app_release("https://x", "k", Path("Setup.exe")) == {"ok": True}
    assert waits == [pa.UPLOAD_DROP_WAIT_S]
    failures = [lost for _ in range(pa.UPLOAD_TRIES + 1)]
    _flaky_upload(pa, monkeypatch, failures)
    try:
        pa.upload_app_release("https://x", "k", Path("Setup.exe"))
    except SystemExit as exc:
        assert "S3 copy failed" in str(exc)
    else:
        raise AssertionError("expected it to give up")
    assert len(failures) == 1


def test_the_ticket_rate_limit_waits_for_the_next_minute(monkeypatch) -> None:
    pa = _load()
    limited = SystemExit("POST /api/v1/files/app-release/ticket HTTP 429: too many requests")
    waits = _flaky_upload(pa, monkeypatch, [limited, limited])
    assert pa.upload_app_release("https://x", "k", Path("Setup.exe")) == {"ok": True}
    assert len(waits) == 2 and all(1 <= w <= 61 for w in waits)


def test_a_reset_during_the_send_is_a_drop_and_never_completes(tmp_path, monkeypatch) -> None:
    pa = _load()
    setup = tmp_path / "Setup.exe"
    setup.write_bytes(b"x")
    calls: list = []

    def api(_base, _key, method, path, body=None, timeout=120):
        calls.append(path)
        return {"uploadUrl": "https://store/put", "ticket": "t"}

    def reset(*_args):
        raise ConnectionResetError(10054, "closed by the remote host")

    monkeypatch.setattr(pa, "_api_json", api)
    monkeypatch.setattr(pa, "_presigned_put_file", reset)
    try:
        pa._upload_app_release_once("https://x", "k", setup)
    except pa.UploadDropped as exc:
        assert "closed by the remote host" in str(exc)
    else:
        raise AssertionError("expected a drop")
    assert calls == ["/api/v1/files/app-release/ticket"]
