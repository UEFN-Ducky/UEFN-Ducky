"""Windows signing never ships an unsigned stable release by accident, and never puts the
PFX password on a command line."""

from __future__ import annotations

import importlib.util
import os
import subprocess
import sys
from pathlib import Path

import pytest

RELEASE = Path(__file__).resolve().parent


def _load(name: str):
    spec = importlib.util.spec_from_file_location(f"{name}_sign_test", RELEASE / f"{name}.py")
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


def test_require_with_signing_off_exits_non_zero(tmp_path):
    # "off" wins over any .env on this PC (signing_mode), so this needs no secrets either way.
    env = {**os.environ, "DUCKY_SIGN_PROVIDER": "off"}
    exe = tmp_path / "x.exe"
    exe.write_bytes(b"MZ")
    proc = subprocess.run(
        [sys.executable, str(RELEASE / "sign_windows.py"), "--require", str(exe)],
        capture_output=True, text=True, env=env, cwd=str(tmp_path), timeout=60,
    )
    assert proc.returncode == 2
    assert "No Windows code signing configured" in proc.stderr


def test_the_pfx_password_never_reaches_a_command_line(tmp_path, monkeypatch):
    sw = _load("sign_windows")
    pfx = tmp_path / "cert.pfx"
    pfx.write_bytes(b"pfx")
    monkeypatch.setenv("DUCKY_WINDOWS_PFX", str(pfx))
    monkeypatch.setenv("DUCKY_WINDOWS_PFX_PASSWORD", "s3cret")
    seen: dict = {}

    def run(cmd, **kw):
        seen["cmd"], seen["env"] = cmd, kw.get("env") or {}
        return subprocess.CompletedProcess(cmd, 0, stdout="A" * 40 + "\n", stderr="")

    monkeypatch.setattr(sw.subprocess, "run", run)
    assert sw._pfx_args() == ["/sha1", "A" * 40, "/s", "My"]
    assert "s3cret" not in " ".join(seen["cmd"])
    assert seen["env"]["DUCKY_PROBE_PW"] == "s3cret"


def test_a_stable_upload_refuses_an_unsigned_build(monkeypatch):
    monkeypatch.syspath_prepend(str(RELEASE))
    pa = _load("publish_app")
    with pytest.raises(SystemExit, match="Refusing a stable upload"):
        pa.refuse_unsigned_stable({"signed": "no"}, "stable", allow_unsigned=False)
    with pytest.raises(SystemExit):
        pa.refuse_unsigned_stable({}, "stable", allow_unsigned=False)
    pa.refuse_unsigned_stable({"signed": "yes"}, "stable", allow_unsigned=False)
    pa.refuse_unsigned_stable({"signed": "no"}, "beta", allow_unsigned=False)
    pa.refuse_unsigned_stable({"signed": "no"}, "stable", allow_unsigned=True)


def _fake_statuses(paths):
    """Stands in for Get-AuthenticodeSignature: a file that reads SIGNED is validly signed."""
    return {p: {"status": "Valid" if p.read_bytes() == b"SIGNED" else "NotSigned"} for p in paths}


def test_an_unsigned_dll_in_a_subfolder_is_found_and_a_signed_one_skipped(tmp_path):
    sw = _load("sign_windows")
    deep = tmp_path / "_internal" / "winpty"
    deep.mkdir(parents=True)
    (deep / "winpty.dll").write_bytes(b"MZ")
    (tmp_path / "_internal" / "vcruntime140.dll").write_bytes(b"SIGNED")  # Microsoft's
    (tmp_path / "_internal" / "_ssl.pyd").write_bytes(b"MZ")
    (tmp_path / "_internal" / "notes.txt").write_bytes(b"MZ")
    (tmp_path / "UEFN-Ducky.exe").write_bytes(b"MZ")
    found = sw.unsigned_program_files([tmp_path], statuses=_fake_statuses)
    assert sorted(p.relative_to(tmp_path).as_posix() for p in found) == [
        "UEFN-Ducky.exe", "_internal/_ssl.pyd", "_internal/winpty/winpty.dll",
    ]
    # A folder and a file inside it name that file once.
    again = sw.unsigned_program_files([tmp_path, tmp_path / "UEFN-Ducky.exe"], statuses=_fake_statuses)
    assert len(again) == 3


def test_the_signature_probe_never_inherits_powershell_7s_modules(tmp_path, monkeypatch):
    # sign-plugin.yml's check runs in PowerShell 7: with its PSModulePath a signed file read as Unknown.
    sw = _load("sign_windows")
    monkeypatch.setenv("PSModulePath", "C:/Program Files/PowerShell/7/Modules")
    seen = {}

    def run(cmd, **kw):
        seen.update(kw["env"])
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    sw.signature_statuses([tmp_path / "a.pyd"], run=run)
    assert "DUCKY_PROBE_LIST" in seen and not [k for k in seen if k.upper() == "PSMODULEPATH"]


def test_signing_goes_in_batches(tmp_path, monkeypatch):
    sw = _load("sign_windows")
    files = []
    for i in range(5):
        f = tmp_path / f"m{i}.dll"
        f.write_bytes(b"MZ")
        files.append(f)
    signed: list[list[str]] = []
    monkeypatch.setattr(sw, "sign_batch", lambda chunk, signtool: signed.append([p.name for p in chunk]))
    monkeypatch.setattr(sw, "verify_batch", lambda chunk, signtool: None)
    sw.sign_files(files, signtool=Path("signtool.exe"), batch=2)
    assert signed == [["m0.dll", "m1.dll"], ["m2.dll", "m3.dll"], ["m4.dll"]]


def test_one_signtool_run_names_every_file_of_its_batch(tmp_path, monkeypatch):
    sw = _load("sign_windows")
    monkeypatch.setenv("DUCKY_SIGN_PROVIDER", "signtool")
    monkeypatch.setenv("DUCKY_SIGNTOOL_EXTRA", "/a")
    a, b = tmp_path / "a.dll", tmp_path / "b.pyd"
    a.write_bytes(b"MZ")
    b.write_bytes(b"MZ")
    seen: list[list[str]] = []
    monkeypatch.setattr(sw.subprocess, "run", lambda cmd, **kw: seen.append(cmd))
    sw.sign_batch([a, b], signtool=Path("signtool.exe"))
    assert seen[0][-2:] == [str(a), str(b)]


def _plugin_zip(path: Path) -> None:
    import zipfile

    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("plugin.json", '{"id": "x", "compiled": true}')
        zf.writestr("backend/", b"")
        zf.writestr("backend/x_backend.pyd", b"MZ")
        zf.writestr("backend/vendor/deep/_speedups.pyd", b"MZ")
        zf.writestr("backend/vendor/python3.dll", b"SIGNED")  # Python's own, already signed
        zf.writestr("assets/icon.svg", b"<svg/>")


def test_the_plugin_zip_helper_picks_pyds_in_subfolders_and_skips_signed_ones(tmp_path):
    sw = _load("sign_windows")
    zip_path = tmp_path / "x-1.0.0-compiled.ducky-plugin.zip"
    _plugin_zip(zip_path)
    work = tmp_path / "work"
    work.mkdir()
    picked = sw.plugin_zip_programs(zip_path, work, statuses=_fake_statuses)
    assert sorted(p.relative_to(work).as_posix() for p in picked) == [
        "backend/vendor/deep/_speedups.pyd", "backend/x_backend.pyd",
    ]


def test_a_signed_plugin_zip_keeps_its_entries_in_order(tmp_path):
    import zipfile

    sw = _load("sign_windows")
    zip_path = tmp_path / "x-1.0.0-compiled.ducky-plugin.zip"
    _plugin_zip(zip_path)
    out = tmp_path / "out.zip"

    def sign(paths, signtool):
        for p in paths:
            p.write_bytes(b"SIGNED")

    names = sw.sign_plugin_zip(zip_path, out, signtool=Path("signtool.exe"), statuses=_fake_statuses, sign=sign)
    assert sorted(names) == ["backend/vendor/deep/_speedups.pyd", "backend/x_backend.pyd"]
    with zipfile.ZipFile(zip_path) as before, zipfile.ZipFile(out) as after:
        assert after.namelist() == before.namelist()
        assert after.read("backend/x_backend.pyd") == b"SIGNED"
        assert after.read("plugin.json") == before.read("plugin.json")


def test_a_plugin_zip_entry_outside_the_zip_is_refused(tmp_path):
    import zipfile

    sw = _load("sign_windows")
    bad = tmp_path / "bad.zip"
    with zipfile.ZipFile(bad, "w") as zf:
        zf.writestr("../evil.pyd", b"MZ")
    work = tmp_path / "work"
    work.mkdir()
    with pytest.raises(SystemExit, match="outside the zip"):
        sw.plugin_zip_programs(bad, work, statuses=_fake_statuses)
