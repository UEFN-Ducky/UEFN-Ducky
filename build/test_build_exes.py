import importlib.util
import sys
from pathlib import Path

import pytest

spec = importlib.util.spec_from_file_location("build_exes_tested", Path(__file__).with_name("build_exes.py"))
be = importlib.util.module_from_spec(spec)
spec.loader.exec_module(be)


def _app(tmp_path: Path, tools: list[str], top: list[str]) -> Path:
    internal = tmp_path / "_internal"
    ffmpeg = internal / "tools" / "ffmpeg"
    ffmpeg.mkdir(parents=True)
    for name in tools:
        (ffmpeg / name).write_bytes(b"x")
    for name in top:
        (internal / name).write_bytes(b"x")
    return tmp_path


def test_the_plugin_host_has_its_own_name_inside_the_uefn_ducky_row() -> None:
    """Task Manager keeps host\\UEFN-Ducky.exe in the app's row by its file name and lists it
    there under its FileDescription; the product and company stay the app's."""
    host = be._version_info_text("1.2.3", "UEFN-Ducky", be.HOST_DESCRIPTION)
    relay = be._version_info_text("1.2.3", "UEFN-Ducky-Bridge", be.BRIDGE_DESCRIPTION)
    assert "StringStruct('FileDescription', 'UEFN Ducky Plugin Host')" in host
    assert "StringStruct('FileDescription', 'UEFN Ducky')" in relay
    for text in (host, relay):
        for key in ("ProductName", "CompanyName"):
            assert f"StringStruct('{key}', 'UEFN Ducky')" in text
    build = Path(__file__).with_name("build_exes.py").read_text(encoding="utf-8")
    assert "_version_info_text(app_version, exe_stem, HOST_DESCRIPTION)" in build


def test_panel_npm_build_gets_a_bigger_node_heap(tmp_path: Path, monkeypatch) -> None:
    web = tmp_path / "ducky_app" / "frontend" / "ui_web" / "web"
    web.mkdir(parents=True)
    (web / "package.json").write_text("{}")
    calls = []

    def fake_run(cmd, **kw):
        calls.append(kw)
        raise RuntimeError("stop after the first npm call")

    monkeypatch.setattr(be.shutil, "which", lambda name: "npm")
    monkeypatch.setattr(be.subprocess, "run", fake_run)
    monkeypatch.setenv("NODE_OPTIONS", "--trace-warnings")
    with pytest.raises(RuntimeError):
        be._build_react_panel(tmp_path)
    assert calls[0]["env"]["NODE_OPTIONS"] == "--trace-warnings --max-old-space-size=4096"
    assert be.npm_env({})["NODE_OPTIONS"] == "--max-old-space-size=4096"
    # A size someone set on purpose stays theirs.
    assert be.npm_env({"NODE_OPTIONS": "--max-old-space-size=8192"})["NODE_OPTIONS"] == "--max-old-space-size=8192"


def test_npm_install_is_skipped_only_when_node_modules_matches_the_lock(tmp_path: Path) -> None:
    import os

    lock = tmp_path / "package-lock.json"
    lock.write_text("{}")
    assert not be.node_modules_current(tmp_path)  # nothing installed
    installed = tmp_path / "node_modules" / ".package-lock.json"
    installed.parent.mkdir()
    installed.write_text("{}")
    os.utime(lock, (1000, 1000))
    os.utime(installed, (2000, 2000))
    assert be.node_modules_current(tmp_path)
    os.utime(lock, (3000, 3000))  # the lock changed after the install
    assert not be.node_modules_current(tmp_path)


def test_pip_is_skipped_for_the_same_requirements_within_a_day(tmp_path: Path) -> None:
    import os

    req = tmp_path / "requirements.txt"
    req.write_text("a==1\n")
    stamp = be.pip_stamp([req], python="py", stamp_dir=tmp_path / "s")
    assert not be.pip_fresh(stamp)
    stamp.parent.mkdir()
    stamp.write_text("ok")
    os.utime(stamp, (10_000, 10_000))
    assert be.pip_fresh(stamp, now=10_000 + 3600)
    assert not be.pip_fresh(stamp, now=10_000 + be.PIP_STAMP_MAX_AGE_S + 1)  # a day old: pip again
    req.write_text("a==2\n")
    assert be.pip_stamp([req], python="py", stamp_dir=tmp_path / "s") != stamp  # new pins, new stamp
    assert be.pip_stamp([req], python="other", stamp_dir=tmp_path / "s") != be.pip_stamp([req], python="py", stamp_dir=tmp_path / "s")


def test_ffmpeg_dll_copied_to_the_top_is_a_duplicate(tmp_path: Path) -> None:
    app = _app(tmp_path, ["ffmpeg.exe", "avcodec-63.dll", "avutil-61.dll"], ["avcodec-63.dll", "python313.dll"])
    assert be.duplicate_ffmpeg_dlls(app) == ["avcodec-63.dll"]


def test_ffmpeg_dlls_only_in_tools_are_fine(tmp_path: Path) -> None:
    app = _app(tmp_path, ["ffmpeg.exe", "avcodec-63.dll"], ["python313.dll"])
    assert be.duplicate_ffmpeg_dlls(app) == []


def test_build_without_ffmpeg_is_fine(tmp_path: Path) -> None:
    (tmp_path / "_internal").mkdir()
    assert be.duplicate_ffmpeg_dlls(tmp_path) == []


def test_released_build_is_checked(tmp_path: Path) -> None:
    # The 1.2.344 layout: every ffmpeg DLL at the top as well.
    dlls = ["avcodec-63.dll", "avdevice-63.dll", "avfilter-12.dll", "avformat-63.dll"]
    app = _app(tmp_path, ["ffmpeg.exe", "ffprobe.exe", *dlls], dlls)
    assert be.duplicate_ffmpeg_dlls(app) == sorted(dlls)


def test_search_model_present(tmp_path: Path) -> None:
    folder = tmp_path / "_internal" / "models" / "search"
    folder.mkdir(parents=True)
    for name in be.SEARCH_MODEL_FILES:
        (folder / name).write_bytes(b"x")
    assert be.missing_search_model_files(tmp_path) == []


def test_search_model_missing_is_reported(tmp_path: Path) -> None:
    (tmp_path / "_internal").mkdir()
    assert be.missing_search_model_files(tmp_path) == list(be.SEARCH_MODEL_FILES)


def test_webview_dlls_missing_from_the_build_are_reported(tmp_path: Path) -> None:
    lib = tmp_path / "_internal" / "webview" / "lib"
    for name in be.WEBVIEW_DLLS[1:]:
        (lib / name).parent.mkdir(parents=True, exist_ok=True)
        (lib / name).write_bytes(b"x")
    assert be.missing_webview_dlls(tmp_path) == ["Microsoft.Web.WebView2.Core.dll"]
    (lib / be.WEBVIEW_DLLS[0]).write_bytes(b"x")
    assert be.missing_webview_dlls(tmp_path) == []


def test_webview_dll_list_matches_the_start_repair() -> None:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "ducky_app"))
    from frontend import webview2_repair

    assert be.WEBVIEW_DLLS == webview2_repair.DLLS


def _launcher_src(tmp_path: Path) -> Path:
    src = tmp_path / "native_launcher"
    (src / "app" / "src").mkdir(parents=True)
    (src / "Cargo.toml").write_text('[workspace]\nmembers=["app","crates/*"]\n', encoding="utf-8")
    (src / "app" / "src" / "main.rs").write_text("fn main() {}\n", encoding="utf-8")
    return src


class _FakeCargo:
    def __init__(self, rc: int = 0, dll: bool = True, sandbox_exec: bool = True) -> None:
        self.calls: list[list[str]] = []
        self.envs: list[dict | None] = []
        self.rc = rc
        self.dll = dll
        self.sandbox_exec = sandbox_exec

    def __call__(self, cmd, cwd=None, env=None):
        self.calls.append(list(cmd))
        self.envs.append(env)
        target = Path(cmd[cmd.index("--target-dir") + 1])
        profile = cmd[cmd.index("--profile") + 1] if "--profile" in cmd else "release"
        if self.rc == 0:
            (target / profile).mkdir(parents=True, exist_ok=True)
            (target / profile / be.LAUNCHER_EXE).write_bytes(b"MZ launcher")
            (target / profile / be.FORWARD_EXE).write_bytes(b"MZ forward")
            if self.sandbox_exec:
                (target / profile / be.SANDBOX_EXEC_EXE).write_bytes(b"MZ console helper")
            if self.dll:
                out = target / profile / "build" / "webview2-com-sys-0123abcd" / "out"
                for arch in ("x64", "x86", "arm64"):
                    (out / arch).mkdir(parents=True, exist_ok=True)
                    (out / arch / be.LAUNCHER_DLL).write_bytes(f"MZ loader {arch}".encode())

        class _P:
            returncode = self.rc

        return _P()


def test_a_new_app_version_rebuilds_the_launcher_with_that_version(tmp_path: Path) -> None:
    # The release bumps the version but not native_launcher/: a cache hit would ship a
    # launcher whose --version prints the old version (verify_installer_panel fails).
    src = _launcher_src(tmp_path)
    cache = tmp_path / "cache"
    cargo = _FakeCargo()
    old = be.build_launcher(src, app_version="1.2.471", cache_root=cache, cargo="cargo", run=cargo)
    new = be.build_launcher(src, app_version="1.2.472", cache_root=cache, cargo="cargo", run=cargo)
    assert old != new and len(cargo.calls) == 2
    assert [e["DUCKY_APP_VERSION"] for e in cargo.envs] == ["1.2.471", "1.2.472"]
    assert be.build_launcher(src, app_version="1.2.472", cache_root=cache, cargo="cargo", run=cargo) == new
    assert len(cargo.calls) == 2


def test_the_launcher_is_built_after_the_version_bump() -> None:
    text = Path(be.__file__).read_text(encoding="utf-8")
    main = text[text.index("def main("):]
    assert main.index("_bump_package_version(init_py)") < main.index("build_launcher(")


def test_cargo_runs_beside_pyinstaller_and_is_waited_for_before_placing() -> None:
    text = Path(be.__file__).read_text(encoding="utf-8")
    main = text[text.index("def main() -> int:"):]
    assert main.index("rust_pool.submit(_rust)") < main.index("_run_pyinstaller()\n    except")
    assert main.index("rust.result()") < main.index("place_launcher(launcher_exe, wrote")


def test_a_failed_cargo_on_its_thread_still_stops_the_build() -> None:
    def boom() -> None:
        raise be.launcher_missing("cargo build --release failed (rc=1)")

    with be.ThreadPoolExecutor(max_workers=1) as pool:
        with pytest.raises(SystemExit):
            pool.submit(boom).result()


def test_launcher_hash_ignores_target_and_tracks_sources(tmp_path: Path) -> None:
    src = _launcher_src(tmp_path)
    first = be.launcher_source_hash(src)
    (src / "target" / "release").mkdir(parents=True)
    (src / "target" / "release" / "junk.o").write_bytes(b"x")
    (src / "app" / "target").mkdir()
    (src / "app" / "target" / "x").write_bytes(b"y")
    assert be.launcher_source_hash(src) == first
    assert all("target" not in p.relative_to(src).parts for p in be.launcher_source_files(src))
    (src / "app" / "src" / "main.rs").write_text("fn main() { }\n", encoding="utf-8")
    assert be.launcher_source_hash(src) != first
    crate = src / "crates" / "ipc" / "src"
    crate.mkdir(parents=True)
    (crate / "lib.rs").write_text("", encoding="utf-8")
    assert be.launcher_source_hash(src) != first


def test_launcher_hash_depends_on_path_not_just_bytes(tmp_path: Path) -> None:
    src = _launcher_src(tmp_path)
    (src / "a.rs").write_text("x", encoding="utf-8")
    one = be.launcher_source_hash(src)
    (src / "a.rs").rename(src / "b.rs")
    assert be.launcher_source_hash(src) != one


def test_launcher_cache_miss_runs_cargo_then_hit_skips_it(tmp_path: Path) -> None:
    src = _launcher_src(tmp_path)
    cache = tmp_path / "cache"
    cargo = _FakeCargo()
    first = be.build_launcher(src, cache_root=cache, cargo="cargo", run=cargo)
    assert first is not None and first.is_file()
    assert first.parent == cache / be.launcher_source_hash(src)
    assert len(cargo.calls) == 1
    # The launcher carries the backend: the backend's profile (panic = unwind), not release.
    assert cargo.calls[0][:4] == ["cargo", "build", "--profile", "backend"]
    # Only the EXEs it ships: a whole-workspace build also linked Ducky-Backend (fat LTO), and
    # three such links at once ran the arm64 runner out of memory.
    cmd = cargo.calls[0]
    bins = sorted(cmd[i + 1] for i, arg in enumerate(cmd) if arg == "--bin")
    assert bins == sorted(Path(n).stem for n in (be.LAUNCHER_EXE, be.FORWARD_EXE, be.SANDBOX_EXEC_EXE))
    assert "Ducky-Backend" not in cmd

    def _boom(*_a, **_k):
        raise AssertionError("cargo must not run on a cache hit")

    assert be.build_launcher(src, cache_root=cache, cargo="cargo", run=_boom) == first


def test_launcher_source_change_is_a_miss(tmp_path: Path) -> None:
    src = _launcher_src(tmp_path)
    cache = tmp_path / "cache"
    cargo = _FakeCargo()
    a = be.build_launcher(src, cache_root=cache, cargo="cargo", run=cargo)
    (src / "app" / "src" / "main.rs").write_text("fn main() { println!(); }\n", encoding="utf-8")
    b = be.build_launcher(src, cache_root=cache, cargo="cargo", run=cargo)
    assert len(cargo.calls) == 2 and a != b


def _fails(fn, *args, **kwargs) -> str:
    """The build stops non-zero with the rustup message."""
    with pytest.raises(SystemExit) as stop:
        fn(*args, **kwargs)
    text = str(stop.value.code)
    assert stop.value.code not in (None, 0) and be.RUST_REQUIRED in text
    return text


def test_no_cargo_fails_the_build(tmp_path: Path, monkeypatch) -> None:
    src = _launcher_src(tmp_path)
    monkeypatch.setattr(be.shutil, "which", lambda _name: None)
    assert "cargo not found" in _fails(be.build_launcher, src, cache_root=tmp_path / "cache")
    app = tmp_path / "app"
    app.mkdir()
    _fails(be.place_launcher, None, app)
    assert list(app.iterdir()) == []


def test_failed_cargo_build_fails_the_build(tmp_path: Path) -> None:
    src = _launcher_src(tmp_path)
    cache = tmp_path / "cache"
    assert "rc=101" in _fails(be.build_launcher, src, cache_root=cache, cargo="cargo", run=_FakeCargo(rc=101))
    assert not (cache / be.launcher_source_hash(src)).exists()


def test_cargo_that_cannot_start_fails_the_build(tmp_path: Path) -> None:
    def _oserror(*_a, **_k):
        raise OSError("no such file")

    _fails(be.build_launcher, _launcher_src(tmp_path), cache_root=tmp_path / "c", cargo="cargo", run=_oserror)


def test_missing_source_tree_fails_the_build(tmp_path: Path) -> None:
    _fails(be.build_launcher, tmp_path / "native_launcher", cache_root=tmp_path / "c", run=_FakeCargo())


@pytest.mark.parametrize("flag", ["--allow-no-launcher", "--no-launcher", "--skip-launcher"])
def test_there_is_no_opt_out_flag(monkeypatch, flag: str) -> None:
    monkeypatch.setattr(sys, "argv", ["build_exes.py", flag])
    with pytest.raises(SystemExit) as stop:
        be._parse_args()
    assert stop.value.code == 2  # argparse: unrecognized argument


def test_launcher_is_placed_beside_the_app(tmp_path: Path) -> None:
    exe = tmp_path / "cached" / be.LAUNCHER_EXE
    exe.parent.mkdir()
    exe.write_bytes(b"MZ")
    app = tmp_path / "UEFN-Ducky-1.2.3"
    app.mkdir()
    (app / "UEFN-Ducky.exe").write_bytes(b"MZ")
    (exe.parent / be.LAUNCHER_DLL).write_bytes(b"MZ dll")
    placed = be.place_launcher(exe, app)
    assert placed == app / "Ducky-Launcher.exe" and placed.read_bytes() == b"MZ"
    assert (app / "WebView2Loader.dll").read_bytes() == b"MZ dll"


def test_the_dist_runs_every_process_as_uefn_ducky(tmp_path: Path) -> None:
    """The launcher is the root's UEFN-Ducky.exe (window and --backend), the PyInstaller
    folder is host/ (host/UEFN-Ducky.exe --plugin-host): one image name, one Task Manager app."""
    exe = tmp_path / "cached" / be.LAUNCHER_EXE
    exe.parent.mkdir()
    exe.write_bytes(b"MZ rust")
    (exe.parent / be.LAUNCHER_DLL).write_bytes(b"MZ dll")
    (exe.parent / be.FORWARD_EXE).write_bytes(b"MZ forward")
    (exe.parent / be.SANDBOX_EXEC_EXE).write_bytes(b"MZ console helper")
    app = tmp_path / "UEFN-Ducky-1.2.3"
    (app / be.HOST_DIR).mkdir(parents=True)
    (app / be.HOST_DIR / "UEFN-Ducky.exe").write_bytes(b"MZ python")
    (app / be.HOST_DIR / "UEFN-Ducky-Bridge.exe").write_bytes(b"MZ python bridge")
    placed = be.place_launcher(exe, app, "UEFN-Ducky.exe")
    assert placed == app / "UEFN-Ducky.exe" and placed.read_bytes() == b"MZ rust"
    # Old shortcuts, the Run key and IDE configs still find Ducky-Launcher.exe,
    # Ducky-Backend.exe and host\UEFN-Ducky-Bridge.exe: the small forwarder, so the 55 MB
    # launcher ships once (1.2.543's copies broke the Store's update pack limit).
    # BACKEND_EXE: this Windows layout is also exercised on Linux and macOS CI, where the
    # backend's name has no .exe.
    forwarders = [app / "Ducky-Launcher.exe", app / be.BACKEND_EXE, app / be.HOST_DIR / "UEFN-Ducky-Bridge.exe"]
    assert [p.read_bytes() for p in forwarders] == [b"MZ forward"] * 3
    assert (app / be.HOST_DIR / "UEFN-Ducky.exe").read_bytes() == b"MZ python"
    # The walls helper for sandbox terminals sits beside UEFN-Ducky.exe, where the walls look.
    assert (app / "Ducky-Sandbox-Exec.exe").read_bytes() == b"MZ console helper"
    assert sorted(p.name for p in app.iterdir()) == sorted([be.BACKEND_EXE, "Ducky-Launcher.exe", "Ducky-Sandbox-Exec.exe", "UEFN-Ducky.exe", "WebView2Loader.dll", "host"])
    if sys.platform == "win32":
        assert be.BACKEND_EXE == "Ducky-Backend.exe"  # the name IDE configs and installer checks use
    text = Path(be.__file__).read_text(encoding="utf-8")
    main = text[text.index("def main() -> int:"):]
    assert be.HOST_DIR == "host" and "shutil.copytree(staged, out / HOST_DIR)" in main
    assert 'place_launcher(launcher_exe, wrote, f"{exe_stem}.exe")' in main
    assert 'smoke_exe = host / f"{exe_stem}.exe"' in main


def test_launcher_without_its_dll_fails_the_build(tmp_path: Path) -> None:
    exe = tmp_path / "cached" / be.LAUNCHER_EXE
    exe.parent.mkdir()
    exe.write_bytes(b"MZ")
    app = tmp_path / "app"
    app.mkdir()
    assert "WebView2Loader.dll" in _fails(be.place_launcher, exe, app)
    assert list(app.iterdir()) == []


def test_cache_holds_the_x64_dll_next_to_the_exe(tmp_path: Path, monkeypatch) -> None:
    # win_arch() follows the host CPU; an arm64 CI host would rightly take the arm64 dll.
    monkeypatch.setattr("platform.machine", lambda: "AMD64")
    src = _launcher_src(tmp_path)
    exe = be.build_launcher(src, cache_root=tmp_path / "cache", cargo="cargo", run=_FakeCargo())
    assert (exe.parent / "WebView2Loader.dll").read_bytes() == b"MZ loader x64"
    assert sorted(p.name for p in exe.parent.iterdir()) == ["Ducky-Forward.exe", "Ducky-Launcher.exe", "Ducky-Sandbox-Exec.exe", "WebView2Loader.dll"]


def test_a_window_name_without_the_forwarder_fails_the_build(tmp_path: Path) -> None:
    exe = tmp_path / "cached" / be.LAUNCHER_EXE
    exe.parent.mkdir()
    exe.write_bytes(b"MZ")
    (exe.parent / be.LAUNCHER_DLL).write_bytes(b"MZ dll")
    app = tmp_path / "app"
    app.mkdir()
    assert be.FORWARD_EXE in _fails(be.place_launcher, exe, app, "UEFN-Ducky.exe")
    assert list(app.iterdir()) == []


def test_a_window_name_without_the_sandbox_terminal_helper_fails_the_build(tmp_path: Path) -> None:
    # Without it every walled sandbox terminal ends at once with exit 125 (the windowless
    # launcher gets no stdin or stdout on a pseudo console): never shipped that way.
    exe = tmp_path / "cached" / be.LAUNCHER_EXE
    exe.parent.mkdir()
    exe.write_bytes(b"MZ")
    (exe.parent / be.LAUNCHER_DLL).write_bytes(b"MZ dll")
    (exe.parent / be.FORWARD_EXE).write_bytes(b"MZ forward")
    app = tmp_path / "app"
    app.mkdir()
    assert be.SANDBOX_EXEC_EXE in _fails(be.place_launcher, exe, app, "UEFN-Ducky.exe")
    assert list(app.iterdir()) == []


def test_a_cargo_build_without_the_sandbox_terminal_helper_fails_the_build(tmp_path: Path) -> None:
    src = _launcher_src(tmp_path)
    cache = tmp_path / "cache"
    assert be.SANDBOX_EXEC_EXE in _fails(be.build_launcher, src, cache_root=cache, cargo="cargo", run=_FakeCargo(sandbox_exec=False))
    assert not (cache / be.launcher_source_hash(src)).exists()


def test_the_helper_name_is_the_one_the_walls_look_for() -> None:
    walls = (Path(be.__file__).resolve().parents[1] / "native_launcher" / "crates" / "backend" / "src" / "sandbox" / "walls.rs").read_text(encoding="utf-8")
    assert f'pub const CONSOLE_HELPER: &str = "{be.SANDBOX_EXEC_EXE}";' in walls
    cargo = (Path(be.__file__).resolve().parents[1] / "native_launcher" / "crates" / "backend" / "Cargo.toml").read_text(encoding="utf-8")
    assert f'name = "{Path(be.SANDBOX_EXEC_EXE).stem}"' in cargo


@pytest.mark.parametrize("layout", ["webview2-com-sys-0123abcd", "webview2-com-sys/0123abcd"])
def test_the_loader_dll_is_found_in_either_cargo_build_dir_layout(tmp_path: Path, layout: str) -> None:
    build = tmp_path / "target" / "release" / "build" / layout / "out"
    for arch in ("x64", "arm64"):
        (build / arch).mkdir(parents=True)
        (build / arch / be.LAUNCHER_DLL).write_bytes(arch.encode())
    assert be.find_loader_dll(tmp_path / "target", "x64") == build / "x64" / be.LAUNCHER_DLL
    assert be.find_loader_dll(tmp_path / "target", "arm64") == build / "arm64" / be.LAUNCHER_DLL


@pytest.mark.parametrize(("machine", "arch"), [("AMD64", "x64"), ("x86_64", "x64"), ("ARM64", "arm64"), ("aarch64", "arm64")])
def test_the_windows_arch_follows_the_build_machine(machine: str, arch: str) -> None:
    assert be.win_arch(machine) == arch


def test_cache_entry_without_the_dll_is_rebuilt(tmp_path: Path) -> None:
    src = _launcher_src(tmp_path)
    cache = tmp_path / "cache"
    old = cache / be.launcher_source_hash(src) / be.LAUNCHER_EXE
    old.parent.mkdir(parents=True)
    old.write_bytes(b"MZ old")
    cargo = _FakeCargo()
    assert be.build_launcher(src, cache_root=cache, cargo="cargo", run=cargo) == old
    assert len(cargo.calls) == 1 and (old.parent / be.LAUNCHER_DLL).is_file()


def test_build_without_the_dll_fails_the_build(tmp_path: Path) -> None:
    src = _launcher_src(tmp_path)
    cache = tmp_path / "cache"
    assert "WebView2Loader.dll" in _fails(be.build_launcher, src, cache_root=cache, cargo="cargo", run=_FakeCargo(dll=False))
    assert not (cache / be.launcher_source_hash(src)).exists()


def test_both_files_present_builds_and_places(tmp_path: Path) -> None:
    exe = be.build_launcher(_launcher_src(tmp_path), cache_root=tmp_path / "cache", cargo="cargo", run=_FakeCargo())
    app = tmp_path / "UEFN-Ducky-1.2.3"
    app.mkdir()
    assert be.place_launcher(exe, app) == app / be.LAUNCHER_EXE
    assert sorted(p.name for p in app.iterdir()) == ["Ducky-Launcher.exe", "WebView2Loader.dll"]


def test_cache_root_is_under_localappdata(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    assert be.launcher_cache_root() == tmp_path / "UEFN-Ducky" / "build_cache" / "launcher"


class _FakeBackendCargo:
    def __init__(self, rc: int = 0) -> None:
        self.calls: list[list[str]] = []
        self.rc = rc

    def __call__(self, cmd, cwd=None, env=None):
        self.calls.append(list(cmd))
        if self.rc == 0:
            target = cmd[cmd.index("--target") + 1] if "--target" in cmd else ""
            out = Path(cmd[cmd.index("--target-dir") + 1]) / target / "backend"
            out.mkdir(parents=True, exist_ok=True)
            (out / be.BACKEND_EXE).write_bytes(b"backend")

        class _P:
            returncode = self.rc

        return _P()


def test_backend_builds_once_per_source_and_migration(tmp_path: Path) -> None:
    src = _launcher_src(tmp_path)
    run = _FakeBackendCargo()
    kw = dict(cache_root=tmp_path / "c", cargo="cargo", run=run)
    first = be.build_backend(src, app_version="1.2.3", **kw)
    assert first.read_bytes() == b"backend" and first.name == be.BACKEND_EXE
    # Only the backend bin: Ducky-Sandbox-Exec (Windows) would be a second fat-LTO link beside it.
    assert run.calls[0][1:8] == ["build", "--profile", "backend", "-p", "backend", "--bin", "Ducky-Backend"]
    assert be.build_backend(src, app_version="1.2.3", **kw) == first and len(run.calls) == 1
    # A new schema step is built into the backend: a miss.
    mig = tmp_path / "ducky_app" / "backend" / "store" / "migrations"
    mig.mkdir(parents=True)
    (mig / "0099_x.sql").write_text("select 1;", encoding="utf-8")
    assert be.build_backend(src, app_version="1.2.3", **kw) != first and len(run.calls) == 2
    linux = be.build_backend(src, target="x86_64-unknown-linux-gnu", **kw)
    assert "backend-x86_64-unknown-linux-gnu" in linux.parts and run.calls[-1][-2:] == ["--target", "x86_64-unknown-linux-gnu"]


@pytest.mark.parametrize("system", ["darwin", "win32", "linux"])
def test_only_a_mac_builds_the_backend_with_the_quicker_settings(tmp_path: Path, monkeypatch, system: str) -> None:
    import tomllib

    monkeypatch.setattr(be.sys, "platform", system)
    run = _FakeBackendCargo()
    be.build_backend(_launcher_src(tmp_path), cache_root=tmp_path / "c", cargo="cargo", run=run)
    said = [run.calls[0][i + 1] for i, word in enumerate(run.calls[0]) if word == "--config"]
    if system != "darwin":
        assert said == []
        return
    # As cargo reads them: one table over Cargo.toml's, which keeps the rest (strip, panic, opt-level).
    profile = tomllib.loads("\n".join(said))["profile"]["backend"]
    assert profile == {"lto": "off", "package": {"backend": {"codegen-units": 2}}}
    kept = tomllib.loads((BUILD.parent / "native_launcher" / "Cargo.toml").read_text(encoding="utf-8"))["profile"]
    assert {**kept["release"], **kept["backend"]} == {
        "inherits": "release", "lto": True, "codegen-units": 1, "opt-level": 3, "panic": "unwind", "strip": True}


def test_backend_failure_stops_the_build(tmp_path: Path) -> None:
    src = _launcher_src(tmp_path)
    assert "rc=101" in _fails(be.build_backend, src, cache_root=tmp_path / "c", cargo="cargo", run=_FakeBackendCargo(rc=101))
    app = tmp_path / "app"
    app.mkdir()
    _fails(be.place_backend, None, app)
    assert list(app.iterdir()) == []


def test_the_picture_library_is_built_and_named_for_the_spec(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setenv("DUCKY_PICTURES_LIB", "")
    calls = []

    def cargo(cmd, cwd=None):
        calls.append(cmd)
        out = Path(cmd[cmd.index("--target-dir") + 1]) / "backend"
        out.mkdir(parents=True, exist_ok=True)
        (out / be.PICTURES_LIB).write_bytes(b"lib")
        return type("P", (), {"returncode": 0})()

    built = be.build_pictures(tmp_path, cache_root=tmp_path / "c", cargo="cargo", run=cargo)
    assert built.read_bytes() == b"lib" and be.os.environ["DUCKY_PICTURES_LIB"] == str(built)
    assert calls[0][1:6] == ["build", "--profile", "backend", "-p", "pictures"]
    failed = lambda cmd, cwd=None: type("P", (), {"returncode": 101})()  # noqa: E731
    assert "rc=101" in _fails(be.build_pictures, tmp_path, cache_root=tmp_path / "d", cargo="cargo", run=failed)


def test_every_build_packs_duckys_pictures_and_never_pillow() -> None:
    text = Path(be.__file__).read_text(encoding="utf-8")
    parts = [text.index(f"def {name}(") for name in ("main_linux", "mac_names", "main_macos", "main")]
    linux, mac, win = text[parts[0]:parts[1]], text[parts[2]:parts[3]], text[parts[3]:]
    for body in (linux, mac, win):
        # Before the icon, which it draws, and before PyInstaller, whose spec packs it.
        assert body.index("build_pictures(") < body.index("write_ico(ico_path)") < body.index('"PyInstaller"')
    assert "_pictures_bins" in SPEC_TEXT and '"PIL._native" not in _pure_names' in SPEC_TEXT
    wanted = (BUILD.parent / "requirements.txt").read_text(encoding="utf-8").lower().splitlines()
    assert not [line for line in wanted if line.startswith(("pillow", "pystray"))]  # pystray installs Pillow


def test_backend_is_placed_beside_the_app_on_every_platform() -> None:
    text = Path(be.__file__).read_text(encoding="utf-8")
    win = text[text.index("def main() -> int:"):]
    linux = text[text.index("def main_linux("): text.index("def mac_names(")]
    mac = text[text.index("def main_macos("): text.index("def main() -> int:")]
    for body in (linux, mac):
        assert "build_backend(" in body and "place_backend(" in body
    # Windows: Ducky-Backend.exe is the forwarder place_launcher writes, not a 55 MB copy.
    assert "build_backend(" not in win and "place_backend(" not in win
    assert 'place_launcher(launcher_exe, wrote, f"{exe_stem}.exe")' in win
    assert 'place_backend(backend, out / "Contents" / "MacOS")' in mac


def test_backend_is_copied_into_the_app_folder(tmp_path: Path) -> None:
    exe = tmp_path / "cached" / be.BACKEND_EXE
    exe.parent.mkdir()
    exe.write_bytes(b"backend")
    app = tmp_path / "app"
    app.mkdir()
    assert be.place_backend(exe, app).read_bytes() == b"backend"


# --- Linux build ---------------------------------------------------------------------
BUILD = Path(__file__).resolve().parent
SPEC_TEXT = (BUILD / "unified.spec").read_text(encoding="utf-8")


class _FakeLinuxBuild:
    def __init__(self, rc: int = 0) -> None:
        self.calls: list[list[str]] = []
        self.envs: list[dict] = []
        self.rc = rc

    def __call__(self, cmd, cwd=None, env=None):
        self.calls.append(list(cmd))
        self.envs.append(env)
        if self.rc == 0:
            out = Path(env["CARGO_TARGET_DIR"]) / cmd[-1] / "release"
            out.mkdir(parents=True, exist_ok=True)
            (out / be.LINUX_LAUNCHER).write_bytes(b"\x7fELF launcher")

        class _P:
            returncode = self.rc

        return _P()


def _linux_launcher_src(tmp_path: Path) -> Path:
    src = _launcher_src(tmp_path)
    (src / "linux-build.sh").write_text("#!/bin/bash\n", encoding="utf-8")
    return src


def test_linux_names_keep_the_bridge_stem_the_launcher_looks_for() -> None:
    assert be.linux_names(dev_build=False) == ("uefn-ducky", "uefn-ducky-bridge")
    assert be.linux_names(dev_build=True) == ("uefn-ducky-dev", "uefn-ducky-dev-bridge")
    assert all(name.lower().endswith("-bridge") for name in (be.linux_names(dev_build=False)[1],))


def test_linux_launcher_target_per_cpu() -> None:
    assert be.linux_launcher_target("x86_64") == "x86_64-unknown-linux-gnu"
    assert be.linux_launcher_target("aarch64") == "aarch64-unknown-linux-gnu"
    with pytest.raises(SystemExit):
        be.linux_launcher_target("riscv64")


def test_linux_launcher_builds_once_per_source_and_version(tmp_path: Path) -> None:
    src = _linux_launcher_src(tmp_path)
    run = _FakeLinuxBuild()
    kw = dict(target="x86_64-unknown-linux-gnu", cache_root=tmp_path / "c", run=run)
    first = be.build_linux_launcher(src, app_version="1.2.3", **kw)
    assert first.read_bytes() == b"\x7fELF launcher" and first.name == "Ducky-Launcher"
    assert run.calls[0][0] == "bash" and run.calls[0][1:] == [str(src / "linux-build.sh"), "x86_64-unknown-linux-gnu"]
    assert run.envs[0]["DUCKY_APP_VERSION"] == "1.2.3"
    assert be.build_linux_launcher(src, app_version="1.2.3", **kw) == first and len(run.calls) == 1
    assert be.build_linux_launcher(src, app_version="1.2.4", **kw) != first and len(run.calls) == 2


def test_a_prebuilt_build_takes_the_programs_of_this_source_and_never_builds_its_own(tmp_path: Path, monkeypatch) -> None:
    """A release builds the two Linux programs on other runners (store-publish.yml linux-rust) and
    hands their build cache over: a hit packs them, a miss (other source or version) stops."""
    src = _linux_launcher_src(tmp_path)
    target, cache = "x86_64-unknown-linux-gnu", tmp_path / "c"
    launcher, backend = _FakeLinuxBuild(), _FakeBackendCargo()
    made = be.build_linux_launcher(src, app_version="1.2.3", target=target, cache_root=cache, run=launcher)
    made_backend = be.build_backend(src, app_version="1.2.3", target=target, cache_root=cache, cargo="cargo", run=backend)
    # The folders linux-rust hands over: everything named after the target, never cargo's own.
    assert {p.name for p in cache.glob("*-unknown-linux-gnu")} == {made.parents[1].name, made_backend.parents[1].name}
    monkeypatch.setenv("DUCKY_RUST_PREBUILT", "1")
    assert be.build_linux_launcher(src, app_version="1.2.3", target=target, cache_root=cache, run=launcher) == made
    assert be.build_backend(src, app_version="1.2.3", target=target, cache_root=cache, cargo="cargo", run=backend) == made_backend
    with pytest.raises(SystemExit, match="no prebuilt Ducky-Launcher"):
        be.build_linux_launcher(src, app_version="1.2.4", target=target, cache_root=cache, run=launcher)
    with pytest.raises(SystemExit, match="no prebuilt Ducky-Backend"):
        be.build_backend(src, app_version="1.2.4", target=target, cache_root=cache, cargo="cargo", run=backend)
    assert len(launcher.calls) == len(backend.calls) == 1


def test_linux_launcher_failure_stops_the_build(tmp_path: Path) -> None:
    src = _linux_launcher_src(tmp_path)
    assert "rc=1" in _fails(be.build_linux_launcher, src, app_version="1", target="t", cache_root=tmp_path / "c",
                            run=_FakeLinuxBuild(rc=1))
    _fails(be.build_linux_launcher, tmp_path / "none", app_version="1", target="t", cache_root=tmp_path / "c")


def test_linux_cache_root_follows_xdg(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setenv("XDG_CACHE_HOME", str(tmp_path))
    assert be.linux_cache_root() == tmp_path / "UEFN-Ducky" / "build_cache" / "launcher"


def test_linux_build_folder_check(tmp_path: Path) -> None:
    app, bridge = be.linux_names(dev_build=False)
    assert "uefn-ducky" in be.missing_linux_files(tmp_path, app, bridge)
    for name in (app, bridge, be.LINUX_LAUNCHER, be.BACKEND_EXE, "_internal/libportaudio.so.2", "_internal/libXss.so.1",
                 f"_internal/{be.PICTURES_LIB}",
                 *(f"_internal/models/search/{n}" for n in be.SEARCH_MODEL_FILES)):
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / name).write_bytes(b"x")
    # No PyGObject: the window cannot open, so the folder is not done.
    assert be.missing_linux_files(tmp_path, app, bridge) == [
        "_internal/gi/_gi*.so", "_internal/gi_typelibs/WebKit2-4.1.typelib"]
    for name in ("_internal/gi/_gi.cpython-312-x86_64-linux-gnu.so", "_internal/gi_typelibs/WebKit2-4.1.typelib"):
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / name).write_bytes(b"x")
    assert be.missing_linux_files(tmp_path, app, bridge) == []


def test_linux_build_deps_name_the_missing_headers() -> None:
    class Done:
        def __init__(self, rc):
            self.returncode = rc

    assert be.missing_linux_build_deps(which=lambda _: None) == ["pkg-config"]
    have = {"cairo"}
    run = lambda cmd: Done(0 if cmd[-1] in have else 1)  # noqa: E731
    assert be.missing_linux_build_deps(run=run, which=lambda _: "/usr/bin/pkg-config") == ["gobject-introspection-1.0"]
    have.add("gobject-introspection-1.0")
    assert be.missing_linux_build_deps(run=run, which=lambda _: "/usr/bin/pkg-config") == []
    assert "libgirepository1.0-dev" in be.LINUX_BUILD_APT and "gir1.2-webkit2-4.1" in be.LINUX_BUILD_APT
    assert "libxss1" in be.LINUX_BUILD_APT


def test_spec_linux_branch_bundles_libxss_for_tkinter() -> None:
    # libX* stays the host's, but libXss is not on every WebKitGTK host: it must ship.
    assert 'LINUX_XSS = "libXss.so.1"' in SPEC_TEXT
    assert "_linux_bins.append((str(_xss)" in SPEC_TEXT
    assert "if dest in _tk_keep:" in SPEC_TEXT and "_webkit_libs -= _tk_keep" in SPEC_TEXT
    assert "frozen build is missing {LINUX_XSS}" in SPEC_TEXT


def test_linux_freeze_installs_pygobject_below_girepository_2() -> None:
    req = (BUILD / "linux" / "appimage" / "requirements-gi.txt").read_text(encoding="utf-8")
    assert 'PyGObject>=3.42,<3.50; sys_platform == "linux"' in req
    # Not in requirements.txt: installs without the GI headers (linux-tests, Windows) stay as they were.
    lines = (BUILD.parent / "requirements.txt").read_text(encoding="utf-8").splitlines()
    assert not [ln for ln in lines if ln.lower().startswith(("pygobject", "pycairo"))]
    text = Path(be.__file__).read_text(encoding="utf-8")
    linux = text[text.index("def main_linux("): text.index("def main() -> int:")]
    assert '"-r", str(gi_req)' in linux and "missing_linux_build_deps()" in linux
    assert "gi_req" not in text[text.index("def main() -> int:"):]


def test_spec_linux_bundles_pygobject_and_keeps_the_host_gtk() -> None:
    for name in ('_linux_hidden += ["gi", "cairo"]', '"WebKit2": "4.1"', '"Gtk": "3.0"', '"Soup": "3.0"',
                 '"libwebkit2gtk-"', '"libglib-2.0."', '"pyi_rth_gtk"', "a.scripts = [e for e in a.scripts"):
        assert name in SPEC_TEXT, name
    # Windows gets the same empty hooksconfig as before.
    assert 'hooksconfig={"gi": {"module-versions": LINUX_GI_VERSIONS' in SPEC_TEXT
    assert "    if LINUX\n    else {}," in SPEC_TEXT
    # The host WebKitGTK's whole ldd closure stays the host's (22.04's libnghttp2 broke 24.04's libsoup).
    assert "_webkit_libs = _ldd(_webkit)" in SPEC_TEXT and "dest in _webkit_libs" in SPEC_TEXT
    # ...and so does whatever the host-side GIO modules / pixbuf loaders link (22.04's gnutls on fedora).
    assert "_webkit_libs |= _ldd(_e[1])" in SPEC_TEXT
    # PyInstaller puts GIO modules (libgiognutls.so, which links gnutls) in gio_modules/.
    assert 'LINUX_HOST_DIRS = ("gio_modules",' in SPEC_TEXT
    # PyInstaller has no WebKit2/JavaScriptCore hooks: ours collect the 4.1 typelibs.
    assert 'hookspath=[str(LINUX_DIR / "pyi_hooks")] if LINUX else [],' in SPEC_TEXT
    hooks = BUILD / "linux" / "appimage" / "pyi_hooks"
    for mod in ("WebKit2", "JavaScriptCore"):
        assert f'GiModuleInfo("{mod}", "4.1")' in (hooks / f"hook-gi.repository.{mod}.py").read_text(encoding="utf-8")
        assert "add_runtime_module" in (hooks / "pre_safe_import_module" / f"hook-gi.repository.{mod}.py").read_text(
            encoding="utf-8")


def test_runtime_smoke_boots_the_plugin_host() -> None:
    smoke = (BUILD.parent / "ducky_app" / "frontend" / "runtime_smoke.py").read_text(encoding="utf-8")
    assert "sidecar.handlers(" in smoke and "ensure_plugins_loaded(" in smoke
    container = (BUILD / "linux" / "appimage" / "smoke_container.sh").read_text(encoding="utf-8")
    assert 'r.get("plugin_host")' in container


def test_main_sends_linux_to_its_own_build_and_windows_runs_as_before() -> None:
    text = Path(be.__file__).read_text(encoding="utf-8")
    main = text[text.index("def main() -> int:"):]
    head = main[: main.index("dev_build")]
    assert 'if sys.platform.startswith("linux"):\n        return main_linux(args)' in head
    linux = text[text.index("def main_linux("): text.index("def main() -> int:")]
    # Shared with Windows: the same version file, bump and PyInstaller pin.
    assert "_bump_package_version(init_py)" in linux and "pyinstaller==6.22.3" in main
    assert linux.index("_bump_package_version") < linux.index("build_linux_launcher(")
    assert "pyinstaller==6.22.3" in linux


def test_spec_linux_branch_bundles_sounddevice_and_portaudio() -> None:
    assert 'LINUX_PORTAUDIO = "libportaudio.so.2"' in SPEC_TEXT
    for name in ('"sounddevice"', '"_sounddevice"', '"_sounddevice_data"', '"ptyprocess"', '"keyring.backends"'):
        assert name in SPEC_TEXT, name
    assert "runtime_hooks=_linux_rth" in SPEC_TEXT and "_linux_bins" in SPEC_TEXT
    hook = BUILD / "linux" / "appimage" / "pyi_rth_portaudio.py"
    assert 'name == "portaudio"' in hook.read_text(encoding="utf-8")


def test_spec_windows_parts_stay_on_for_windows() -> None:
    # Windows still requires its ffmpeg zip and winpty; only LINUX / MAC skip them.
    assert 'if not LINUX and not (_ffmpeg_bundle / ("ffmpeg" if MAC else "ffmpeg.exe")).is_file():' in SPEC_TEXT
    assert "if not LINUX and not MAC and not _pty_bins and not _pty_datas:" in SPEC_TEXT
    assert 'LINUX = sys.platform.startswith("linux")' in SPEC_TEXT
    assert '"webview.platforms.edgechromium"' in SPEC_TEXT


def test_browser_panes_are_bundled_on_mac_and_linux() -> None:
    """1.2.530 died at start on macOS: browser_overlay loaded cocoa_panes by a string name,
    so PyInstaller never bundled it. Plain imports plus the spec naming both."""
    import ast

    frontend = Path(__file__).resolve().parents[1] / "ducky_app" / "frontend"

    def imported(path: Path) -> set[str]:
        tree = ast.parse(path.read_text(encoding="utf-8"))
        return {f"{n.module}.{a.name}" for n in ast.walk(tree) if isinstance(n, ast.ImportFrom) and n.module
                for a in n.names}

    overlay, panes = frontend / "ui_web" / "browser_overlay.py", frontend / "native_host" / "platform_panes.py"
    assert "frontend.native_host.platform_panes" in imported(overlay)
    assert {"frontend.native_host.cocoa_panes", "frontend.native_host.gtk_panes"} <= imported(panes)
    assert all("__import__(" not in p.read_text(encoding="utf-8") for p in (overlay, panes))
    mac = SPEC_TEXT[SPEC_TEXT.index("_mac_hidden = ["): SPEC_TEXT.index("a = Analysis(")]
    linux = SPEC_TEXT[SPEC_TEXT.index("_linux_hidden = [\"ptyprocess\""): SPEC_TEXT.index("_mac_hidden = []")]
    assert '"frontend.native_host.cocoa_panes"' in mac
    assert '"frontend.native_host.gtk_panes"' in linux


def test_spec_mac_branch_bundles_a_cocoa_app() -> None:
    assert 'MAC = sys.platform == "darwin"' in SPEC_TEXT
    for name in ('"webview.platforms.cocoa"', '"objc"', '"WebKit"', '"AppKit"', '"PyObjCTools.AppHelper"',
                 "+ _mac_hidden", '_exe_kwargs["target_arch"] = platform.machine()',
                 'name="UEFN Ducky.app"', 'MAC_DIR / "Info.plist.in"', "UEFN_DUCKY_BUILD_ICNS"):
        assert name in SPEC_TEXT, name
    assert "argv_emulation=False" in SPEC_TEXT
    assert SPEC_TEXT.index("app = BUNDLE(") > SPEC_TEXT.index("coll = COLLECT(")


def test_mac_names_keep_the_bridge_stem() -> None:
    assert be.mac_names(dev_build=False) == ("UEFN-Ducky", "UEFN-Ducky-Bridge")
    assert be.mac_names(dev_build=True) == ("UEFN-Ducky-Dev", "UEFN-Ducky-Dev-Bridge")


def test_macos_app_check(tmp_path: Path) -> None:
    app = tmp_path / be.MAC_APP
    assert "Contents/MacOS/UEFN-Ducky" in be.missing_macos_files(app)
    names = ["Contents/MacOS/UEFN-Ducky", "Contents/MacOS/UEFN-Ducky-Bridge", f"Contents/MacOS/{be.BACKEND_EXE}",
             "Contents/Info.plist",
             "Contents/Frameworks/tools/ffmpeg/ffmpeg", "Contents/Frameworks/tools/ffmpeg/ffprobe",
             f"Contents/Frameworks/{be.PICTURES_LIB}",
             *(f"Contents/Frameworks/models/search/{n}" for n in be.SEARCH_MODEL_FILES)]
    for name in names:
        (app / name).parent.mkdir(parents=True, exist_ok=True)
        (app / name).write_bytes(b"x")
    # No PyObjC: the Cocoa window cannot open.
    assert be.missing_macos_files(app) == ["Contents/Frameworks/objc/_objc*.so"]
    (app / "Contents/Frameworks/objc").mkdir(parents=True)
    (app / "Contents/Frameworks/objc/_objc.cpython-312-darwin.so").write_bytes(b"x")
    assert be.missing_macos_files(app) == []
    (app / "Contents/Frameworks/tools/ffmpeg/ffprobe").unlink()
    assert be.missing_macos_files(app) == ["Contents/Frameworks/tools/ffmpeg/ffprobe"]


def test_main_sends_macos_to_its_own_build() -> None:
    text = Path(be.__file__).read_text(encoding="utf-8")
    main = text[text.index("def main() -> int:"):]
    assert 'if sys.platform == "darwin":\n        return main_macos(args)' in main[: main.index("dev_build")]
    mac = text[text.index("def main_macos("): text.index("def main() -> int:")]
    for name in ("ensure_macos_bundle()", "ensure_search_model()", "_build_react_panel(root)", "make_icns(",
                 "pyinstaller==6.22.3", "UEFN_DUCKY_APP_VERSION", "missing_macos_files(", "plutil", "_run_runtime_smoke("):
        assert name in mac, name
    assert mac.index("_bump_package_version") < mac.index('"PyInstaller"')
    assert "build_launcher(" not in mac  # the Rust launcher is phase 2 on Mac


def test_portaudio_hook_finds_the_bundled_library(tmp_path: Path, monkeypatch) -> None:
    import ctypes.util
    import runpy

    real = ctypes.util.find_library
    (tmp_path / "libportaudio.so.2").write_bytes(b"\x7fELF")
    monkeypatch.setattr(sys, "_MEIPASS", str(tmp_path), raising=False)
    try:
        runpy.run_path(str(BUILD / "linux" / "appimage" / "pyi_rth_portaudio.py"))
        assert ctypes.util.find_library("portaudio") == str(tmp_path / "libportaudio.so.2")
    finally:
        ctypes.util.find_library = real


def test_spec_hidden_imports_name_modules_that_exist() -> None:
    root = Path(__file__).resolve().parent.parent
    spec_text = (root / "build" / "unified.spec").read_text(encoding="utf-8")
    assert be.missing_hidden_imports(spec_text, root / "ducky_app") == []


def test_a_deleted_hidden_import_fails_the_check(tmp_path: Path) -> None:
    (tmp_path / "frontend").mkdir()
    (tmp_path / "frontend" / "__init__.py").write_text("")
    (tmp_path / "frontend" / "launcher.py").write_text("")
    spec_text = '["frontend", "frontend.launcher", "frontend.updater", "numpy"]'
    assert be.missing_hidden_imports(spec_text, tmp_path) == ["frontend.updater"]
