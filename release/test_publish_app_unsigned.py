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


def test_a_record_from_before_the_count_only_warns(pa, capsys):
    # The build step of the same commit always counts; only an older record lacks the list.
    pa.refuse_unsigned_files({"signed": "yes"}, "stable", allow_unsigned=False)
    assert "did not count its unsigned program files" in capsys.readouterr().out
