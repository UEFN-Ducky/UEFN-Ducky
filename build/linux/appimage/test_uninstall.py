"""AppRun --install-integration / --uninstall [--purge] in a throwaway HOME."""

import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import build_appimage as ba  # noqa: E402


def _bash() -> str | None:
    if os.name == "nt":  # Git Bash, never WSL's System32\bash.exe
        git_bash = Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "Git" / "bin" / "bash.exe"
        return str(git_bash) if git_bash.is_file() else None
    return shutil.which("bash")


BASH = _bash()
pytestmark = pytest.mark.skipif(BASH is None, reason="bash not installed")


@pytest.fixture
def appdir(tmp_path: Path) -> Path:
    app = tmp_path / "build" / "uefn-ducky"
    (app / "_internal").mkdir(parents=True)
    for name in ("uefn-ducky", "uefn-ducky-bridge", "Ducky-Launcher", "_internal/libportaudio.so.2"):
        (app / name).write_bytes(b"\x7fELF")
    try:
        return ba.assemble_appdir(app, tmp_path / "AppDir")
    except OSError:
        pytest.skip("symlinks unavailable")


DESKTOP_TOOLS = ("xdg-mime", "update-desktop-database", "gtk-update-icon-cache")


def _run(appdir: Path, home: Path, *args: str) -> str:
    env = {k: v for k, v in os.environ.items() if not k.startswith("XDG_")}
    env.update(HOME=str(home), APPIMAGE=str(home / "Apps" / "UEFN Ducky.AppImage"))
    # The desktop tools are no-op stubs ahead of PATH, so the result never depends on what the
    # runner has installed. (Dropping their folders from PATH also dropped /usr/bin: no mkdir.)
    stubs = home.parent / "stub-bin"
    stubs.mkdir(exist_ok=True)
    for tool in DESKTOP_TOOLS:
        (stubs / tool).write_bytes(b"#!/bin/sh\nexit 0\n")
        (stubs / tool).chmod(0o755)
    env["PATH"] = os.pathsep.join([str(stubs), env.get("PATH", "")])
    proc = subprocess.run([BASH, str(appdir / "AppRun"), *args], env=env, capture_output=True, text=True, timeout=60)
    assert proc.returncode == 0, proc.stderr
    assert "command not found" not in proc.stderr, proc.stderr
    return proc.stdout


def _tree(home: Path) -> list[str]:
    return sorted(p.relative_to(home).as_posix() for p in home.rglob("*"))


def _home(tmp_path: Path) -> Path:
    home = tmp_path / "home"
    chats = home / ".local" / "share" / "UEFN-Ducky" / "chats"
    chats.mkdir(parents=True)
    (chats / "keep.json").write_text("{}", encoding="utf-8")
    (home / ".cache" / "UEFN-Ducky").mkdir(parents=True)
    (home / ".cache" / "UEFN-Ducky" / "search.bin").write_bytes(b"x")
    # What the app adds itself: autostart (frontend/autostart.py) and the link handler (xdg-mime).
    (home / ".config" / "autostart").mkdir(parents=True)
    (home / ".config" / "autostart" / "uefn-ducky.desktop").write_text("[Desktop Entry]\n", encoding="utf-8")
    (home / ".config" / "mimeapps.list").write_text(
        "[Default Applications]\nx-scheme-handler/uefn-ducky=uefn-ducky.desktop\ntext/html=firefox.desktop\n",
        encoding="utf-8")
    return home


def test_install_then_uninstall_keeps_only_user_data(appdir: Path, tmp_path: Path) -> None:
    home = _home(tmp_path)
    _run(appdir, home, "--install-integration")
    entry = home / ".local" / "share" / "applications" / "uefn-ducky.desktop"
    text = entry.read_text(encoding="utf-8")
    # Same Exec line the app writes on its next start (no churn between the two): the path has a
    # space, so it is quoted (native_launcher/crates/autostart, desktop_exec_quote).
    quoted = re.sub(r'(["`$\\])', r"\\\1", str(home / "Apps" / "UEFN Ducky.AppImage"))
    assert f'Exec="{quoted}" %U\n' in text
    assert (home / ".local/share/icons/hicolor/256x256/apps/uefn-ducky.png").is_file()

    out = _run(appdir, home, "--uninstall")
    assert "Chats and settings stay" in out
    assert _tree(home) == [
        ".cache", ".config", ".config/mimeapps.list",
        ".local", ".local/share", ".local/share/UEFN-Ducky",
        ".local/share/UEFN-Ducky/chats", ".local/share/UEFN-Ducky/chats/keep.json",
    ]
    # Only Ducky's handler line goes; the person's other defaults stay.
    assert (home / ".config" / "mimeapps.list").read_text(encoding="utf-8") == (
        "[Default Applications]\ntext/html=firefox.desktop\n")


def test_purge_also_deletes_chats_settings_and_caches(appdir: Path, tmp_path: Path) -> None:
    home = _home(tmp_path)
    (home / ".config" / "UEFN-Ducky").mkdir()
    _run(appdir, home, "--install-integration")
    _run(appdir, home, "--uninstall", "--purge")
    assert _tree(home) == [".cache", ".config", ".config/mimeapps.list", ".local", ".local/share"]


def test_other_apps_entries_survive_the_purge(appdir: Path, tmp_path: Path) -> None:
    home = _home(tmp_path)
    other = {
        ".config/autostart/other-app.desktop": "[Desktop Entry]\nName=Other\n",
        ".local/share/applications/other-app.desktop": "[Desktop Entry]\nName=Other\n",
        ".local/share/icons/hicolor/48x48/apps/other-app.png": "png",
    }
    for rel, text in other.items():
        (home / rel).parent.mkdir(parents=True, exist_ok=True)
        (home / rel).write_text(text, encoding="utf-8")
    _run(appdir, home, "--install-integration")
    (home / ".local/share/icons/hicolor/icon-theme.cache").write_bytes(b"cache")  # shared index
    _run(appdir, home, "--uninstall", "--purge")
    files = sorted(p.relative_to(home).as_posix() for p in home.rglob("*") if p.is_file())
    assert files == sorted([".config/mimeapps.list", ".local/share/icons/hicolor/icon-theme.cache", *other])


def test_icon_cache_goes_when_only_ducky_used_it(appdir: Path, tmp_path: Path) -> None:
    home = _home(tmp_path)
    _run(appdir, home, "--install-integration")
    (home / ".local/share/icons/hicolor/icon-theme.cache").write_bytes(b"cache")
    _run(appdir, home, "--uninstall")
    assert not (home / ".local/share/icons").exists()


def test_desktop_database_caches_go_when_only_ducky_used_them(appdir: Path, tmp_path: Path) -> None:
    # Arch's update-desktop-database writes mimeinfo.cache and intent.cache beside the entry.
    home = _home(tmp_path)
    _run(appdir, home, "--install-integration")
    apps = home / ".local/share/applications"
    for name in ("mimeinfo.cache", "intent.cache"):
        (apps / name).write_text("[MIME Cache]\n", encoding="utf-8")
    _run(appdir, home, "--uninstall")
    assert not apps.exists()
    # Another app's entry keeps the folder and its caches.
    _run(appdir, home, "--install-integration")
    (apps / "other.desktop").write_text("[Desktop Entry]\nName=Other\n", encoding="utf-8")
    (apps / "mimeinfo.cache").write_text("[MIME Cache]\n", encoding="utf-8")
    _run(appdir, home, "--uninstall")
    assert sorted(p.name for p in apps.iterdir()) == ["mimeinfo.cache", "other.desktop"]


@pytest.mark.xfail(reason="AppRun calls --remove-sandbox-vm once its owner wires S8.10", strict=False)
def test_uninstall_asks_the_app_to_remove_the_sandbox_vm(appdir: Path, tmp_path: Path) -> None:
    home = _home(tmp_path)
    called = tmp_path / "called.txt"
    app = appdir / "usr" / "bin" / "uefn-ducky"
    app.unlink()
    app.write_text(f'#!/bin/sh\necho "$@" >> "{called.as_posix()}"\nexit 1\n', encoding="utf-8")
    app.chmod(0o755)
    _run(appdir, home, "--uninstall")
    assert called.read_text(encoding="utf-8").split() == ["--remove-sandbox-vm"]
    # A refused removal (exit 1: work running or saved data) never fails the uninstall or touches chats.
    assert (home / ".local/share/UEFN-Ducky/chats/keep.json").is_file()


def test_uninstall_without_integration_is_harmless(appdir: Path, tmp_path: Path) -> None:
    home = tmp_path / "empty"
    home.mkdir()
    _run(appdir, home, "--uninstall")
    assert _tree(home) == []
