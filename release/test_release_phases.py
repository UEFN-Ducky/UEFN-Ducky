"""The release's exact commands and its test phase stay what the UEFN Ducky Release workflow runs.

The workflow (and .github/workflows/store-publish.yml) calls publish_app.py --phase test,
--phase build and --phase upload --notes-from-git, with verify_installer_panel.py
--extractor between build and upload. The test and build phases may run side by side; the
upload refuses unless both passed on its commit. The test phase runs vitest, pytest, then the native launcher's cargo test.
"""

from __future__ import annotations

import importlib.util
import os
import re
import sys
from pathlib import Path

import pytest

RELEASE = Path(__file__).resolve().parent
ROOT = RELEASE.parent


def _load(name: str):
    spec = importlib.util.spec_from_file_location(f"{name}_phases_test", RELEASE / f"{name}.py")
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


@pytest.fixture
def pa(monkeypatch):
    monkeypatch.syspath_prepend(str(RELEASE))  # publish_app imports retry_scope by name
    return _load("publish_app")


class _Done:
    def __init__(self, code: int = 0) -> None:
        self.returncode = code


def test_the_test_phase_builds_ducky_backend_the_way_ci_does(pa, monkeypatch):
    calls: list[list[str]] = []
    monkeypatch.setattr(pa.shutil, "which", lambda name: "cargo")
    pa.build_test_backend(run=lambda cmd, **_kw: calls.append([str(c) for c in cmd]) or _Done())
    assert calls[0][:6] == ["cargo", "build", "--profile", "backend", "-p", "backend"]
    assert {"--bins", "--examples"} <= set(calls[0])  # the parity tests' stand-ins, before pytest

    with pytest.raises(SystemExit, match="cargo build -p backend failed"):
        pa.build_test_backend(run=lambda cmd, **_kw: _Done(101))
    monkeypatch.setattr(pa.shutil, "which", lambda name: None)
    with pytest.raises(SystemExit, match="cargo not found"):
        pa.build_test_backend(run=lambda cmd, **_kw: _Done())


def test_pe_subsystem_tells_a_console_exe_from_a_windowless_one(pa, tmp_path):
    def exe(subsystem: int) -> Path:
        data = bytearray(512)
        data[0x3C:0x40] = (0x80).to_bytes(4, "little")
        data[0x80 + 92 : 0x80 + 94] = subsystem.to_bytes(2, "little")
        path = tmp_path / f"{subsystem}.exe"
        path.write_bytes(bytes(data))
        return path

    assert pa.pe_subsystem(exe(2)) == pa.PE_WINDOWS_GUI
    assert pa.pe_subsystem(exe(3)) == 3


def _record_runs(pa, monkeypatch, *, cargo: str | None = "cargo", cargo_exit: int = 0) -> list[list[str]]:
    calls: list[list[str]] = []

    def fake_run(cmd, **_kw):
        cmd = [str(c) for c in cmd]
        calls.append(cmd)
        return _Done(cargo_exit if cmd[:2] == ["cargo", "test"] else 0)

    monkeypatch.setattr(pa, "uefn_open", lambda names=None: False)
    monkeypatch.setattr(pa, "build_test_backend", lambda: None)  # pinned by its own test above
    monkeypatch.setattr(pa.shutil, "which", lambda name: cargo if name == "cargo" else name)
    monkeypatch.setattr(pa.subprocess, "run", fake_run)
    monkeypatch.setattr(pa.os, "cpu_count", lambda: 8)
    # GitHub's release sets it for this very job: these tests pin the phase that runs them all.
    monkeypatch.delenv(pa.SLOW_TESTS_ELSEWHERE, raising=False)
    import ran_tests
    import retry_scope

    monkeypatch.setattr(ran_tests, "read", lambda path: ({"t"}, {"t"}))  # what a real pytest writes down
    monkeypatch.setattr(retry_scope, "retry_targets", lambda root: None)
    monkeypatch.setattr(retry_scope, "clear", lambda root: None)
    return calls


def _manifest(pa, tmp_path, monkeypatch) -> Path:
    manifest = tmp_path / "native_launcher" / "Cargo.toml"
    manifest.parent.mkdir()
    manifest.write_text('[workspace]\nmembers = ["app", "crates/*"]\n', encoding="utf-8")
    monkeypatch.setattr(pa, "NATIVE_MANIFEST", manifest)
    return manifest


# --- --phase test: pytest, vitest, then cargo test ---------------------------------


def test_cargo_test_runs_after_vitest_and_pytest(pa, tmp_path, monkeypatch) -> None:
    manifest = _manifest(pa, tmp_path, monkeypatch)
    calls = _record_runs(pa, monkeypatch)
    pa.run_regression_tests()
    vitest = next(i for i, c in enumerate(calls) if c[:2] == ["npm", "test"])
    pytest_run = next(i for i, c in enumerate(calls) if "pytest" in c and "-n" in c)
    cargo = next(i for i, c in enumerate(calls) if c[:2] == ["cargo", "test"])
    assert vitest < pytest_run < cargo
    assert calls[cargo] == ["cargo", "test", "--no-fail-fast", "--manifest-path", str(manifest)]
    # Any Rust warning fails the release, before the tests run; on Windows the check for functions
    # nobody calls follows it.
    lint, *unused = calls[pytest_run + 1:cargo]
    assert lint == ["cargo", "clippy", "--manifest-path", str(manifest), "--workspace", "--all-targets", "--", "-D", "warnings"]
    assert unused == ([[sys.executable, pa.UNUSED_RUST]] if os.name == "nt" else [])


def test_cargo_tests_start_the_plugin_host_with_this_python(pa, tmp_path, monkeypatch) -> None:
    """GitHub's `py` has none of the app's packages: a test that found it started a dead host."""
    manifest = _manifest(pa, tmp_path, monkeypatch)
    envs: dict[str, dict] = {}
    monkeypatch.setattr(pa.shutil, "which", lambda name: name)
    monkeypatch.setattr(pa.subprocess, "run", lambda cmd, **kw: envs.update({cmd[1]: kw.get("env") or {}}) or _Done())
    monkeypatch.delenv("PYTHON", raising=False)
    pa.run_cargo_tests(manifest)
    assert envs["test"]["PYTHON"] == sys.executable and envs["test"]["PATH"] == os.environ["PATH"]
    monkeypatch.setenv("PYTHON", "mine")
    pa.run_cargo_tests(manifest)
    assert envs["test"]["PYTHON"] == "mine"


def test_a_clippy_warning_fails_the_test_phase(pa, tmp_path, monkeypatch) -> None:
    _manifest(pa, tmp_path, monkeypatch)
    _record_runs(pa, monkeypatch)
    monkeypatch.setattr(pa.subprocess, "run", lambda cmd, **_kw: _Done(1 if cmd[1:2] == ["clippy"] else 0))
    with pytest.raises(SystemExit, match="cargo clippy found warnings"):
        pa.run_regression_tests()


def test_a_cargo_failure_fails_the_test_phase(pa, tmp_path, monkeypatch) -> None:
    _manifest(pa, tmp_path, monkeypatch)
    _record_runs(pa, monkeypatch, cargo_exit=101)
    with pytest.raises(SystemExit) as exc:
        pa.run_regression_tests()
    assert "cargo test failed (exit 101)" in str(exc.value)


def test_no_cargo_is_only_a_warning(pa, tmp_path, monkeypatch, capsys) -> None:
    _manifest(pa, tmp_path, monkeypatch)
    calls = _record_runs(pa, monkeypatch, cargo=None)
    pa.run_regression_tests()
    assert not any("cargo" in c[0] for c in calls)
    assert "WARNING: cargo not found" in capsys.readouterr().out


def test_no_launcher_workspace_skips_cargo(pa, tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(pa, "NATIVE_MANIFEST", tmp_path / "native_launcher" / "Cargo.toml")
    calls = _record_runs(pa, monkeypatch)
    pa.run_regression_tests()
    assert not any(c[:2] == ["cargo", "test"] for c in calls)


def test_a_retry_run_also_runs_cargo(pa, tmp_path, monkeypatch) -> None:
    _manifest(pa, tmp_path, monkeypatch)
    calls = _record_runs(pa, monkeypatch)
    import retry_scope

    class _Retry:
        since = "abcdef1234"
        targets = ["tests/test_x.py"]
        web_changed = False

    monkeypatch.setattr(retry_scope, "retry_targets", lambda root: _Retry())
    pa.run_regression_tests()
    cargo = next(i for i, c in enumerate(calls) if c[:3] == ["cargo", "test", "--no-fail-fast"])
    slow = [i for i, c in enumerate(calls) if c[-3:-1] == ["-m", "slow"]]
    # The slow tests too, after everything else: the run that failed may never have come to them.
    assert len(slow) == len(pa.slow_test_files()) and min(slow) > cargo


def test_the_full_pytest_run_collects_every_test_folder(pa, tmp_path, monkeypatch) -> None:
    """pytest.ini's testpaths leaves out release/: the release run names it, so these pins run."""
    _manifest(pa, tmp_path, monkeypatch)
    calls = _record_runs(pa, monkeypatch)
    pa.run_regression_tests()
    full = next(c for c in calls if "pytest" in c and "-n" in c)
    for folder in ("ducky_app", "tests", "release"):
        assert folder in full
        assert (ROOT / folder).is_dir()
    assert full[full.index("-n") + 1] == "8"  # every core of the test's 8


def test_the_parts_together_run_what_the_whole_phase_runs(pa, tmp_path, monkeypatch) -> None:
    """GitHub runs --phase test in parts side by side: nothing of the whole phase is left out,
    and only the set-up steps and pytest (each its own share) run in more than one."""
    _manifest(pa, tmp_path, monkeypatch)
    calls = _record_runs(pa, monkeypatch)
    monkeypatch.setenv(pa.SLOW_TESTS_ELSEWHERE, "1")  # as there: the slow tests have a job of their own
    built: list[str] = []
    monkeypatch.setattr(pa, "build_test_backend", lambda: built.append("backend"))
    envs: list[str | None] = []
    record = pa.subprocess.run

    def run(cmd, **kw):
        if "release.pytest_shard" in cmd:
            envs.append(kw["env"]["DUCKY_TEST_SHARD"])
        return record(cmd, **kw)

    monkeypatch.setattr(pa.subprocess, "run", run)

    def plain(cmd: list[str]) -> tuple[str, ...]:
        return tuple(c for c in cmd if c not in ("-p", "release.pytest_shard") and not c.startswith(("--outputFile=", "--ran-record=")))

    pa.run_regression_tests()
    whole = [plain(c) for c in calls]
    assert built == ["backend"] and not envs  # a PC's run is never split
    per_part = {}
    for part in pa.TEST_PARTS:
        calls.clear()
        built.clear()
        pa.run_regression_tests(part)
        per_part[part] = [plain(c) for c in calls]
        assert built == ([] if part == "checks" else ["backend"]), part
    assert set(whole) == {c for part in per_part.values() for c in part}
    assert envs == ["1/2", "2/2"]
    twice = {c for c in whole if sum(c in part for part in per_part.values()) > 1}
    assert all("pip" in c or "predev" in c or "pytest" in c for c in twice), twice


@pytest.mark.parametrize("wrong", ("failed", "never ran"))
def test_a_part_tries_again_like_the_whole_run_and_stops_the_release(pa, tmp_path, monkeypatch, wrong) -> None:
    """A share keeps every rule of the full run: one second try, without the share, and red after it."""
    _record_runs(pa, monkeypatch)
    import ran_tests
    import retry_scope

    runs: list[tuple[list[str], str | None]] = []
    monkeypatch.setattr(pa.subprocess, "run", lambda cmd, **kw: runs.append((cmd, kw["env"].get("DUCKY_TEST_SHARD"))) or _Done(int(wrong == "failed")))
    monkeypatch.setattr(ran_tests, "read", lambda path: ({"a.py::t", "b.py::t"}, {"a.py::t"} | ({"b.py::t"} if wrong == "failed" else set())))
    monkeypatch.setattr(retry_scope, "last_failed", lambda root: ["b.py::t"])
    monkeypatch.setattr(retry_scope, "record_failure", lambda root, tests: None)
    with pytest.raises(SystemExit, match="red again" if wrong == "failed" else "1 tests never ran: b.py::t"):
        pa.run_every_test("4", {}, "pytest-2")
    (first, shard), (second, none) = runs
    assert "release.pytest_shard" in first and shard == "2/2"
    assert "release.pytest_shard" not in second and none is None


def test_a_part_never_leaves_the_slow_tests_out_in_silence(pa, phases, monkeypatch) -> None:
    monkeypatch.setattr(pa, "preflight_store_signing_key", lambda: None)
    monkeypatch.setattr(pa, "preflight_signing", lambda require: None)
    monkeypatch.setattr(pa, "run_security_gate", lambda: ran.append("security"))
    monkeypatch.setattr(pa, "run_regression_tests", lambda part: ran.append(part))
    monkeypatch.setattr(sys, "argv", ["publish_app.py", "--phase", "test", "--part", "checks"])
    monkeypatch.delenv(pa.SLOW_TESTS_ELSEWHERE, raising=False)
    ran: list[str] = []
    with pytest.raises(SystemExit, match="No part runs the slow tests"):
        pa.main()
    assert not ran
    monkeypatch.setenv(pa.SLOW_TESTS_ELSEWHERE, "1")
    pa.main()
    assert ran == ["security", "checks"]
    # A part's pass is no test pass: only join_test_parts makes one, of all of them.
    assert pa._tested_part(pa._TESTED.parent, "checks").is_file() and pa._tested_sha() == ""


def test_the_upload_needs_every_part_on_this_commit(pa, phases, tmp_path) -> None:
    got = tmp_path / "dist"
    got.mkdir()
    for part in pa.TEST_PARTS:
        with pytest.raises(SystemExit, match=f"--part {part} has not passed"):
            pa.join_test_parts(got)
        assert pa._tested_sha() == ""  # a missing part leaves no record behind
        pa._record_tested(part)  # on that part's runner
        pa._tested_part(pa._TESTED.parent, part).replace(pa._tested_part(got, part))
    pa.join_test_parts(got)
    pa._require_tested()
    phases["sha"] = "b" * 40  # the same files, another commit
    with pytest.raises(SystemExit, match="--part checks has not passed"):
        pa.join_test_parts(got)


# --- the pinned commands -------------------------------------------------------------


def test_release_steps_are_pinned(pa) -> None:
    assert pa.RELEASE_STEPS == ("--phase test", "--phase build", "--phase upload --notes-from-git")


def test_publish_app_accepts_every_pinned_step(pa, monkeypatch) -> None:
    seen: list[tuple[str, bool]] = []

    def stop(self, args=None, namespace=None):
        parsed = real_parse(self, args, namespace)
        seen.append((parsed.phase, parsed.notes_from_git))
        raise SystemExit(0)

    real_parse = pa.argparse.ArgumentParser.parse_args
    monkeypatch.setattr(pa.argparse.ArgumentParser, "parse_args", stop)
    for step in pa.RELEASE_STEPS:
        monkeypatch.setattr(sys, "argv", ["publish_app.py", *step.split()])
        with pytest.raises(SystemExit) as exc:
            pa.main()
        assert exc.value.code == 0
    assert seen == [("test", False), ("build", False), ("upload", True)]


def test_ci_runs_the_same_pinned_steps(pa) -> None:
    yml = (ROOT / ".github" / "workflows" / "store-publish.yml").read_text(encoding="utf-8")
    runs = [m.group(1).replace('"${extra[@]}"', "").strip()
            for m in re.finditer(r"release/publish_app\.py (--phase [^\n]*)", yml)]
    # The test phase in parts side by side: all of them, each on its own runner.
    assert runs[0] == "--phase test --part ${{ matrix.part }}"
    assert f"        part: [{', '.join(pa.TEST_PARTS)}]\n" in yml.split("\n  windows-tests:", 1)[1]
    assert "p.join_test_parts(" in yml.split("\n  publish:", 1)[1]
    assert ["--phase test", *runs[1:]] == list(pa.RELEASE_STEPS)


def test_verify_installer_panel_needs_extractor(monkeypatch, tmp_path) -> None:
    vip = _load("verify_installer_panel")
    monkeypatch.setattr(sys, "argv", ["verify_installer_panel.py"])
    with pytest.raises(SystemExit) as exc:
        vip.main()
    assert exc.value.code == 2  # argparse: --extractor is required
    ran: list[tuple[Path, Path]] = []
    monkeypatch.setattr(vip, "verify", lambda extractor, engine: ran.append((extractor, engine)))
    tool = tmp_path / "innoextract.exe"
    monkeypatch.setattr(sys, "argv", ["verify_installer_panel.py", "--extractor", str(tool)])
    try:
        vip.main()
    except SystemExit as stop:  # main may report success with exit 0
        assert not stop.code
    assert ran and ran[0][0] == tool
    assert ran[0][1].parts[-2:] == ("dist", "Setup-engine.exe")


# --- each phase needs the one before on the same commit ------------------------------


@pytest.fixture
def phases(pa, tmp_path, monkeypatch):
    monkeypatch.setattr(pa, "_PHASES", tmp_path / "dist" / "release-phases.json")
    monkeypatch.setattr(pa, "_TESTED", tmp_path / "appdata" / "release-tested.json")
    head = {"sha": "a" * 40}
    monkeypatch.setattr(pa, "_head", lambda: head["sha"])
    return head


def test_the_test_pass_is_shared_by_every_worktree(pa, phases) -> None:
    with pytest.raises(SystemExit) as exc:
        pa._require_tested()
    assert "--phase test has not passed" in str(exc.value)
    pa._record_tested()  # in the test worktree
    pa._require_tested()  # read back in the build worktree: same file, same commit
    assert pa._tested_sha() == phases["sha"]


def test_upload_refuses_before_build_passed(pa, phases) -> None:
    pa._record_tested()
    with pytest.raises(SystemExit) as exc:
        pa._require_phase("built", "build")
    assert "--phase build has not passed" in str(exc.value)
    pa._record_phase("built", version="1.2.3", exe="Setup.exe")
    assert pa._require_phase("built", "build")["version"] == "1.2.3"


def test_a_new_commit_needs_every_phase_again(pa, phases) -> None:
    pa._record_tested()
    pa._record_phase("built", version="1.2.3", exe="Setup.exe")
    phases["sha"] = "b" * 40
    with pytest.raises(SystemExit):
        pa._require_tested()
    with pytest.raises(SystemExit):
        pa._require_phase("built", "build")


def test_a_rerun_skips_only_what_passed_on_this_commit(pa, phases) -> None:
    pa._record_phase("built", version="1.2.3", exe="Setup.exe")
    assert pa._passed_here("built")["version"] == "1.2.3"
    phases["sha"] = "b" * 40
    assert pa._passed_here("built") == {}


def test_main_build_phase_runs_beside_the_tests(pa, phases, monkeypatch, tmp_path) -> None:
    """No test pass needed to build: the workflow builds while the tests run, and the upload
    refuses unless both passed on its commit."""
    monkeypatch.setattr(pa, "preflight_store_signing_key", lambda: None)
    monkeypatch.setattr(pa, "preflight_signing", lambda require: None)
    monkeypatch.setattr(pa, "_load_dotenv", lambda: None)
    monkeypatch.setattr(pa, "ensure_store_env", lambda require_key=True: ("https://uefnducky.org", ""))
    monkeypatch.setattr(pa, "sync_local_at_least_store", lambda base: None)
    monkeypatch.setattr(pa, "read_version", lambda: "1.2.3")
    monkeypatch.setattr(pa, "build_setup", lambda **kw: "1.2.4")
    setup = tmp_path / "UEFN-Ducky-Setup-1.2.4.exe"
    setup.write_bytes(b"x")
    monkeypatch.setattr(pa, "find_setup_exe", lambda version, override: setup)
    monkeypatch.setattr(sys, "argv", ["publish_app.py", "--phase", "build"])
    pa.main()
    assert pa._passed_here("built")["version"] == "1.2.4"
    assert pa._tested_sha() == ""  # built, not tested: the upload still refuses
    with pytest.raises(SystemExit, match="--phase test has not passed"):
        pa._require_tested()


def test_the_build_runs_below_normal_priority(pa, monkeypatch) -> None:
    flags: list[int] = []

    def first_run(cmd, **kw):
        flags.append(kw.get("creationflags", 0))
        raise RuntimeError("stop after build_exes")

    monkeypatch.setattr(pa, "uefn_open", lambda names=None: False)
    monkeypatch.setattr(pa.subprocess, "run", first_run)
    with pytest.raises(RuntimeError):
        pa.build_setup()
    assert flags[0] == pa._BELOW_NORMAL_PRIORITY_CLASS


def test_the_tests_backend_skips_lto_but_keeps_the_shipped_profile(pa, monkeypatch, tmp_path) -> None:
    calls: list[tuple[list[str], dict]] = []

    class _Done:
        returncode = 0

    monkeypatch.setattr(pa.shutil, "which", lambda name: "cargo")
    pa.build_test_backend(tmp_path / "Cargo.toml", run=lambda cmd, **kw: calls.append((cmd, kw)) or _Done())
    cmd, kw = calls[0]
    assert cmd[1:5] == ["build", "--profile", "backend", "-p"]
    assert kw["env"]["CARGO_PROFILE_BACKEND_LTO"] == "off"
    assert kw["env"]["CARGO_PROFILE_BACKEND_INCREMENTAL"] == "true"


def test_main_upload_phase_refuses_without_a_test_run(pa, phases, monkeypatch) -> None:
    monkeypatch.setattr(pa, "commit_subjects_since_release", lambda: [])
    monkeypatch.setattr(pa, "notes_from_git", lambda: "")
    monkeypatch.setattr(pa, "upload_app_release", lambda *a: pytest.fail("uploaded without a test run"))
    pa._record_phase("built", version="1.2.3", exe="Setup.exe")
    monkeypatch.setattr(sys, "argv", ["publish_app.py", "--phase", "upload", "--notes-from-git"])
    with pytest.raises(SystemExit) as exc:
        pa.main()
    assert "--phase test" in str(exc.value)


def test_only_the_upload_needs_the_store_key(pa, monkeypatch) -> None:
    monkeypatch.delenv("DUCKYOS_API_KEY", raising=False)
    monkeypatch.setattr(pa, "_bearer_from_mcp_json", lambda: "")
    base, key = pa.ensure_store_env(require_key=False)
    assert base and key == ""
    with pytest.raises(SystemExit, match="Missing DUCKYOS_API_KEY"):
        pa.ensure_store_env()


def test_main_upload_phase_refuses_without_a_build(pa, phases, monkeypatch) -> None:
    monkeypatch.setattr(pa, "commit_subjects_since_release", lambda: [])
    monkeypatch.setattr(pa, "notes_from_git", lambda: "")
    monkeypatch.setattr(pa, "upload_app_release", lambda *a: pytest.fail("uploaded without a build"))
    pa._record_tested()
    monkeypatch.setattr(sys, "argv", ["publish_app.py", "--phase", "upload", "--notes-from-git"])
    with pytest.raises(SystemExit) as exc:
        pa.main()
    assert "--phase build" in str(exc.value)


def test_no_commit_uploads_without_committing_or_pushing(pa, phases, monkeypatch) -> None:
    """GitHub's release: main takes pushes only from an admin, so the PC commits the version after."""
    import commit_before_store

    monkeypatch.setattr(commit_before_store, "commit_and_push_before_publish", lambda *a: pytest.fail("committed"))
    monkeypatch.setattr(pa, "commit_subjects_since_release", lambda: [])
    monkeypatch.setattr(pa, "notes_from_git", lambda: "")
    monkeypatch.setattr(pa, "preflight_store_signing_key", lambda: None)
    monkeypatch.setattr(pa, "preflight_signing", lambda require: None)
    monkeypatch.setattr(pa, "_load_dotenv", lambda: None)
    monkeypatch.setattr(pa, "ensure_store_env", lambda require_key=True: ("https://uefnducky.org", "k"))
    monkeypatch.setattr(pa, "read_version", lambda: "1.2.3")
    monkeypatch.setattr(pa, "written_notes", lambda version: None)

    class _Reached(Exception):
        pass

    def reached(version, override):
        raise _Reached  # the step after the commit

    monkeypatch.setattr(pa, "find_setup_exe", reached)
    pa._record_tested()
    pa._record_phase("built", version="1.2.3", exe="Setup.exe", signed="yes")  # a stable upload refuses an unsigned build
    monkeypatch.setattr(sys, "argv", ["publish_app.py", "--phase", "upload", "--notes-from-git", "--no-commit"])
    with pytest.raises(_Reached):
        pa.main()

    monkeypatch.setattr(sys, "argv", ["publish_app.py", "--phase", "build", "--no-commit"])
    with pytest.raises(SystemExit, match="--no-commit goes with --phase upload"):
        pa.main()


@pytest.mark.parametrize("moved", [False, True])
def test_a_rebase_onto_other_commits_is_not_recorded_as_built_or_tested(pa, phases, monkeypatch, moved) -> None:
    """1.2.544's second upload moved onto a commit made after the build and recorded it: the
    next release skipped its tests and was about to ship the old Setup again."""
    import commit_before_store

    monkeypatch.setattr(commit_before_store, "commit_and_push_before_publish", lambda *a: phases.update(sha="b" * 40))
    monkeypatch.setattr(pa, "_only_the_version_differs", lambda sha: not moved)
    monkeypatch.setattr(pa, "commit_subjects_since_release", lambda: [])
    monkeypatch.setattr(pa, "notes_from_git", lambda: "")
    monkeypatch.setattr(pa, "preflight_store_signing_key", lambda: None)
    monkeypatch.setattr(pa, "preflight_signing", lambda require: None)
    monkeypatch.setattr(pa, "_load_dotenv", lambda: None)
    monkeypatch.setattr(pa, "ensure_store_env", lambda require_key=True: ("https://uefnducky.org", "k"))
    monkeypatch.setattr(pa, "read_version", lambda: "1.2.3")
    monkeypatch.setattr(pa, "written_notes", lambda version: None)

    class _Reached(Exception):
        pass

    def reached(version, override):
        raise _Reached  # the step after the commit

    monkeypatch.setattr(pa, "find_setup_exe", reached)
    pa._record_tested()
    pa._record_phase("built", version="1.2.3", exe="Setup.exe", signed="yes")  # a stable upload refuses an unsigned build
    monkeypatch.setattr(sys, "argv", ["publish_app.py", "--phase", "upload", "--notes-from-git"])
    with pytest.raises(_Reached):
        pa.main()
    assert (pa._tested_sha() == "b" * 40) is not moved
    assert bool(pa._passed_here("built")) is not moved


def test_only_the_version_differs_reads_the_real_diff(pa, tmp_path, monkeypatch) -> None:
    import subprocess

    def git(*args: str) -> str:
        return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", *args], cwd=tmp_path,
                              check=True, capture_output=True, text=True).stdout.strip()

    init = tmp_path / "ducky_app" / "frontend" / "__init__.py"
    init.parent.mkdir(parents=True)
    init.write_text('__version__ = "1.2.3"\n', encoding="utf-8")
    (tmp_path / "app.py").write_text("a\n", encoding="utf-8")
    git("init", "-q")
    git("add", "-A")
    git("commit", "-q", "-m", "built")
    built = git("rev-parse", "HEAD")
    monkeypatch.setattr(pa, "ROOT", tmp_path)
    monkeypatch.setattr(pa, "INIT_PY", init)
    init.write_text('__version__ = "1.2.4"\n', encoding="utf-8")
    git("commit", "-q", "-am", "release")
    assert pa._only_the_version_differs(built)
    (tmp_path / "app.py").write_text("b\n", encoding="utf-8")
    git("commit", "-q", "-am", "someone else's change")
    assert not pa._only_the_version_differs(built)
    assert not pa._only_the_version_differs("")


def test_macos_artifacts_and_assets(pa, tmp_path, monkeypatch) -> None:
    mac = tmp_path / "macos"
    mac.mkdir()
    for name in ("UEFN-Ducky-2.31.0-macos-arm64.dmg", "uefn-ducky-update-2.31.0-macos-arm64.zip",
                 "UEFN-Ducky-2.31.0-macos-x64.dmg", "uefn-ducky-update-2.31.0-macos-x64.zip",
                 "UEFN-Ducky-2.30.9-macos-x64.dmg", "notes.txt"):
        (mac / name).write_bytes(name.encode())
    rows = pa.macos_artifacts("2.31.0", mac)
    assert sorted((r["os"], r["arch"], r["package"]) for r in rows) == [
        ("macos", "arm64", "app-zip"), ("macos", "arm64", "dmg"), ("macos", "x64", "app-zip"), ("macos", "x64", "dmg")]

    sent: list[str] = []
    monkeypatch.setattr(pa, "upload_app_release", lambda base, key, p: sent.append(p.name) or {"fileId": p.name})
    monkeypatch.setattr(pa, "arm64_setup_path", lambda v: tmp_path / "none.exe")
    assets = pa.release_assets("https://x", "k", "2.31.0", "/setup", "abc", tmp_path / "no-linux", mac)
    assert [(a["os"], a["arch"], a["package"]) for a in assets][0] == ("windows", "x64", "setup")
    macs = [a for a in assets if a["os"] == "macos"]
    assert len(macs) == 4 and all(a["sha256"] and a["url"].startswith("/api/v1/files/") for a in macs)
    # The update zip goes by its own name: the Store scans uefn-ducky-update-*.zip as a release pack.
    assert "uefn-ducky-update-2.31.0-macos-arm64.zip" in sent
    assert all(n.startswith("linux-repo-2.31.0-") for n in sent if n.endswith(".dmg"))  # a .dmg goes as linux-repo-*


def test_an_old_app_zip_name_is_refused(pa, tmp_path) -> None:
    """1.2.531: the Store blocked UEFN-Ducky-<v>-macos-arm64.app.zip (hidden_characters)."""
    (tmp_path / "UEFN-Ducky-2.31.0-macos-arm64.app.zip").write_bytes(b"x")
    with pytest.raises(SystemExit, match="uefn-ducky-update-"):
        pa.macos_artifacts("2.31.0", tmp_path)


def test_macos_artifact_without_arch_is_refused(pa, tmp_path) -> None:
    (tmp_path / "UEFN-Ducky-2.31.0-macos.dmg").write_bytes(b"x")
    with pytest.raises(SystemExit, match="-macos-arm64 or -macos-x64"):
        pa.macos_artifacts("2.31.0", tmp_path)
