"""The installer ships, signs and closes the native launcher (Ducky-Launcher.exe), and its
shortcuts and Open with commands start it; AppId, icons and uninstall are unchanged."""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

import pytest

RELEASE = Path(__file__).resolve().parent
ISS = (RELEASE / "installer" / "UEFN-Ducky.iss").read_text(encoding="utf-8")

# Pinned lines: an update must keep the same AppId, payload entry, shortcuts and uninstall
# key, or Windows sees a second app (or loses the launcher beside UEFN-Ducky.exe).
PINNED = [
    '#define MyAppId "EAD694ED-E221-40B0-909B-AFFD7F683C9E"',
    "AppId={{{#MyAppId}}",
    '#define MyAppExeName "UEFN-Ducky.exe"',
    'Source: "{#MyAppDir}\\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs',
    'UninstallDisplayIcon={app}\\{#MyAppExeName}',
    "  UninstallRegKey = 'Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{{#MyAppId}}_is1';",
]


def test_pinned_lines_are_unchanged():
    lines = ISS.splitlines()
    for line in PINNED:
        assert line in lines, line


# The launch lines before the Repoint, exactly as 1.2.47x shipped them.
PINNED_TARGETS = [
    'Name: "{autoprograms}\\{#MyAppName}"; Filename: "{app}\\{#MyAppExeName}"',
    'Name: "{autodesktop}\\{#MyAppName}"; Filename: "{app}\\{#MyAppExeName}"; Tasks: desktopicon',
    'Root: HKA; Subkey: "Software\\Classes\\Applications\\{#MyAppExeName}\\shell\\open\\command"; ValueType: string; ValueName: ""; ValueData: """{app}\\{#MyAppExeName}"" ""%1"""',
    'Root: HKA; Subkey: "Software\\Classes\\*\\shell\\UEFNDucky\\command"; ValueType: string; ValueName: ""; ValueData: """{app}\\{#MyAppExeName}"" ""%1"""',
]


def _repointed(line: str) -> str:
    """The pinned line with only its target swapped (shortcuts keep the app's icon)."""
    if line.startswith("Name:"):
        return line.replace(
            'Filename: "{app}\\{#MyAppExeName}"',
            'Filename: "{app}\\{#MyLauncherExeName}"; IconFilename: "{app}\\{#MyAppExeName}"',
        )
    return line.replace('"""{app}\\{#MyAppExeName}""', '"""{app}\\{#MyLauncherExeName}""')


def test_launch_lines_differ_from_the_pinned_copy_only_in_their_target():
    lines = ISS.splitlines()
    # The launcher runs as UEFN-Ducky.exe (one Task Manager app with its backend and plugin host).
    assert '#define MyLauncherExeName "UEFN-Ducky.exe"' in lines
    for old in PINNED_TARGETS:
        assert old not in lines, old
        assert _repointed(old) in lines, _repointed(old)
    # Key names, icons and the friendly name stay on UEFN-Ducky.exe.
    for keep in ("Applications\\{#MyAppExeName}\\DefaultIcon", "*\\OpenWithList\\{#MyAppExeName}",
                 'ValueName: "Icon"; ValueData: "{app}\\{#MyAppExeName}"'):
        assert keep in ISS, keep
    # The finish-page launch starts the launcher too.
    assert "ExpandConstant('{app}\\{#MyLauncherExeName}')" in ISS


def test_a_test_build_never_replaces_an_installed_ducky_silently():
    """Only the publish flow defines DuckySign (signed). Every other build refuses a silent
    install over an installed Ducky and asks a person first (Dec 9 2026: an agent ran its own
    build with /VERYSILENT over the owner's app)."""
    assert ISS.count("function InitializeSetup") == 1
    guard = ISS.split("#ifndef DuckySign", 1)[1].split("#endif", 1)[0]
    assert "function InitializeSetup(): Boolean;" in guard
    assert "if not IsUpgrade() then" in guard and "if WizardSilent then" in guard
    assert "Result := False;" in guard and "MB_DEFBUTTON2" in guard


def test_verify_accepts_this_script_and_rejects_the_old_targets():
    vip = _vip()
    vip.check_launch_targets(ISS)
    old = ISS
    for line in PINNED_TARGETS:
        old = old.replace(_repointed(line), line)
    with pytest.raises(RuntimeError, match="does not start"):
        vip.check_launch_targets(old)
    with pytest.raises(RuntimeError, match="MyLauncherExeName"):
        vip.check_launch_targets(ISS.replace('MyLauncherExeName "UEFN-Ducky.exe"', 'MyLauncherExeName "Ducky-Launcher.exe"'))


@pytest.mark.parametrize("gone", ["UEFN-Ducky.exe", "Ducky-Launcher.exe", "WebView2Loader.dll"])
def test_verify_fails_without_either_root_file(tmp_path, gone):
    vip, app = _vip(), _extracted(tmp_path, True)  # app/ is the install root
    (app / gone).unlink()
    with pytest.raises(RuntimeError, match="missing|without"):
        vip.check_launcher(app, "1.2.3", signed=False, run=_Ran("1.2.3"))


def test_launcher_is_optional_no_named_file_entry():
    # It rides the whole-folder entry: a build without it still packs (no missing-file error).
    sources = "".join(l for l in ISS.splitlines() if l.startswith("Source:"))
    assert "Ducky-Launcher.exe" not in sources and "WebView2Loader.dll" not in sources


def test_close_kills_the_launcher_with_the_app_and_bridge():
    kill = next(l for l in ISS.splitlines() if "taskkill.exe" in l)
    # Ducky-Backend.exe: an old backend left running kept the old tool server for an hour
    # Ducky-Sandbox-Exec.exe: a sandbox terminal's walls helper, run from the app folder
    for name in ("UEFN-Ducky.exe", "UEFN-Ducky-Bridge.exe", "Ducky-Launcher.exe", "Ducky-Backend.exe", "Ducky-Sandbox-Exec.exe"):
        assert f"/IM {name}" in kill
    assert "/T" not in kill.split("'")[3]  # never the process tree: Setup is Ducky's child


def _publish_app():
    sys.path.insert(0, str(RELEASE))
    spec = importlib.util.spec_from_file_location("publish_app_installer_test", RELEASE / "publish_app.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _touch(path: Path) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"MZ")


def test_signer_gets_every_payload_exe_including_the_launcher(tmp_path, monkeypatch):
    pub = _publish_app()
    monkeypatch.setattr(pub, "ROOT", tmp_path)
    app = tmp_path / "dist" / "UEFN-Ducky-1.2.3"
    for name in ("UEFN-Ducky.exe", "UEFN-Ducky-Bridge.exe", "Ducky-Launcher.exe", "WebView2Loader.dll"):
        _touch(app / name)
    # The Microsoft-signed WebView2Loader.dll is never re-signed: only EXEs go to the signer.
    assert [p.name for p in pub.payload_exes("1.2.3")] == [
        "Ducky-Launcher.exe", "UEFN-Ducky-Bridge.exe", "UEFN-Ducky.exe",
    ]


def test_signer_gets_the_python_app_in_host_too(tmp_path, monkeypatch):
    pub = _publish_app()
    monkeypatch.setattr(pub, "ROOT", tmp_path)
    app = tmp_path / "dist" / "UEFN-Ducky-1.2.3"
    for name in ("UEFN-Ducky.exe", "Ducky-Launcher.exe", "Ducky-Backend.exe", "host/UEFN-Ducky.exe", "host/UEFN-Ducky-Bridge.exe"):
        _touch(app / name)
    # sorted here: WindowsPath sorts without case, PosixPath with it; the signer needs no order
    assert sorted(p.relative_to(app).as_posix() for p in pub.payload_exes("1.2.3")) == [
        "Ducky-Backend.exe", "Ducky-Launcher.exe", "UEFN-Ducky.exe", "host/UEFN-Ducky-Bridge.exe", "host/UEFN-Ducky.exe",
    ]


def test_signer_list_without_the_launcher_still_works(tmp_path, monkeypatch):
    pub = _publish_app()
    monkeypatch.setattr(pub, "ROOT", tmp_path)
    app = tmp_path / "dist" / "UEFN-Ducky-1.2.3"
    _touch(app / "UEFN-Ducky.exe")
    assert [p.name for p in pub.payload_exes("1.2.3")] == ["UEFN-Ducky.exe"]


# --- update pack ---------------------------------------------------------------


def _update_pack():
    spec = importlib.util.spec_from_file_location("update_pack_installer_test", RELEASE / "update_pack.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _pack(tmp_path: Path, *, launcher: bool) -> dict:
    app = tmp_path / "UEFN-Ducky-1.2.3"
    _touch(app / "UEFN-Ducky.exe")
    _touch(app / "_internal" / "base.dll")
    if launcher:
        _touch(app / "Ducky-Launcher.exe")
        _touch(app / "WebView2Loader.dll")
    out = tmp_path / "dist"
    out.mkdir()
    return _update_pack().build_update_pack(app, "1.2.3", out)[2]


def test_pack_carries_the_launcher_marked_optional(tmp_path):
    files = {e["path"]: e for e in _pack(tmp_path, launcher=True)["files"]}
    assert files["Ducky-Launcher.exe"]["optional"] is True
    assert files["WebView2Loader.dll"]["optional"] is True
    assert "optional" not in files["UEFN-Ducky.exe"] and "optional" not in files["_internal/base.dll"]


def test_pack_without_the_launcher_has_no_entry(tmp_path):
    files = _pack(tmp_path, launcher=False)["files"]
    assert [e["path"] for e in files] == ["UEFN-Ducky.exe", "_internal/base.dll"]


# --- verify_installer_panel: the extracted launcher ----------------------------------

def _vip():
    spec = importlib.util.spec_from_file_location("vip_installer_test", RELEASE / "verify_installer_panel.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class _Ran:
    def __init__(self, stdout: str, code: int = 0):
        self.stdout, self.stderr, self.returncode, self.calls, self.env = stdout, "", code, [], {}

    def __call__(self, cmd, **kw):
        self.calls.append(cmd)
        self.env = kw.get("env") or {}
        return self


def _extracted(tmp_path: Path, launcher: bool) -> Path:
    app = tmp_path / "app"
    _touch(app / "UEFN-Ducky.exe")
    if launcher:
        _touch(app / "Ducky-Launcher.exe")
        _touch(app / "WebView2Loader.dll")
    return app


def test_the_shipped_backend_runs_the_app_checks(tmp_path):
    vip, app = _vip(), _extracted(tmp_path, True)
    with pytest.raises(RuntimeError, match="Ducky-Backend.exe missing"):
        vip.check_backend(app, run=_Ran("3 passed"))
    _touch(app / "Ducky-Backend.exe")
    run = _Ran("9 passed")
    vip.check_backend(app, run=run)
    assert run.env["DUCKY_BACKEND_EXE"] == str(app / "Ducky-Backend.exe")
    assert all(t in run.calls[0] for t in vip.SHIPPED_BACKEND_TESTS)
    # A failure, or a skip (the backend was never asked), stops the upload.
    for ran in (_Ran("1 failed", 1), _Ran("2 passed, 1 skipped")):
        with pytest.raises(RuntimeError, match="app checks"):
            vip.check_backend(app, run=ran)


def test_launcher_without_its_dll_fails(tmp_path):
    vip, app, run = _vip(), _extracted(tmp_path, True), _Ran("1.2.3")
    (app / "WebView2Loader.dll").unlink()
    with pytest.raises(RuntimeError, match="WebView2Loader.dll"):
        vip.check_launcher(app, "1.2.3", signed=False, run=run)
    assert run.calls == []


def test_launcher_present_signed_and_version_matches(tmp_path):
    vip, app, run = _vip(), _extracted(tmp_path, True), _Ran("1.2.3\r\n")
    vip.check_launcher(app, "1.2.3", signed=True, run=run, signature=lambda p: "Valid")
    assert run.calls == [[str(app / "UEFN-Ducky.exe"), "--version"], [str(app / "Ducky-Launcher.exe"), "--version"]]


def test_launcher_unsigned_fails_when_signing_is_expected(tmp_path):
    vip, app = _vip(), _extracted(tmp_path, True)
    with pytest.raises(RuntimeError, match="not signed"):
        vip.check_launcher(app, "1.2.3", signed=True, run=_Ran("1.2.3"), signature=lambda p: "NotSigned")
    # An unsigned release never asks for the signature.
    vip.check_launcher(app, "1.2.3", signed=False, run=_Ran("1.2.3"), signature=None)


@pytest.mark.parametrize("stdout,code", [("1.2.2", 0), ("1.2.3", 1), ("", 0)])
def test_launcher_wrong_version_or_exit_fails(tmp_path, stdout, code):
    vip, app = _vip(), _extracted(tmp_path, True)
    with pytest.raises(RuntimeError, match="--version"):
        vip.check_launcher(app, "1.2.3", signed=False, run=_Ran(stdout, code))


def test_launcher_absent_always_fails(tmp_path):
    vip, app, run = _vip(), _extracted(tmp_path, False), _Ran("1.2.3")
    with pytest.raises(RuntimeError, match="missing"):
        vip.check_launcher(app, "1.2.3", signed=False, run=run)
    assert run.calls == []


def test_the_release_is_not_gated_on_the_unread_launcher_setting():
    vip = _vip()
    assert not hasattr(vip, "check_default_off") and not hasattr(vip, "check_default_launcher")


@pytest.mark.parametrize("status,want", [("Valid", True), ("NotSigned", False), ("Unknown", False)])
def test_signature_expected_exactly_when_the_app_exe_is_signed(tmp_path, status, want):
    vip, app = _vip(), _extracted(tmp_path, True)
    seen = []
    assert vip.expect_signed(app, None, signature=lambda p: seen.append(p.name) or status) is want
    assert seen == ["UEFN-Ducky.exe"]


def test_signed_flag_overrides_the_auto_decision(tmp_path):
    vip, app = _vip(), _extracted(tmp_path, True)
    never = lambda p: pytest.fail("signature probed despite the flag")  # noqa: E731
    assert vip.expect_signed(app, False, signature=never) is False
    assert vip.expect_signed(app, True, signature=never) is True


def test_cli_passes_only_the_flags_given(tmp_path, monkeypatch):
    vip, got = _vip(), []
    monkeypatch.setattr(vip, "verify", lambda extractor, engine, **kw: got.append(kw))
    tool = str(tmp_path / "innoextract.exe")
    for argv in ([], ["--no-expect-signed"]):
        monkeypatch.setattr(sys, "argv", ["verify_installer_panel.py", "--extractor", tool, *argv])
        vip.main()
    assert got == [{}, {"signed": False}]


@pytest.mark.parametrize("flag", ["--no-require-launcher", "--require-launcher", "--allow-no-launcher"])
def test_there_is_no_launcher_opt_out_flag(tmp_path, monkeypatch, flag):
    vip = _vip()
    monkeypatch.setattr(vip, "verify", lambda *a, **k: pytest.fail("ran despite an unknown flag"))
    monkeypatch.setattr(sys, "argv", ["verify_installer_panel.py", "--extractor", str(tmp_path / "x.exe"), flag])
    with pytest.raises(SystemExit) as stop:
        vip.main()
    assert stop.value.code == 2


def test_app_version_reads_the_repo_init(tmp_path):
    init = tmp_path / "ducky_app" / "frontend" / "__init__.py"
    init.parent.mkdir(parents=True)
    init.write_text('"""x"""\n__version__ = "1.2.471"\n', encoding="utf-8")
    assert _vip().app_version(tmp_path) == "1.2.471"


def test_installer_script_is_ascii():
    # Windows PowerShell 5.1 reads a BOM-less .ps1 as cp1252: an em dash ends in 0x94 (a
    # closing quote there), which swallowed the $Wv2Dir assignment on the GitHub runner.
    data = (RELEASE / "installer" / "make_release_installer.ps1").read_bytes()
    assert data.isascii(), [i + 1 for i, line in enumerate(data.splitlines()) if not line.isascii()]
