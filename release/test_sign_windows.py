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
