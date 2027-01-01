"""Every start lands on the newest downloaded version that works; saved paths stay put."""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path

from frontend import app_versions as av


def _version(version: str, *, ready: bool = True) -> Path:
    folder = av.version_dir(version)
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "UEFN-Ducky.exe").write_bytes(b"MZ")
    (folder / "UEFN-Ducky-Bridge.exe").write_bytes(b"MZ")
    if ready:
        (folder / av.READY_MARKER).write_text("{}", encoding="utf-8")
    return folder


def _mark_bad(version: str) -> None:
    av._write_json(av.versions_dir() / av.BOOT_FILE, {**av.read_boot(), version: {"bad": True}})


def test_newest_ready_version_wins_and_bad_or_unfinished_ones_are_skipped() -> None:
    _version("1.2.410")
    _version("1.2.412")
    _version("1.2.413", ready=False)
    (av.versions_dir() / "app-1.2.414.partial").mkdir()
    assert [v for v, _ in av.ready_versions()] == ["1.2.412", "1.2.410"]
    assert av.newest_usable("1.2.409")[0] == "1.2.412"
    assert av.newest_usable("1.2.412") is None
    _mark_bad("1.2.412")
    assert av.newest_usable("1.2.409")[0] == "1.2.410"
    assert av.newest_usable("1.2.410") is None


def test_a_version_that_never_reaches_ready_turns_bad() -> None:
    _version("1.2.411")
    assert av.record_start("1.2.411") is True
    assert av.record_start("1.2.411") is True
    # Two starts without ready: the third is refused and the version is bad.
    assert av.record_start("1.2.411") is False
    assert av.is_bad("1.2.411")
    assert av.newest_usable("1.2.409") is None


def test_saved_paths_name_the_started_exe(monkeypatch, tmp_path) -> None:
    installed = tmp_path / "Programs" / "UEFN Ducky" / "UEFN-Ducky.exe"
    monkeypatch.setenv(av.LAUNCHER_ENV, str(installed))
    assert av.launcher_exe() == installed
    assert av.stable_exe("UEFN-Ducky-Bridge.exe") == installed.with_name("UEFN-Ducky-Bridge.exe")
    assert av.hand_off_env()[av.LAUNCHER_ENV] == str(installed)
    monkeypatch.delenv(av.LAUNCHER_ENV)
    assert av.launcher_exe() == Path(sys.executable)


def test_a_hand_off_lets_the_newer_version_pick_its_window(monkeypatch) -> None:
    """1.2.475's root launcher ran the Python window with UEFN_DUCKY_NO_NATIVE=1; handed on,
    it kept the updated version off the fast launcher. The newer version decides for itself."""
    monkeypatch.setenv("UEFN_DUCKY_NO_NATIVE", "1")
    env = av.hand_off_env()
    assert "UEFN_DUCKY_NO_NATIVE" not in env
    assert os.environ["UEFN_DUCKY_NO_NATIVE"] == "1"  # this process keeps its own


def test_a_version_started_directly_names_the_install(monkeypatch, tmp_path) -> None:
    """A Run key pinned in versions/ (or a launcher hop with no env) started 1.2.472 there:
    it called itself portable and never updated. The install is the start."""
    from frontend import install_info

    monkeypatch.delenv(av.LAUNCHER_ENV, raising=False)
    monkeypatch.setattr(sys, "executable", str(_version("1.2.472") / "UEFN-Ducky.exe"))
    root = tmp_path / "Programs" / "UEFN Ducky"
    monkeypatch.setattr(install_info, "installed_location", lambda: str(root))
    monkeypatch.setattr(av, "apart_from_the_install", lambda: False)  # the install's own copy
    # No install on disk: the version's own EXE, as before.
    assert av.launcher_exe() == Path(sys.executable)
    root.mkdir(parents=True)
    (root / "UEFN-Ducky.exe").write_bytes(b"MZ")
    assert av.launcher_exe() == root / "UEFN-Ducky.exe"
    assert av.stable_exe("Ducky-Launcher.exe") == root / "Ducky-Launcher.exe"
    # An EXE outside versions/ (a portable copy beside an install) stays itself.
    monkeypatch.setattr(sys, "executable", str(tmp_path / "Downloads" / "UEFN-Ducky.exe"))
    assert av.launcher_exe() == tmp_path / "Downloads" / "UEFN-Ducky.exe"


def test_a_sandboxed_copy_never_starts_the_real_install(monkeypatch, tmp_path) -> None:
    """A test copy has its own version folders, but the registry still names the person's install."""
    from frontend import app_paths, install_info

    root = tmp_path / "Programs" / "UEFN Ducky"
    root.mkdir(parents=True)
    (root / "UEFN-Ducky.exe").write_bytes(b"MZ")
    monkeypatch.setattr(install_info, "installed_location", lambda: str(root))
    monkeypatch.delenv(av.LAUNCHER_ENV, raising=False)
    monkeypatch.delenv(av.NO_HOP_ENV, raising=False)
    monkeypatch.setattr(sys, "executable", str(_version("1.2.496") / "UEFN-Ducky.exe"))
    monkeypatch.setattr(sys, "frozen", True, raising=False)

    for sandbox, profile in (("1", ""), ("", "LOCALAPPDATA is not this Windows user's own folder")):
        monkeypatch.setenv("DUCKY_SANDBOX", sandbox) if sandbox else monkeypatch.delenv("DUCKY_SANDBOX", raising=False)
        monkeypatch.setattr(app_paths, "foreign_profile_reason", lambda profile=profile: profile)
        assert av.apart_from_the_install() is True
        assert av.launcher_exe() == Path(sys.executable)

    # The person's own install: their profile, no test mark.
    monkeypatch.delenv("DUCKY_SANDBOX", raising=False)
    monkeypatch.setattr(app_paths, "foreign_profile_reason", lambda: "")
    assert av.apart_from_the_install() is False
    assert av.launcher_exe() == root / "UEFN-Ducky.exe"


def test_hand_off_does_nothing_from_source_or_when_turned_off(monkeypatch) -> None:
    _version("9.9.9")
    started = []
    monkeypatch.setattr(av, "start_detached", lambda *a, **k: started.append(a) or True)
    monkeypatch.delattr(sys, "frozen", raising=False)
    av.hand_off("1.2.409", bridge=False)
    monkeypatch.setattr(sys, "frozen", True, raising=False)
    monkeypatch.setenv(av.NO_HOP_ENV, "1")
    av.hand_off("1.2.409", bridge=False)
    assert started == []


def test_panel_hands_off_to_the_newest_and_leaves(monkeypatch) -> None:
    folder = _version("1.2.412")
    started: list[tuple] = []
    monkeypatch.setattr(sys, "frozen", True, raising=False)
    monkeypatch.delenv(av.NO_HOP_ENV, raising=False)
    monkeypatch.delenv(av.START_HIDDEN_ENV, raising=False)  # a headless/launcher test may have left it set
    monkeypatch.setattr(sys, "executable", str(Path("C:/Programs/UEFN Ducky/UEFN-Ducky.exe")))
    monkeypatch.setattr(sys, "argv", ["UEFN-Ducky.exe", "uefn-ducky://store/x"])
    monkeypatch.setattr(av, "start_detached", lambda exe, args, **k: started.append((exe, args)) or True)

    class Left(Exception):
        pass

    def _exit(code):
        raise Left(code)

    monkeypatch.setattr(av.os, "_exit", _exit)
    try:
        av.hand_off("1.2.410", bridge=False)
    except Left:
        pass
    # Started from versions/app, the one path Windows' allows name: nothing ran from
    # app-1.2.412, so it moved there.
    assert started == [(av.stable_dir() / "UEFN-Ducky.exe", ["uefn-ducky://store/x"])]
    assert not folder.exists() and av.folder_version(av.stable_dir()) == "1.2.412"
    assert av.read_boot()["1.2.412"]["starts"] == 1


def test_bridge_runs_the_newest_on_its_own_stdio(monkeypatch) -> None:
    folder = _version("1.2.412")
    monkeypatch.setattr(sys, "frozen", True, raising=False)
    monkeypatch.delenv(av.NO_HOP_ENV, raising=False)
    monkeypatch.setattr(sys, "executable", str(Path("C:/Programs/UEFN Ducky/UEFN-Ducky-Bridge.exe")))
    monkeypatch.setattr(sys, "argv", ["UEFN-Ducky-Bridge.exe", "bridge", "--port", "4200"])
    ran: list[tuple] = []
    monkeypatch.setattr(av, "run_attached", lambda exe, args: ran.append((exe, args)) or 7)
    try:
        av.hand_off("1.2.410", bridge=True)
    except SystemExit as exc:
        assert exc.code == 7
    assert ran == [(folder / "UEFN-Ducky-Bridge.exe", ["bridge", "--port", "4200"])]
    # Bridges start all the time: they never count against a version.
    assert "1.2.412" not in av.read_boot()


def _slot(folder: Path, version: str) -> Path:
    """A ready app folder at ``folder`` (app, app.next, app.previous) holding ``version``."""
    folder.mkdir(parents=True, exist_ok=True)
    for name in ("UEFN-Ducky.exe", "UEFN-Ducky-Bridge.exe"):
        (folder / name).write_bytes(b"MZ " + version.encode())
    (folder / av.READY_MARKER).write_text(json.dumps({"version": version}), encoding="utf-8")
    return folder


def _names() -> list[str]:
    return sorted(p.name for p in av.versions_dir().iterdir() if p.is_dir())


def test_every_update_runs_from_the_same_folder() -> None:
    """Windows keeps Controlled folder access allows by path: like VS Code, one app folder,
    the update beside it until it moves in, the version before kept as the rollback."""
    _slot(av.stable_dir(), "1.2.410")
    _slot(av.next_dir(), "1.2.411")
    assert av.version_dir("1.2.411") == av.next_dir()
    assert av.promote("1.2.411") is True
    assert (av.folder_version(av.stable_dir()), av.folder_version(av.previous_dir())) == ("1.2.411", "1.2.410")
    assert _names() == ["app", "app.previous"]
    _slot(av.next_dir(), "1.2.412")
    assert av.promote("1.2.412") is True
    assert (av.folder_version(av.stable_dir()), av.folder_version(av.previous_dir())) == ("1.2.412", "1.2.411")
    assert _names() == ["app", "app.previous"]
    assert [(v, f.name) for v, f in av.ready_versions()] == [("1.2.412", "app"), ("1.2.411", "app.previous")]


def test_a_running_app_folder_is_only_swapped_for_an_update(monkeypatch) -> None:
    _slot(av.stable_dir(), "1.2.410")
    _slot(av.next_dir(), "1.2.411")
    busy = {"app": True}
    monkeypatch.setattr(av, "in_use", lambda f: f.name == "app" and busy["app"])
    closed: list[Path] = []
    monkeypatch.setattr(av, "close_processes_in", lambda f: closed.append(f) or busy.update(app=False))
    # A plain start (a link clicked while Ducky runs) never stops the running Ducky.
    assert av.promote("1.2.411") is False and closed == []
    assert av.folder_version(av.stable_dir()) == "1.2.410"
    # An update: what still runs from app is closed first, then the swap.
    assert av.promote("1.2.411", close_others=True) is True
    assert closed == [av.stable_dir()] and av.folder_version(av.stable_dir()) == "1.2.411"


def test_a_folder_a_program_runs_from_is_copied_never_moved(monkeypatch) -> None:
    _slot(av.next_dir(), "1.2.411")
    monkeypatch.setattr(av, "in_use", lambda f: f.name == "app.next")
    assert av.promote("1.2.411") is True
    assert av.folder_version(av.next_dir()) == "1.2.411" and av.folder_version(av.stable_dir()) == "1.2.411"


def test_a_failed_swap_puts_everything_back(monkeypatch) -> None:
    _slot(av.stable_dir(), "1.2.410")
    _slot(av.next_dir(), "1.2.411")
    real = os.replace

    def refuse_new(src, dst):
        if Path(src).name.startswith("app.new-") and Path(dst).name == "app":
            raise PermissionError("in use")
        return real(src, dst)

    monkeypatch.setattr(av.os, "replace", refuse_new)
    assert av.promote("1.2.411") is False
    assert av.folder_version(av.stable_dir()) == "1.2.410"
    assert av.folder_version(av.next_dir()) == "1.2.411"
    assert _names() == ["app", "app.next"]


def test_a_rollback_drops_the_bad_version() -> None:
    _slot(av.stable_dir(), "1.2.411")
    _slot(av.previous_dir(), "1.2.410")
    _mark_bad("1.2.411")
    assert av.promote("1.2.410") is True
    assert av.folder_version(av.stable_dir()) == "1.2.410"
    assert _names() == ["app"]


def test_an_app_folder_of_1_2_529_moves_in_too() -> None:
    _version("1.2.411")  # versions/app-1.2.411, a marker without the version in it
    assert av.promote("1.2.411") is True
    assert av.folder_version(av.stable_dir()) == "1.2.411"
    assert _names() == ["app"]


def test_an_update_moves_into_the_app_folder_and_starts_there(monkeypatch) -> None:
    """switch starts the new version in app.next while the old one still runs from app;
    once that closed (--after-update), the new one takes app and starts from there."""
    _slot(av.stable_dir(), "1.2.410")
    new = _slot(av.next_dir(), "1.2.411")
    monkeypatch.setattr(av, "_after_update", False)  # put back after wait_for_exit sets it
    monkeypatch.setattr(sys, "frozen", True, raising=False)
    monkeypatch.delenv(av.NO_HOP_ENV, raising=False)
    monkeypatch.delenv(av.START_HIDDEN_ENV, raising=False)
    monkeypatch.setattr(sys, "executable", str(new / "UEFN-Ducky.exe"))
    monkeypatch.setattr(sys, "argv", ["UEFN-Ducky.exe"])
    started: list[Path] = []
    monkeypatch.setattr(av, "start_detached", lambda exe, args, **k: started.append(exe) or True)
    left: list = []
    monkeypatch.setattr(av.os, "_exit", lambda code: left.append(code))
    closes: list[bool] = []
    real = av.promote
    monkeypatch.setattr(av, "promote", lambda v, close_others=False: closes.append(close_others) or real(v))
    av.wait_for_exit(0)
    av.hand_off("1.2.411", bridge=False)
    assert started[0] == av.stable_dir() / "UEFN-Ducky.exe" and left[0] == 0
    assert closes[0] is True and av.folder_version(av.stable_dir()) == "1.2.411"


def test_a_started_ducky_never_works_inside_a_version_folder() -> None:
    folder = _version("1.2.410")
    assert av.start_dir(folder / "UEFN-Ducky.exe") == av.versions_dir().parent
    assert av.start_dir(Path("C:/Programs/UEFN Ducky/UEFN-Ducky.exe")) == Path("C:/Programs/UEFN Ducky")


def test_tests_never_see_the_pcs_own_install() -> None:
    """conftest hides the registered install: a test that faked a frozen version folder and
    marked it ready replaced the person's installed Ducky-Launcher.exe with its 2-byte
    stand-in (Nov 11 2026, seven times in a day; the app's health check repaired each)."""
    from frontend import install_info

    assert install_info.installed_location() == ""
    assert install_info.get_install_info()["installed"] is False
    assert av._installed_exe() is None
