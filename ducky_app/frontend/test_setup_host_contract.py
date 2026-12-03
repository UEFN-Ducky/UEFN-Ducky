"""Installer host / engine names must survive the panel process sweep, and the host takes
the in-app update's argv (Ducky-Backend, api/update_setup.rs) silently."""

from __future__ import annotations

import re
from pathlib import Path

import pytest

from frontend.app_paths import (
    exe_name_matches,
    kill_process_ps_filter,
    process_name_matches,
)

ROOT = Path(__file__).resolve().parents[2]
HOST = ROOT / "release" / "installer" / "host"
SETUP_RS = ROOT / "native_launcher" / "crates" / "backend" / "src" / "api" / "update_setup.rs"


def test_panel_exe_still_matches() -> None:
    assert exe_name_matches("UEFN-Ducky.exe")
    assert exe_name_matches("UEFN-Ducky-1.1.92.exe")
    assert process_name_matches("UEFN-Ducky")
    assert process_name_matches("UEFN-Ducky-1.1.92")
    assert process_name_matches("UEFN-Ducky_bridge")


def test_setup_host_and_engine_survive_sweep() -> None:
    assert not exe_name_matches("UEFN-Ducky-Setup.exe")
    assert not exe_name_matches("UEFN-Ducky-Setup-1.1.92.exe")
    assert not exe_name_matches("Setup-engine.exe")
    assert not process_name_matches("UEFN-Ducky-Setup")
    assert not process_name_matches("UEFN-Ducky-Setup-1.1.92")
    assert not process_name_matches("Setup-engine")
    filt = kill_process_ps_filter()
    assert "UEFN-Ducky*" in filt
    assert "UEFN-Ducky-Setup*" in filt
    assert "-notlike" in filt


def test_setup_host_source_forwards_silent_flags() -> None:
    root = Path(__file__).resolve().parents[2]
    engine = (root / "release" / "installer" / "host" / "Engine.cs").read_text(encoding="utf-8")
    iss = (root / "release" / "installer" / "UEFN-Ducky.iss").read_text(encoding="utf-8")
    assert 'ExeName = "Setup-engine.exe"' in engine
    for flag in (
        "/VERYSILENT",
        "/SUPPRESSMSGBOXES",
        "/NORESTART",
        "/CLOSEAPPLICATIONS",
        "/FORCECLOSEAPPLICATIONS",
        "/CURRENTUSER",
        "/ALLUSERS",
        "/NOLAUNCH",
    ):
        assert flag in engine
    assert "OutputBaseFilename=Setup-engine" in iss
    assert "CmdLineSwitch('/NOLAUNCH')" in iss
    assert "setup-progress.txt" in iss
    assert "UEFN-Ducky-Setup-" not in iss.split("OutputBaseFilename", 1)[1][:80]


def test_host_treats_updater_argv_as_silent_and_forwards_it() -> None:
    """HostArgs.IsSilent keys on /VERYSILENT; Run() passes the args through untouched."""
    host_args = (HOST / "HostArgs.cs").read_text(encoding="utf-8")
    program = (HOST / "Program.cs").read_text(encoding="utf-8")
    engine = (HOST / "Engine.cs").read_text(encoding="utf-8")
    assert '"/VERYSILENT"' in host_args and '"/SILENT"' in host_args
    assert "OrdinalIgnoreCase" in host_args
    # Silent branch is taken before any window, WebView2 or message box.
    main = program.split("static int Main", 1)[1].split("static int Silent", 1)[0]
    assert main.index("HostArgs.IsSilent(args)") < main.index("AssemblyResolve")
    silent = program.split("static int Silent", 1)[1].split("static int Go", 1)[0]
    assert "MessageBox" not in silent and "Engine.Run(args)" in silent
    run = engine.split("public static int Run(", 1)[1].split("public static Process Start(", 1)[0]
    assert "Wait(Start(path, args), path)" in run
    assert "Arguments = HostArgs.Join(args)" in engine
    assert '"/VERYSILENT"' in SETUP_RS.read_text(encoding="utf-8")


def test_same_appid_everywhere() -> None:
    from frontend.install_info import INNO_APP_ID, UNINSTALL_KEY

    iss = (ROOT / "release" / "installer" / "UEFN-Ducky.iss").read_text(encoding="utf-8")
    engine = (HOST / "Engine.cs").read_text(encoding="utf-8")
    guid = re.search(r'#define MyAppId "([0-9A-F-]+)"', iss).group(1)
    assert INNO_APP_ID == "{" + guid + "}"
    assert UNINSTALL_KEY.split("\\")[-1] == "{" + guid + "}_is1"
    assert "{" + guid + "}_is1" in engine
    assert guid == "EAD694ED-E221-40B0-909B-AFFD7F683C9E"  # never changes


def test_handoff_event_name_matches_host() -> None:
    engine = (HOST / "Engine.cs").read_text(encoding="utf-8")
    m = re.search(r'HandoffEventName\(int hostPid\) => @"([^"]+)" \+ hostPid', engine)
    assert m, "host must name the event as the update expects"
    assert f'format!("{m.group(1)}{{pid}}")'.replace("\\", "\\\\") in SETUP_RS.read_text(encoding="utf-8")


def _dotnet() -> str | None:
    import os
    import shutil

    candidates = [
        Path.home() / "AppData" / "Local" / "Microsoft" / "dotnet" / "dotnet.exe",
        Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "dotnet" / "dotnet.exe",
    ]
    for path in candidates:
        if path.is_file():
            return str(path)
    return shutil.which("dotnet")


@pytest.mark.windows_only("the .NET Setup host is the Windows installer")
def test_setup_host_self_check() -> None:
    """Builds and runs release/installer/host.tests (pure host logic, never an installer)."""
    import subprocess

    import pytest

    dotnet = _dotnet()
    if not dotnet:
        pytest.skip(".NET SDK not installed")
    project = Path(__file__).resolve().parents[2] / "release" / "installer" / "host.tests"
    try:
        done = subprocess.run(
            [dotnet, "run", "--project", str(project), "-c", "Release", "--nologo"],
            capture_output=True,
            text=True,
            timeout=300,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        pytest.skip(f".NET SDK unusable here: {exc}")
    if "host self-check:" not in done.stdout and done.returncode != 0 and "SDK" in (done.stdout + done.stderr):
        pytest.skip(".NET 8 SDK missing")
    assert done.returncode == 0, done.stdout + done.stderr
    assert ", 0 failed" in done.stdout
