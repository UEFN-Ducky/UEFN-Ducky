"""A stable release never ships a program file Windows does not accept as signed, and the
release's checks run the uncalled-Rust-function check after clippy."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path

import pytest

RELEASE = Path(__file__).resolve().parent


def _load(name: str):
    spec = importlib.util.spec_from_file_location(f"{name}_unsigned_test", RELEASE / f"{name}.py")
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


@pytest.fixture
def pa(monkeypatch):
    monkeypatch.syspath_prepend(str(RELEASE))
    return _load("publish_app")


def _fake_statuses(paths):
    """Stands in for Get-AuthenticodeSignature: a file that reads SIGNED is validly signed."""
    return {p: {"status": "Valid" if p.read_bytes() == b"SIGNED" else "NotSigned"} for p in paths}


def _build(dist: Path, version: str, *, unsigned_dll: bool) -> None:
    app = dist / f"UEFN-Ducky-{version}"
    (app / "_internal" / "av").mkdir(parents=True)
    (app / "UEFN-Ducky.exe").write_bytes(b"SIGNED")
    (app / "_internal" / "python313.dll").write_bytes(b"SIGNED")
    (app / "_internal" / "av" / "avcodec-61.dll").write_bytes(b"MZ" if unsigned_dll else b"SIGNED")
    (dist / f"UEFN-Ducky-Setup-{version}.exe").write_bytes(b"SIGNED")


def _counted(pa, dist: Path, version: str) -> dict:
    sw = _load("sign_windows")
    pa._on_windows = lambda: True  # pa is loaded fresh for each test

    def find(places):
        return sw.unsigned_program_files(places, statuses=_fake_statuses)

    return {"version": version, "signed": "yes",
            "unsigned": json.dumps(pa.unsigned_build_files(version, dist=dist, find=find))}


def test_one_unsigned_dll_stops_a_stable_release_and_names_it(pa, tmp_path):
    _build(tmp_path, "1.2.553", unsigned_dll=True)
    built = _counted(pa, tmp_path, "1.2.553")
    with pytest.raises(SystemExit) as stop:
        pa.refuse_unsigned_files(built, "stable", allow_unsigned=False)
    assert "Refusing a stable upload: 1 program file(s)" in str(stop.value)
    assert "UEFN-Ducky-1.2.553/_internal/av/avcodec-61.dll" in str(stop.value)


def test_a_build_with_every_file_signed_goes_through(pa, tmp_path, capsys):
    _build(tmp_path, "1.2.553", unsigned_dll=False)
    built = _counted(pa, tmp_path, "1.2.553")
    assert json.loads(built["unsigned"]) == []
    pa.refuse_unsigned_files(built, "stable", allow_unsigned=False)
    assert "every program file of the build is signed" in capsys.readouterr().out


def test_beta_and_allow_unsigned_only_warn(pa, tmp_path, capsys):
    _build(tmp_path, "1.2.553", unsigned_dll=True)
    built = _counted(pa, tmp_path, "1.2.553")
    pa.refuse_unsigned_files(built, "beta", allow_unsigned=False)
    pa.refuse_unsigned_files(built, "stable", allow_unsigned=True)
    out = capsys.readouterr().out
    assert out.count("WARNING: 1 program file(s)") == 2
    assert "avcodec-61.dll" in out


def _cargo_steps(pa, tmp_path, monkeypatch, *, fail: str = "") -> list[str]:
    """run_cargo_tests with a fake cargo: the steps it runs, in order."""
    manifest = tmp_path / "native_launcher" / "Cargo.toml"
    manifest.parent.mkdir(parents=True)
    manifest.write_text("[workspace]\n", encoding="utf-8")
    (tmp_path / "release").mkdir()
    (tmp_path / "release" / "unused_rust.py").write_text("", encoding="utf-8")
    monkeypatch.setattr(pa, "ROOT", tmp_path)
    monkeypatch.setattr(pa.shutil, "which", lambda name: "cargo")
    steps: list[str] = []

    def run(cmd, **kwargs):
        cmd = [str(c) for c in cmd]
        step = "unused_rust" if cmd[-1] == "release/unused_rust.py" else cmd[1]
        steps.append(step)
        if step == "unused_rust":
            assert kwargs.get("cwd") == str(tmp_path)  # from the repo's root, no arguments

        class Done:
            returncode = 1 if step == fail else 0

        return Done()

    monkeypatch.setattr(pa.subprocess, "run", run)
    pa.run_cargo_tests(manifest)
    return steps


def test_the_uncalled_function_check_runs_after_clippy_on_windows(pa, tmp_path, monkeypatch):
    monkeypatch.setattr(pa, "_on_windows", lambda: True)
    assert _cargo_steps(pa, tmp_path, monkeypatch) == ["clippy", "unused_rust", "test"]


def test_the_uncalled_function_check_is_skipped_off_windows(pa, tmp_path, monkeypatch, capsys):
    monkeypatch.setattr(pa, "_on_windows", lambda: False)
    assert _cargo_steps(pa, tmp_path, monkeypatch) == ["clippy", "test"]
    assert "uncalled Rust functions: skipped (Windows only)" in capsys.readouterr().out


def test_an_uncalled_function_stops_the_release_like_clippy(pa, tmp_path, monkeypatch):
    monkeypatch.setattr(pa, "_on_windows", lambda: True)
    with pytest.raises(SystemExit, match="found Rust functions nobody calls"):
        _cargo_steps(pa, tmp_path, monkeypatch, fail="unused_rust")


def test_a_missing_check_script_warns_and_the_tests_still_run(pa, tmp_path, monkeypatch, capsys):
    monkeypatch.setattr(pa, "_on_windows", lambda: True)
    monkeypatch.setattr(pa, "ROOT", tmp_path)
    ran: list = []
    monkeypatch.setattr(pa.subprocess, "run", lambda cmd, **kw: ran.append(cmd))
    pa.run_unused_rust()
    assert ran == []
    assert "unused_rust.py is missing" in capsys.readouterr().out


def test_no_cargo_skips_clippy_and_the_check_together(pa, tmp_path, monkeypatch):
    monkeypatch.setattr(pa, "_on_windows", lambda: True)
    monkeypatch.setattr(pa.shutil, "which", lambda name: None)
    ran: list = []
    monkeypatch.setattr(pa.subprocess, "run", lambda cmd, **kw: ran.append(cmd))
    manifest = tmp_path / "Cargo.toml"
    manifest.write_text("[workspace]\n", encoding="utf-8")
    pa.run_cargo_tests(manifest)
    assert ran == []


def _both_chips(dist: Path, version: str) -> None:
    _build(dist, version, unsigned_dll=True)
    arm = dist / "arm64" / f"UEFN-Ducky-{version}"
    arm.mkdir(parents=True)
    (arm / "UEFN-Ducky.exe").write_bytes(b"MZ")
    (dist / f"UEFN-Ducky-Setup-{version}-arm64.exe").write_bytes(b"SIGNED")


def _find(places):
    return _load("sign_windows").unsigned_program_files(places, statuses=_fake_statuses)


def test_the_count_covers_each_windows_chip_of_the_release(pa, tmp_path, monkeypatch):
    monkeypatch.setattr(pa, "_on_windows", lambda: True)
    _both_chips(tmp_path, "1.2.553")
    x64 = "UEFN-Ducky-1.2.553/_internal/av/avcodec-61.dll"
    arm = "arm64/UEFN-Ducky-1.2.553/UEFN-Ducky.exe"
    count = lambda platform: pa.unsigned_build_files("1.2.553", platform=platform, dist=tmp_path, find=_find)  # noqa: E731
    assert count("all") == [x64, arm]
    assert count("windows-x64") == [x64]
    assert count("windows-arm64") == [arm]


@pytest.mark.parametrize("platform", ["linux-x64", "linux-arm64", "macos-x64", "macos-arm64"])
def test_linux_and_macos_releases_have_nothing_to_count(pa, tmp_path, monkeypatch, platform):
    monkeypatch.setattr(pa, "_on_windows", lambda: True)
    _both_chips(tmp_path, "1.2.553")

    def find(places):
        raise AssertionError("nothing is probed for a release without Windows files")

    assert pa.unsigned_build_files("1.2.553", platform=platform, dist=tmp_path, find=find) is None


def test_a_pc_that_is_not_windows_counts_nothing(pa, tmp_path, monkeypatch):
    monkeypatch.setattr(pa, "_on_windows", lambda: False)
    _both_chips(tmp_path, "1.2.553")
    assert pa.unsigned_build_files("1.2.553", dist=tmp_path, find=_find) is None


def test_every_platform_has_a_count_answer(pa):
    # A new platform in REQUIRED_ASSETS must say whether it carries Windows files.
    windows = {p for p in pa.RELEASE_PLATFORMS if p == "all" or p.startswith("windows-")}
    assert set(pa._WINDOWS_CHIPS) == windows


@pytest.mark.parametrize(
    ("platform", "tag"),
    [
        ("windows-x64", "v1.2.553-windows-x64"),
        ("windows-arm64", "v1.2.553-windows-arm64"),
        ("linux-x64", "v1.2.553-linux-x64"),
        ("linux-arm64", "v1.2.553-linux-arm64"),
        ("macos-x64", "v1.2.553-macos-x64"),
        ("macos-arm64", "v1.2.553-macos-arm64"),
        ("all", "v1.2.553-windows"),
    ],
)
def test_each_release_tags_its_commit_with_its_own_name(pa, monkeypatch, platform, tag):
    import sys
    import types

    calls: list[tuple] = []
    fake = types.SimpleNamespace(commit_and_push_before_publish=lambda *a: calls.append(a))
    monkeypatch.setitem(sys.modules, "commit_before_store", fake)
    monkeypatch.setattr(pa, "read_version", lambda: "1.2.552")
    monkeypatch.setattr(pa, "write_version", lambda version: None)
    monkeypatch.setattr(pa, "notes_from_git", lambda: "Notes.")
    assert pa.commit_release_version("1.2.553", platform) is True
    assert calls == [(pa.ROOT, "Notes.", tag)]


def test_the_six_releases_never_share_a_tag(pa):
    six = [p for p in pa.RELEASE_PLATFORMS if p != "all"]
    assert len(six) == 6
    assert len({pa.release_tag_name("1.2.553", p) for p in six}) == 6


def test_a_record_from_before_the_count_only_warns(pa, capsys):
    # The build step of the same commit always counts; only an older record lacks the list.
    pa.refuse_unsigned_files({"signed": "yes"}, "stable", allow_unsigned=False)
    assert "did not count its unsigned program files" in capsys.readouterr().out
