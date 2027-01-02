#!/usr/bin/env python3
"""
Build frozen ``UEFN-Ducky-<version>.exe`` into ``dist/`` (repo root).

``build/`` keeps only **scripts and the spec**; intermediates (``pyinstaller-dist/``,
``unified-work/``) are gitignored. Each run: validate ``ducky_app/uefn_listener/`` → build React panel → bump app
version → PyInstaller freeze (which ships the plaintext ``uefn_listener/`` tree as ``bundle/uefn_listener``).

- Double-click → setup GUI (Apply, Deploy, Test).
- IDE spawns the same file with ``bridge --port …`` for MCP stdio (any filename — Apply uses
  ``sys.executable``).

PyInstaller writes into ``build/pyinstaller-dist/`` then copies to ``dist/UEFN-Ducky-<version>.exe``.
If that exact file is locked, writes ``UEFN-Ducky-<version>.pending.exe`` instead.

Usage (from repo root):
  py build/build_exes.py

Version: EVERY build bumps patch in ``ducky_app/frontend/__init__.py``. Output filename includes the
version (e.g. ``UEFN-Ducky-1.0.39.exe``). Rename the file freely — Settings → IDEs → Apply writes
whatever executable you are running into Cursor/Claude.

Requires: any Python 3.10+ (``py`` or ``python`` on PATH). No Python 3.11 needed — the listener
ships as plaintext and runs on UEFN's embedded 3.11 at load time.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path


@contextmanager
def timed(label: str):
    """Print ``[time] <label>: Ns`` when the block ends, like publish_app's."""
    start = time.monotonic()
    try:
        yield
    finally:
        print(f"[time] {label}: {time.monotonic() - start:.0f}s", flush=True)


def _read_package_version(init_py: Path) -> str:
    text = init_py.read_text(encoding="utf-8")
    m = re.search(r'(?m)^(__version__\s*=\s*["\'])([^"\']+)(["\'])', text)
    if not m:
        print(f"ERROR: No __version__ assignment in {init_py}", file=sys.stderr)
        raise SystemExit(1)
    return m.group(2).strip()


def _bump_package_version(init_py: Path) -> str:
    """
    Increment patch (third segment) by 1. ``0.0.11`` → ``0.0.12``.
    Strips a legacy ``+N`` suffix before parsing (``0.0.11+10`` → next ``0.0.12``).
    """
    text = init_py.read_text(encoding="utf-8")
    m = re.search(r'(?m)^(__version__\s*=\s*["\'])([^"\']+)(["\'])', text)
    if not m:
        print(f"ERROR: No __version__ assignment in {init_py}", file=sys.stderr)
        raise SystemExit(1)
    v = m.group(2).strip()
    base = v.partition("+")[0].strip()
    parts = base.split(".")
    if len(parts) != 3:
        print(
            f"ERROR: __version__ must be MAJOR.MINOR.PATCH (optional legacy +suffix), got {v!r}",
            file=sys.stderr,
        )
        raise SystemExit(1)
    a, b, c = int(parts[0]), int(parts[1]), int(parts[2])
    c += 1
    new_v = f"{a}.{b}.{c}"
    new_text = text[: m.start(2)] + new_v + text[m.end(2) :]
    init_py.write_text(new_text, encoding="utf-8")
    print(f"Bumped package version -> {new_v} ({init_py})")
    return new_v


def _validate_listener_source(listener_root: Path) -> None:
    """Refuse to freeze if ``uefn_listener/listener`` is missing or corrupt (folders named like ``*.py``).

    The exe ships the plaintext ``uefn_listener/`` tree (unified.spec → ``bundle/uefn_listener``); UEFN-Ducky.exe
    copies it to AppData on launch. No bytecode compile, no zip — plaintext runs on UEFN's 3.11.
    """
    listener = listener_root / "listener"
    if not (listener / "bootstrap.py").is_file():
        print(f"ERROR: Missing {listener / 'bootstrap.py'}", file=sys.stderr)
        raise SystemExit(1)
    for p in listener.rglob("*"):
        if p.is_dir() and p.name.endswith((".py", ".pyc")):
            print(f"ERROR: Invalid listener tree — directory named like a Python file: {p}", file=sys.stderr)
            raise SystemExit(1)


# Quoted first-party module names in unified.spec ("frontend.x", "backend.y.z").
_SPEC_APP_MODULE = re.compile(r"""["']((?:frontend|backend)(?:\.\w+)*)["']""")


def missing_hidden_imports(spec_text: str, app_root: Path) -> list[str]:
    """App modules the spec names that have no .py or package under ``app_root``.

    PyInstaller only warns on a missing hidden import, so a deleted module would
    ship silently and fail at runtime instead of at build time.
    """
    missing = []
    for name in dict.fromkeys(_SPEC_APP_MODULE.findall(spec_text)):
        base = app_root.joinpath(*name.split("."))
        if not (base.with_suffix(".py").is_file() or (base / "__init__.py").is_file()):
            missing.append(name)
    return missing


def node_modules_current(web_dir: Path) -> bool:
    """npm's own record of the installed tree (node_modules/.package-lock.json) is at least as
    new as package-lock.json: an install would change nothing. The release's fresh worktree
    runs npm ci just before the build."""
    lock, installed = web_dir / "package-lock.json", web_dir / "node_modules" / ".package-lock.json"
    return lock.is_file() and installed.is_file() and installed.stat().st_mtime >= lock.stat().st_mtime


PIP_STAMP_MAX_AGE_S = 24 * 3600


def pip_stamp(files: list[Path], python: str = sys.executable, stamp_dir: Path | None = None) -> Path:
    """The stamp a pip install of exactly these requirement files with this Python leaves."""
    h = hashlib.sha256(python.encode())
    for f in files:
        h.update(f.read_bytes())
    base = stamp_dir or Path(os.environ.get("LOCALAPPDATA") or tempfile.gettempdir()) / "UEFN-Ducky" / "pip-stamps"
    return base / f"{h.hexdigest()[:24]}.ok"


def pip_fresh(stamp: Path, now: float | None = None) -> bool:
    """Same requirements installed in the last day: skip pip. ponytail: a day old, --upgrade
    runs again, so a fixed ">=" dependency still lands within a day (the security gate audits too)."""
    return stamp.is_file() and (now or time.time()) - stamp.stat().st_mtime < PIP_STAMP_MAX_AGE_S


NODE_HEAP_FLAG = "--max-old-space-size=4096"


def npm_env(base: dict[str, str] | None = None) -> dict[str, str]:
    """Env for npm: Node's default heap runs out building the panel on the Mac runners."""
    env = dict(os.environ if base is None else base)
    opts = env.get("NODE_OPTIONS", "")
    if "--max-old-space-size" not in opts:
        env["NODE_OPTIONS"] = f"{opts} {NODE_HEAP_FLAG}".strip()
    return env


def _build_react_panel(root: Path) -> None:
    """Build ducky_app/frontend/ui_web/web/dist for PyInstaller embed."""
    web_dir = root / "ducky_app" / "frontend" / "ui_web" / "web"
    if not (web_dir / "package.json").is_file():
        print(f"ERROR: Missing {web_dir / 'package.json'}", file=sys.stderr)
        raise SystemExit(1)
    npm = shutil.which("npm")
    if not npm:
        print("ERROR: npm not found on PATH — install Node.js to build the React panel.", file=sys.stderr)
        raise SystemExit(1)
    dist = web_dir / "dist"
    if dist.is_dir():
        shutil.rmtree(dist)
        print(f"Cleaned React panel dist: {dist}")
    cmds = [[npm, "run", "build"]]
    if not node_modules_current(web_dir):
        cmds.insert(0, [npm, "install"])
    else:
        print("node_modules matches package-lock.json (npm ci already ran): no npm install")
    env = npm_env()
    for cmd in cmds:
        print(">", " ".join(cmd), f"(cwd={web_dir})")
        subprocess.run(cmd, check=True, cwd=str(web_dir), env=env)
    if not (dist / "index.html").is_file():
        print(f"ERROR: React build did not produce {dist / 'index.html'}", file=sys.stderr)
        raise SystemExit(1)
    ducky_app = root / "ducky_app"
    for p in (root, ducky_app):
        s = str(p)
        if s not in sys.path:
            sys.path.insert(0, s)
    from frontend.ui_web.panel_httpd import verify_panel_dist

    try:
        verify_panel_dist(dist)
    except FileNotFoundError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        raise SystemExit(1) from exc
    print(f"Verified React panel dist: {dist}")


APP_DESCRIPTION = "UEFN Ducky"
BRIDGE_DESCRIPTION = "UEFN Ducky"
# host\UEFN-Ducky.exe. Task Manager keeps a process in the app's row by its file name and
# lists it there under its FileDescription (Dec 10 2026), so the host can say what it is.
HOST_DESCRIPTION = "UEFN Ducky Plugin Host"


def _version_info_text(app_version: str, exe_stem: str, description: str = APP_DESCRIPTION) -> str:
    """PyInstaller VSVersionInfo file (EXE(version=...) input).

    ``description`` becomes FileDescription, which is the name Windows Task
    Manager shows on the Processes tab. Every process frozen from one binary
    reports the same string, so the app and the IDE bridge get their own.
    """
    parts = [int(p) for p in app_version.split(".")]
    while len(parts) < 4:
        parts.append(0)
    vers = tuple(parts[:4])
    ver4 = ".".join(str(n) for n in vers)
    year = time.strftime("%Y")
    return f"""\
VSVersionInfo(
  ffi=FixedFileInfo(
    filevers={vers!r},
    prodvers={vers!r},
    mask=0x3F,
    flags=0x0,
    OS=0x40004,
    fileType=0x1,
    subtype=0x0,
    date=(0, 0),
  ),
  kids=[
    StringFileInfo([
      StringTable('040904B0', [
        StringStruct('CompanyName', 'UEFN Ducky'),
        StringStruct('FileDescription', '{description}'),
        StringStruct('FileVersion', '{ver4}'),
        StringStruct('InternalName', '{exe_stem}'),
        StringStruct('LegalCopyright', '(c) {year} UEFN Ducky. All rights reserved.'),
        StringStruct('OriginalFilename', '{exe_stem}.exe'),
        StringStruct('ProductName', 'UEFN Ducky'),
        StringStruct('ProductVersion', '{ver4}'),
      ]),
    ]),
    VarFileInfo([VarStruct('Translation', [1033, 1200])]),
  ],
)
"""


def _parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Build frozen UEFN-Ducky.exe into dist/")
    p.add_argument(
        "--dev",
        action="store_true",
        help="Build UEFN-Ducky-Dev-<version>.exe (inspector on; uses Vite when localhost:5173 is up)",
    )
    p.add_argument(
        "--no-bump",
        action="store_true",
        help="Use current __version__ without incrementing (pair with release+dev in one build_all run)",
    )
    p.add_argument(
        "--rust-only",
        choices=("launcher", "backend"),
        help="Linux: build this one program at the current __version__ into the build cache and stop "
        "(store-publish.yml's linux-rust jobs)",
    )
    return p.parse_args()


def _stale_artifact_patterns(*, dev_build: bool) -> tuple[str, ...]:
    if dev_build:
        return ("UEFN-Ducky-Dev-*.exe", "UEFN-Ducky-Dev-*.pending.exe")
    return ("UEFN-Ducky-*.exe", "*.pending.exe")


def _is_stale_artifact(path: Path, *, dev_build: bool, keep: Path) -> bool:
    if not path.is_file() or path.resolve() == keep.resolve():
        return False
    name = path.name
    if dev_build:
        return name.startswith("UEFN-Ducky-Dev-")
    if name.startswith("UEFN-Ducky-Dev-"):
        return False
    return name.startswith("UEFN-Ducky-") or name.endswith(".pending.exe")


def _run_runtime_smoke(exe: Path) -> int:
    """Boot the frozen EXE headlessly. Fail the build if prompt/store imports die."""
    report_path = Path(tempfile.gettempdir()) / "uefn_ducky_runtime_smoke.json"
    try:
        report_path.unlink(missing_ok=True)
    except OSError:
        pass
    print(f"=== Runtime smoke ({exe.name} --runtime-smoke) ===")
    try:
        proc = subprocess.run(
            [str(exe), "--runtime-smoke", str(report_path)],
            timeout=180,
        )
    except subprocess.TimeoutExpired:
        print("ERROR: runtime-smoke timed out", file=sys.stderr)
        return 1
    if proc.returncode != 0:
        detail = ""
        if report_path.is_file():
            detail = " " + report_path.read_text(encoding="utf-8", errors="replace")[:500]
        print(f"ERROR: runtime-smoke rc={proc.returncode}{detail}", file=sys.stderr)
        return 1
    if not report_path.is_file():
        print("ERROR: runtime-smoke wrote no report", file=sys.stderr)
        return 1
    try:
        report = json.loads(report_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        print(f"ERROR: runtime-smoke report is not JSON: {exc}", file=sys.stderr)
        return 1
    if not report.get("ok"):
        print(f"ERROR: runtime-smoke not ok: {report}", file=sys.stderr)
        return 1
    print("runtime-smoke ok")
    return 0


def duplicate_ffmpeg_dlls(app_dir: Path) -> list[str]:
    """ffmpeg DLLs shipped both in _internal/tools/ffmpeg and at the top of _internal.

    The top copy is PyInstaller's dependency scan of ffmpeg.exe; nothing loads it, and it
    added ~40 MB to the download (unified.spec filters it out).
    """
    internal = app_dir / "_internal"
    tools = internal / "tools" / "ffmpeg"
    if not tools.is_dir():
        return []
    return sorted(dll.name for dll in tools.glob("*.dll") if (internal / dll.name).is_file())


SEARCH_MODEL_FILES = ("embeddings.f16.npy", "tokenizer.json", "config.json")


# What pywebview's edgechromium backend loads.
WEBVIEW_DLLS = (
    "Microsoft.Web.WebView2.Core.dll",
    "Microsoft.Web.WebView2.WinForms.dll",
    "runtimes/win-x64/native/WebView2Loader.dll",
    "runtimes/win-arm64/native/WebView2Loader.dll",
    "runtimes/win-x86/native/WebView2Loader.dll",
)


def missing_webview_dlls(app_dir: Path) -> list[str]:
    """WebView2 DLLs the built app lacks in _internal/webview/lib (the window could not start)."""
    lib = app_dir / "_internal" / "webview" / "lib"
    return [name for name in WEBVIEW_DLLS if not (lib / name).is_file()]


def missing_search_model_files(app_dir: Path) -> list[str]:
    """Search model files the built app lacks (skill search would run on keywords only)."""
    folder = app_dir / "_internal" / "models" / "search"
    return [name for name in SEARCH_MODEL_FILES if not (folder / name).is_file()]


LAUNCHER_EXE = "Ducky-Launcher.exe"
# native_launcher/crates/forward: a few hundred KB, shipped as Ducky-Launcher.exe and
# Ducky-Backend.exe so the 55 MB launcher ships once (three copies broke the Store's update
# pack limit in 1.2.543). Both names hand their start to the root's UEFN-Ducky.exe.
FORWARD_EXE = "Ducky-Forward.exe"
# The walls helper for sandbox terminals (crates/backend console_main.rs): a console program,
# because Windows connects only a console program to a terminal's pseudo console. Without it
# beside UEFN-Ducky.exe the windowless launcher is the helper and every walled terminal (so
# every plain sandbox_run) ends at once with exit 125 and no words.
SANDBOX_EXEC_EXE = "Ducky-Sandbox-Exec.exe"
# webview2-com-sys links this at load time: the launcher cannot even print --version without it.
LAUNCHER_DLL = "WebView2Loader.dll"


def win_arch(machine: str | None = None) -> str:
    """``arm64`` on an arm64 Windows build machine, else ``x64`` (PyInstaller and cargo
    build for the machine they run on)."""
    import platform

    raw = (platform.machine() if machine is None else machine).lower()
    return "arm64" if raw in ("arm64", "aarch64") else "x64"


def find_loader_dll(target_dir: Path, arch: str | None = None) -> Path | None:
    """The WebView2Loader.dll (this machine's CPU) webview2-com-sys's build script put under ``target_dir``."""
    arch = arch or win_arch()
    # Older cargo writes build/webview2-com-sys-<hash>/out, newer build-dir layouts
    # build/webview2-com-sys/<hash>/out: take either.
    found = [
        p
        for p in target_dir.rglob(LAUNCHER_DLL)
        if p.parent.name == arch and p.parent.parent.name == "out"
        and any(part.startswith("webview2-com-sys") for part in p.relative_to(target_dir).parts)
    ]
    # ponytail: newest wins when old build-script dirs linger in the shared target dir.
    return max(found, key=lambda p: p.stat().st_mtime) if found else None
# Build output and editor/VCS litter never change the launcher binary.
_LAUNCHER_HASH_SKIP_DIRS = frozenset({"target", ".git", ".idea", ".vscode"})


def launcher_source_files(src: Path) -> list[Path]:
    """Files under ``native_launcher/`` that decide the launcher binary, sorted."""
    files: list[Path] = []
    for p in src.rglob("*"):
        rel = p.relative_to(src)
        if any(part in _LAUNCHER_HASH_SKIP_DIRS for part in rel.parts[:-1]):
            continue
        if p.is_file():
            files.append(p)
    return sorted(files, key=lambda p: p.relative_to(src).as_posix())


def launcher_source_hash(src: Path, app_version: str = "") -> str:
    """SHA-256 over every source file's relative path and bytes (``target/`` excluded),
    the store migrations Ducky-Backend builds in, plus the app version the launcher
    bakes in for ``--version``."""
    import hashlib

    h = hashlib.sha256()
    h.update(f"app_version={app_version}\0".encode("utf-8"))
    migrations = sorted((src.parent / "ducky_app" / "backend" / "store" / "migrations").glob("*.sql"))
    for p in [*launcher_source_files(src), *migrations]:
        h.update(p.relative_to(src.parent if p in migrations else src).as_posix().encode("utf-8"))
        h.update(b"\0")
        h.update(p.read_bytes())
        h.update(b"\0")
    return h.hexdigest()[:24]


def launcher_cache_root() -> Path:
    base = os.environ.get("LOCALAPPDATA") or str(Path.home() / "AppData" / "Local")
    return Path(base) / "UEFN-Ducky" / "build_cache" / "launcher"


RUST_REQUIRED = "Rust is required: install it with rustup, then build again."
# native_launcher/Cargo.toml [profile.backend]: release, but panic = "unwind" and opt-level 3.
LAUNCHER_PROFILE = "backend"
# The cargo bins build_launcher ships: LAUNCHER_EXE, FORWARD_EXE and SANDBOX_EXEC_EXE.
LAUNCHER_BINS = ("Ducky-Launcher", "Ducky-Forward", "Ducky-Sandbox-Exec")


def launcher_missing(reason: str) -> SystemExit:
    """The build stops: Ducky never builds or ships without the launcher (no opt-out)."""
    return SystemExit(f"ERROR: {reason}; no build without {LAUNCHER_EXE}.\n{RUST_REQUIRED}")


def refuse_rebuild(name: str, digest: str) -> None:
    """``DUCKY_RUST_PREBUILT=1``: another job built the Rust programs for this very source and
    version. A miss means they are for something else, so the build stops, never builds its own."""
    if os.environ.get("DUCKY_RUST_PREBUILT") == "1":
        raise SystemExit(f"ERROR: no prebuilt {name} for source {digest} in the build cache")


def build_launcher(
    src: Path,
    *,
    app_version: str = "",
    cache_root: Path | None = None,
    cargo: str | None = None,
    run=subprocess.run,
) -> Path:
    """Return the cached ``Ducky-Launcher.exe`` for ``src``, running cargo only on a miss.

    No launcher source, no cargo, a failed build or no x64 WebView2Loader.dll stops the
    build (SystemExit, non-zero).
    """
    if not (src / "Cargo.toml").is_file():
        raise launcher_missing(f"no {src / 'Cargo.toml'}")
    cache_root = cache_root or launcher_cache_root()
    digest = launcher_source_hash(src, app_version)
    cached = cache_root / digest / LAUNCHER_EXE
    # An entry without the dll or the forwarder (made before they were cached) is a miss.
    if cached.is_file() and all((cached.parent / name).is_file() for name in (LAUNCHER_DLL, FORWARD_EXE, SANDBOX_EXEC_EXE)):
        print(f"{LAUNCHER_EXE}: cache hit {digest} ({cached})")
        return cached
    cargo = cargo or shutil.which("cargo")
    if not cargo:
        raise launcher_missing("cargo not found on PATH")
    # One shared target dir keeps incremental builds fast across source hashes.
    target_dir = cache_root / "target"
    # The launcher carries the backend (`--backend`), so it builds with the backend's
    # profile: a panic must end one request, not the whole backend (release aborts).
    # Only the three EXEs this build ships. The whole workspace also made Ducky-Backend.exe, a
    # third fat-LTO link of the backend that nothing uses here (the forwarder takes its name);
    # beside the other two it ran the 16 GB arm64 runner out of memory (rustc-LLVM ERROR).
    bins = [arg for name in LAUNCHER_BINS for arg in ("--bin", name)]
    cmd = [cargo, "build", "--profile", LAUNCHER_PROFILE, *bins, "--manifest-path", str(src / "Cargo.toml"), "--target-dir", str(target_dir)]
    print(f"{LAUNCHER_EXE}: cache miss {digest}")
    print(">", " ".join(cmd))
    try:
        # app/build.rs bakes DUCKY_APP_VERSION into --version; pin it to this build's version.
        env = {**os.environ, "DUCKY_APP_VERSION": app_version} if app_version else None
        proc = run(cmd, cwd=str(src), env=env)
    except OSError as exc:
        raise launcher_missing(f"cargo could not start ({exc})") from exc
    built = target_dir / LAUNCHER_PROFILE / LAUNCHER_EXE
    if getattr(proc, "returncode", 1) != 0 or not built.is_file():
        raise launcher_missing(f"cargo build --profile {LAUNCHER_PROFILE} failed (rc={getattr(proc, 'returncode', '?')})")
    dll = find_loader_dll(target_dir)
    if dll is None:
        raise launcher_missing(f"cargo built no {win_arch()} {LAUNCHER_DLL} (webview2-com-sys-*/out/{win_arch()})")
    forward = target_dir / LAUNCHER_PROFILE / FORWARD_EXE
    if not forward.is_file():
        raise launcher_missing(f"cargo built no {FORWARD_EXE}")
    sandbox_exec = target_dir / LAUNCHER_PROFILE / SANDBOX_EXEC_EXE
    if not sandbox_exec.is_file():
        raise launcher_missing(f"cargo built no {SANDBOX_EXEC_EXE}")
    cached.parent.mkdir(parents=True, exist_ok=True)
    # The dll, the forwarder and the helper first: the EXE landing is what makes the entry a hit.
    for source, dest in ((dll, cached.parent / LAUNCHER_DLL), (forward, cached.parent / FORWARD_EXE), (sandbox_exec, cached.parent / SANDBOX_EXEC_EXE), (built, cached)):
        tmp = dest.with_name(dest.name + ".tmp")
        shutil.copy2(source, tmp)
        os.replace(tmp, dest)
    print(f"{LAUNCHER_EXE}: cached {cached}")
    return cached


def place_launcher(launcher: Path | None, app_dir: Path, window: str = "") -> Path:
    """Copy the launcher and its WebView2Loader.dll into ``app_dir``, both or the build stops
    (an EXE without its dll cannot start). ``window``: the name the launcher runs under
    (``UEFN-Ducky.exe``); then the forwarder beside it takes the two legacy names,
    ``Ducky-Launcher.exe`` (old shortcuts, the Run key, an older root's hop) and
    ``Ducky-Backend.exe`` (IDE configs, migrations), each handing its start to ``window``."""
    if launcher is None or not launcher.is_file():
        raise launcher_missing(f"{launcher or LAUNCHER_EXE} missing")
    dll = launcher.parent / LAUNCHER_DLL
    if not dll.is_file():
        raise launcher_missing(f"{dll} missing")
    forward = launcher.parent / FORWARD_EXE
    sandbox_exec = launcher.parent / SANDBOX_EXEC_EXE
    if window and window != LAUNCHER_EXE:
        for needed in (forward, sandbox_exec):
            if not needed.is_file():
                raise launcher_missing(f"{needed} missing")
    shutil.copy2(dll, app_dir / LAUNCHER_DLL)
    if window and window != LAUNCHER_EXE:
        shutil.copy2(launcher, app_dir / window)
        # Beside the window's EXE: the walls look for it next to their own program.
        shutil.copy2(sandbox_exec, app_dir / SANDBOX_EXEC_EXE)
        for name in (LAUNCHER_EXE, BACKEND_EXE):
            shutil.copy2(forward, app_dir / name)
        # host\UEFN-Ducky-Bridge.exe was a second 37 MB copy of the Python app that only handed
        # IDE configs' `bridge` session on to the backend: the forwarder runs that directly.
        bridge = app_dir / HOST_DIR / f"{Path(window).stem}-Bridge.exe"
        if bridge.is_file():
            shutil.copy2(forward, bridge)
    else:
        shutil.copy2(launcher, app_dir / LAUNCHER_EXE)
    dest = app_dir / (window or LAUNCHER_EXE)
    print(f"Placed {dest} + {LAUNCHER_DLL}")
    return dest


# The PyInstaller one-dir (the plugin host, the bridge, _internal) under the build root: the
# launcher takes the root's UEFN-Ducky.exe, so the window, its backend and the plugin host
# all run as UEFN-Ducky.exe and Task Manager groups them as one app.
HOST_DIR = "host"


# Ducky-Backend: the Rust server (ducky.db migrations, the update rollback's hello). Every
# build ships it beside the app's EXE; a build without it stops like one without the launcher.
BACKEND_EXE = "Ducky-Backend" + (".exe" if sys.platform == "win32" else "")

# The Mac app's Rust programs: the window and the server behind it.
MAC_PROGRAMS = ("Ducky-Launcher", "Ducky-Backend")

# On a Mac the backend builds without link-time optimization and in two parts. Measured on GitHub's
# M chip Mac: 43 min 35 s instead of 63 min 41 s, the program 7.7 % bigger; on Linux at most 5 %
# slower over all calls. Windows and Linux keep Cargo.toml's settings.
MAC_BACKEND_SETTINGS = ["--config", 'profile.backend.lto="off"', "--config", "profile.backend.package.backend.codegen-units=2"]


def build_backend(
    src: Path,
    *,
    app_version: str = "",
    target: str | None = None,
    cache_root: Path | None = None,
    cargo: str | None = None,
    run=subprocess.run,
) -> Path:
    """The cached ``Ducky-Backend`` for ``src`` (+ the migrations it builds in), running
    ``cargo build --profile backend -p backend --bin Ducky-Backend`` only on a miss.

    ``--bin``: the package also holds ``Ducky-Sandbox-Exec`` (Windows only, built by
    build_launcher). Without it cargo links both bins at once, two fat-LTO links of the whole
    backend side by side, and the 16 GB arm64 runner runs out of memory and is shut down."""
    if not (src / "Cargo.toml").is_file():
        raise launcher_missing(f"no {src / 'Cargo.toml'}")
    cache_root = cache_root or (linux_cache_root() if sys.platform.startswith("linux") else launcher_cache_root())
    digest = launcher_source_hash(src, app_version)
    cached = cache_root / f"backend-{target or 'host'}" / digest / BACKEND_EXE
    if cached.is_file():
        print(f"{BACKEND_EXE}: cache hit {digest} ({cached})")
        return cached
    refuse_rebuild(BACKEND_EXE, digest)
    cargo = cargo or shutil.which("cargo")
    if not cargo:
        raise launcher_missing("cargo not found on PATH")
    target_dir = cache_root / "target-backend"
    cmd = [cargo, "build", "--profile", "backend", "-p", "backend", "--bin", Path(BACKEND_EXE).stem,
           "--manifest-path", str(src / "Cargo.toml"), "--target-dir", str(target_dir)]
    if target:
        cmd += ["--target", target]
    print(f"{BACKEND_EXE}: cache miss {digest}")
    print(">", " ".join(cmd))
    try:
        env = {**os.environ, "DUCKY_APP_VERSION": app_version} if app_version else None
        proc = run(cmd, cwd=str(src), env=env)
    except OSError as exc:
        raise launcher_missing(f"cargo could not start ({exc})") from exc
    built = target_dir / (target or "") / "backend" / BACKEND_EXE
    if getattr(proc, "returncode", 1) != 0 or not built.is_file():
        raise launcher_missing(f"cargo build -p backend failed (rc={getattr(proc, 'returncode', '?')})")
    cached.parent.mkdir(parents=True, exist_ok=True)
    tmp = cached.with_name(cached.name + ".tmp")
    shutil.copy2(built, tmp)
    os.replace(tmp, cached)
    print(f"{BACKEND_EXE}: cached {cached}")
    return cached


def build_mac_programs(src: Path, *, app_version: str, cache_root: Path | None = None, cargo: str | None = None, run=subprocess.run) -> Path:
    """The folder with this Mac's ``Ducky-Launcher`` (the window) and ``Ducky-Backend`` for ``src``,
    running cargo only on a miss. One cargo run: the window links the backend too, which is then
    compiled once for both."""
    if not (src / "Cargo.toml").is_file():
        raise launcher_missing(f"no {src / 'Cargo.toml'}")
    cache_root = cache_root or launcher_cache_root()
    digest = launcher_source_hash(src, app_version)
    cached = cache_root / "mac" / digest
    if all((cached / name).is_file() for name in MAC_PROGRAMS):
        print(f"{', '.join(MAC_PROGRAMS)}: cache hit {digest} ({cached})")
        return cached
    cargo = cargo or shutil.which("cargo")
    if not cargo:
        raise launcher_missing("cargo not found on PATH")
    target_dir = cache_root / "target-backend"
    cmd = [cargo, "build", "--profile", "backend", "-p", "ducky-launcher", "-p", "backend",
           *(arg for name in MAC_PROGRAMS for arg in ("--bin", name)),
           "--manifest-path", str(src / "Cargo.toml"), "--target-dir", str(target_dir), *MAC_BACKEND_SETTINGS]
    print(">", " ".join(cmd))
    try:
        proc = run(cmd, cwd=str(src), env={**os.environ, "DUCKY_APP_VERSION": app_version})
    except OSError as exc:
        raise launcher_missing(f"cargo could not start ({exc})") from exc
    built = target_dir / "backend"
    if getattr(proc, "returncode", 1) != 0 or not all((built / name).is_file() for name in MAC_PROGRAMS):
        raise launcher_missing(f"cargo build of {', '.join(MAC_PROGRAMS)} failed (rc={getattr(proc, 'returncode', '?')})")
    cached.mkdir(parents=True, exist_ok=True)
    for name in MAC_PROGRAMS:
        tmp = cached / f"{name}.tmp"
        shutil.copy2(built / name, tmp)
        os.replace(tmp, cached / name)
    return cached


# Ducky's picture library: the native half of ducky_app/PIL, which the app and its plugins import.
PICTURES_LIB = {"win32": "ducky_pictures.dll", "darwin": "libducky_pictures.dylib"}.get(sys.platform, "libducky_pictures.so")


def build_pictures(src: Path, *, cache_root: Path | None = None, cargo: str | None = None, run=subprocess.run) -> Path:
    """Build the picture library and name it in ``DUCKY_PICTURES_LIB``: this build draws its
    icons with it and the spec packs it. Cargo itself skips an unchanged one."""
    cargo = cargo or shutil.which("cargo")
    if not cargo:
        raise launcher_missing("cargo not found on PATH")
    cache_root = cache_root or (linux_cache_root() if sys.platform.startswith("linux") else launcher_cache_root())
    # Its own target folder: the launcher's cargo may be running beside this one.
    target_dir = cache_root / "target-pictures"
    cmd = [cargo, "build", "--profile", "backend", "-p", "pictures",
           "--manifest-path", str(src / "Cargo.toml"), "--target-dir", str(target_dir)]
    print(">", " ".join(cmd))
    try:
        proc = run(cmd, cwd=str(src))
    except OSError as exc:
        raise launcher_missing(f"cargo could not start ({exc})") from exc
    built = target_dir / "backend" / PICTURES_LIB
    if getattr(proc, "returncode", 1) != 0 or not built.is_file():
        raise launcher_missing(f"cargo build -p pictures failed (rc={getattr(proc, 'returncode', '?')})")
    os.environ["DUCKY_PICTURES_LIB"] = str(built)
    return built


def write_rust_notices(app_dir: Path) -> None:
    """``THIRD_PARTY_RUST.txt`` beside the programs (``build/rust_notices.py``): every Rust
    crate's licence text goes with every copy of the app. Cargo can't list them: the build stops."""
    here = str(Path(__file__).resolve().parent)
    if here not in sys.path:
        sys.path.insert(0, here)
    import rust_notices

    rust_notices.write(app_dir)


def place_program(program: Path | None, app_dir: Path) -> Path:
    """Copy a built program into ``app_dir`` (beside ``UEFN-Ducky``), executable."""
    if program is None or not program.is_file():
        raise launcher_missing(f"{program or BACKEND_EXE} missing")
    dest = app_dir / program.name
    shutil.copy2(program, dest)
    dest.chmod(0o755)
    print(f"Placed {dest}")
    return dest


# --- Linux (ubuntu-22.04 builders: glibc 2.35 is the oldest distro the build runs on) ---
# dist/uefn-ducky/: uefn-ducky (app), uefn-ducky-bridge (IDE MCP stdio), Ducky-Launcher
# (native window, S02) and _internal/. build/linux/appimage/build_appimage.py packs it;
# the .deb/.rpm/Flatpak recipes take the same folder.
LINUX_APP = "uefn-ducky"
LINUX_LAUNCHER = "Ducky-Launcher"
LINUX_TARGETS = {
    "x86_64": "x86_64-unknown-linux-gnu",
    "amd64": "x86_64-unknown-linux-gnu",
    "aarch64": "aarch64-unknown-linux-gnu",
    "arm64": "aarch64-unknown-linux-gnu",
}
# PyGObject (the window's GTK backend) has no wheels: pip builds it against these headers, and
# the GI typelibs the spec bundles come from the gir1.2 packages (WebKitGTK itself stays the host's).
LINUX_BUILD_APT = ("libgirepository1.0-dev", "libcairo2-dev", "pkg-config", "gir1.2-gtk-3.0", "gir1.2-webkit2-4.1", "libxss1")
LINUX_BUILD_PKGCONFIG = ("gobject-introspection-1.0", "cairo")


def linux_names(*, dev_build: bool) -> tuple[str, str]:
    """(app, bridge) file names; launcher.is_bridge_exe() matches the ``-bridge`` stem."""
    app = f"{LINUX_APP}-dev" if dev_build else LINUX_APP
    return app, f"{app}-bridge"


def linux_launcher_target(machine: str | None = None) -> str:
    """Rust target for this CPU. PyInstaller cannot cross-freeze: arm64 builds on an arm64 runner."""
    import platform

    raw = (machine or platform.machine()).lower()
    if raw not in LINUX_TARGETS:
        raise SystemExit(f"ERROR: no Linux build for CPU {raw!r} (x86_64 and aarch64 only)")
    return LINUX_TARGETS[raw]


def linux_cache_root() -> Path:
    base = os.environ.get("XDG_CACHE_HOME") or str(Path.home() / ".cache")
    return Path(base) / "UEFN-Ducky" / "build_cache" / "launcher"


def build_linux_launcher(
    src: Path,
    *,
    app_version: str,
    target: str,
    cache_root: Path | None = None,
    run=subprocess.run,
) -> Path:
    """The cached Linux ``Ducky-Launcher`` for ``src`` + version, running
    ``native_launcher/linux-build.sh <target>`` only on a miss. No launcher stops the build."""
    script = src / "linux-build.sh"
    if not script.is_file():
        raise launcher_missing(f"no {script}")
    cache_root = cache_root or linux_cache_root()
    digest = launcher_source_hash(src, app_version)
    cached = cache_root / f"linux-{target}" / digest / LINUX_LAUNCHER
    if cached.is_file():
        print(f"{LINUX_LAUNCHER}: cache hit {digest} ({cached})")
        return cached
    refuse_rebuild(LINUX_LAUNCHER, digest)
    target_dir = cache_root / "target-linux"
    env = {**os.environ, "DUCKY_APP_VERSION": app_version, "CARGO_TARGET_DIR": str(target_dir)}
    cmd = ["bash", str(script), target]
    print(f"{LINUX_LAUNCHER}: cache miss {digest}")
    print(">", " ".join(cmd))
    try:
        proc = run(cmd, cwd=str(src), env=env)
    except OSError as exc:
        raise launcher_missing(f"linux-build.sh could not start ({exc})") from exc
    built = target_dir / target / "release" / LINUX_LAUNCHER
    if getattr(proc, "returncode", 1) != 0 or not built.is_file():
        raise launcher_missing(f"linux-build.sh {target} failed (rc={getattr(proc, 'returncode', '?')})")
    cached.parent.mkdir(parents=True, exist_ok=True)
    tmp = cached.with_name(cached.name + ".tmp")
    shutil.copy2(built, tmp)
    os.replace(tmp, cached)
    print(f"{LINUX_LAUNCHER}: cached {cached}")
    return cached


def missing_linux_files(app_dir: Path, app: str, bridge: str) -> list[str]:
    """What a Linux build folder must hold to start: both entry points, the launcher,
    PortAudio for the microphone, libXss for tkinter, the picture library and the search model."""
    need = [app, bridge, LINUX_LAUNCHER, BACKEND_EXE, "_internal/libportaudio.so.2", "_internal/libXss.so.1",
            f"_internal/{PICTURES_LIB}"]
    missing = [name for name in need if not (app_dir / name).is_file()]
    # The window: PyGObject's extension and the WebKit2 typelib (pywebview's GTK backend).
    if not any((app_dir / "_internal" / "gi").glob("_gi*.so")):
        missing.append("_internal/gi/_gi*.so")
    if not (app_dir / "_internal" / "gi_typelibs" / "WebKit2-4.1.typelib").is_file():
        missing.append("_internal/gi_typelibs/WebKit2-4.1.typelib")
    return missing + [f"_internal/models/search/{n}" for n in missing_search_model_files(app_dir)]


def missing_linux_build_deps(run=subprocess.run, which=shutil.which) -> list[str]:
    """pkg-config modules PyGObject's source build needs, missing on this machine."""
    if which("pkg-config") is None:
        return ["pkg-config"]
    return [m for m in LINUX_BUILD_PKGCONFIG if run(["pkg-config", "--exists", m]).returncode != 0]


def linux_rust_only(part: str) -> int:
    """One of the two Rust programs, at the version the checkout says, into the build cache:
    ``main_linux`` on another machine finds it there by the same source hash."""
    root = Path(__file__).resolve().parent.parent
    app_version = _read_package_version(root / "ducky_app" / "frontend" / "__init__.py")
    build = build_linux_launcher if part == "launcher" else build_backend
    with timed(f"cargo ({part})"):
        build(root / "native_launcher", app_version=app_version, target=linux_launcher_target())
    return 0


def main_linux(args: argparse.Namespace) -> int:
    """Linux freeze into ``dist/uefn-ducky/``. Same version bump, panel and spec as Windows."""
    if args.rust_only:
        return linux_rust_only(args.rust_only)
    dev_build = bool(args.dev)
    app_name, bridge_name = linux_names(dev_build=dev_build)
    here = Path(__file__).resolve().parent
    root = here.parent
    req, spec = root / "requirements.txt", here / "unified.spec"
    init_py = root / "ducky_app" / "frontend" / "__init__.py"
    work = Path(tempfile.gettempdir()) / "uefn-ducky-pyi-work"
    for p in (req, spec, init_py):
        if not p.is_file():
            print(f"Missing {p}", file=sys.stderr)
            return 1
    _validate_listener_source(root / "ducky_app" / "uefn_listener")
    sys.path.insert(0, str(here))
    from fetch_search_model import ensure_model as ensure_search_model

    ensure_search_model()
    _build_react_panel(root)
    panel_stage = tempfile.TemporaryDirectory(prefix="uefn-ducky-panel-build-")
    panel_snap = Path(panel_stage.name) / "dist"
    shutil.copytree(root / "ducky_app" / "frontend" / "ui_web" / "web" / "dist", panel_snap)
    from frontend.ui_web.panel_assets import create_panel_archive, verify_bundled_panel

    panel_archive = Path(panel_stage.name) / "panel-dist.zip"
    create_panel_archive(panel_snap, panel_archive)
    os.environ["UEFN_DUCKY_PANEL_ARCHIVE"] = str(panel_archive)
    os.environ["UEFN_DUCKY_PANEL_DIST"] = str(panel_snap)

    app_version = _read_package_version(init_py) if args.no_bump else _bump_package_version(init_py)
    launcher = build_linux_launcher(
        root / "native_launcher", app_version=app_version, target=linux_launcher_target()
    )
    backend = build_backend(root / "native_launcher", app_version=app_version, target=linux_launcher_target())

    gi_req = here / "linux" / "appimage" / "requirements-gi.txt"
    pip = [sys.executable, "-m", "pip", "install", "--upgrade", "pyinstaller==6.22.3", "-r", str(req), "-r", str(gi_req)]
    stamp = pip_stamp([req, gi_req, here / "build_exes.py"])
    if pip_fresh(stamp):
        print(f"pip: same requirements installed under a day ago ({stamp.name}): skipped")
    else:
        no_headers = missing_linux_build_deps()
        if no_headers:
            print(f"ERROR: PyGObject cannot build: pkg-config is missing {', '.join(no_headers)}.\n"
                  f"  sudo apt-get install -y {' '.join(LINUX_BUILD_APT)}", file=sys.stderr)
            return 1
        print(">", " ".join(pip))
        subprocess.run(pip, check=True, cwd=str(root))
        stamp.parent.mkdir(parents=True, exist_ok=True)
        stamp.write_text(time.strftime("%Y-%m-%d %H:%M:%S"), encoding="utf-8")

    ducky_app = root / "ducky_app"
    build_pictures(root / "native_launcher")
    from frontend.tray_icon import write_ico

    ico_path = here / "app_icon.ico"
    write_ico(ico_path)  # the spec ships it under frontend/ (tray, window icon)
    os.environ["UEFN_DUCKY_BUILD_ICON"] = str(ico_path)
    os.environ["UEFN_DUCKY_EXE_BASENAME"] = app_name
    os.environ["UEFN_DUCKY_BRIDGE_BASENAME"] = bridge_name
    # The spec insists on VERSIONINFO files; PyInstaller ignores them off Windows.
    for key, stem, desc in (
        ("UEFN_DUCKY_BUILD_VERSION_FILE", app_name, APP_DESCRIPTION),
        ("UEFN_DUCKY_BRIDGE_VERSION_FILE", bridge_name, BRIDGE_DESCRIPTION),
    ):
        vf = Path(tempfile.gettempdir()) / f"{stem}_version_info.txt"
        vf.write_text(_version_info_text(app_version, stem, desc), encoding="utf-8")
        os.environ[key] = str(vf)

    dist_stage = here / "pyinstaller-dist"
    (work / "unified").mkdir(parents=True, exist_ok=True)
    cmd = [sys.executable, "-m", "PyInstaller", "--noconfirm", "--distpath", str(dist_stage),
           "--workpath", str(work), str(spec)]
    env = {**os.environ, "PYTHONPATH": os.pathsep.join(
        p for p in (str(ducky_app), str(root), os.environ.get("PYTHONPATH", "")) if p)}
    print(">", " ".join(cmd))
    subprocess.run(cmd, check=True, cwd=str(root), env=env)

    out = root / "dist" / app_name
    if out.exists():
        shutil.rmtree(out)
    shutil.copytree(dist_stage / app_name, out, symlinks=True)
    place_program(launcher, out)
    place_program(backend, out)
    write_rust_notices(out)
    shutil.rmtree(dist_stage, ignore_errors=True)

    missing = missing_linux_files(out, app_name, bridge_name)
    if missing:
        print(f"ERROR: {out} is missing {', '.join(missing)}", file=sys.stderr)
        return 1
    packaged_panel = out / "_internal" / "frontend" / "ui_web" / "web" / "dist"
    try:
        verify_bundled_panel(packaged_panel, packaged_panel.parent.parent / "panel-dist.zip")
    except (OSError, ValueError) as exc:
        print(f"ERROR: packaged panel is incomplete: {exc}", file=sys.stderr)
        return 1
    if _run_runtime_smoke(out / app_name) != 0:
        return 1
    print(f"\nDone. Fresh Linux build: v{app_version}\n  {out / app_name}\n  IDEs get: {out / bridge_name}")
    print("  AppImage: python3 build/linux/appimage/build_appimage.py")
    return 0


# --- macOS (macos-26 = arm64, macos-15-intel = x86_64: each runner freezes its own arch) ---
# dist/UEFN Ducky.app: Contents/MacOS/{UEFN-Ducky, UEFN-Ducky-Bridge, Ducky-Launcher (the window),
# Ducky-Backend}. PyInstaller 6 puts binaries in Contents/Frameworks (= sys._MEIPASS) and data in
# Contents/Resources, linked into each other, so every bundled path is checked under Frameworks.
MAC_APP = "UEFN Ducky.app"


def mac_names(*, dev_build: bool) -> tuple[str, str]:
    """(app, bridge) executable names; launcher.is_bridge_exe() matches the ``-Bridge`` stem."""
    app = "UEFN-Ducky-Dev" if dev_build else "UEFN-Ducky"
    return app, f"{app}-Bridge"


def missing_macos_files(app: Path, exe: str = "UEFN-Ducky", bridge: str = "UEFN-Ducky-Bridge") -> list[str]:
    """What the .app must hold to start: both executables, the window and its backend, Info.plist,
    PyObjC, ffmpeg, the picture library and the search model."""
    need = [*(f"Contents/MacOS/{name}" for name in (exe, bridge, *MAC_PROGRAMS)), "Contents/Info.plist",
            "Contents/Frameworks/tools/ffmpeg/ffmpeg", "Contents/Frameworks/tools/ffmpeg/ffprobe",
            f"Contents/Frameworks/{PICTURES_LIB}",
            *(f"Contents/Frameworks/models/search/{n}" for n in SEARCH_MODEL_FILES)]
    missing = [name for name in need if not (app / name).is_file()]
    # webview/platforms/cocoa.py lives in the PYZ; its compiled half is PyObjC's extension.
    if not any((app / "Contents" / "Frameworks" / "objc").glob("_objc*.so")):
        missing.append("Contents/Frameworks/objc/_objc*.so")
    return missing


def main_macos(args: argparse.Namespace, run=subprocess.run) -> int:
    """macOS freeze into ``dist/UEFN Ducky.app``. Same version bump, panel and spec as Windows."""
    app_name, bridge_name = mac_names(dev_build=bool(args.dev))
    here = Path(__file__).resolve().parent
    root = here.parent
    req, spec = root / "requirements.txt", here / "unified.spec"
    init_py = root / "ducky_app" / "frontend" / "__init__.py"
    work = Path(tempfile.gettempdir()) / "uefn-ducky-pyi-work"
    for p in (req, spec, init_py):
        if not p.is_file():
            print(f"Missing {p}", file=sys.stderr)
            return 1
    _validate_listener_source(root / "ducky_app" / "uefn_listener")
    for p in (here, here / "macos", root, root / "ducky_app"):
        if str(p) not in sys.path:
            sys.path.insert(0, str(p))
    from fetch_ffmpeg import ensure_macos_bundle
    from fetch_search_model import ensure_model as ensure_search_model

    ensure_macos_bundle()
    ensure_search_model()
    _build_react_panel(root)
    panel_stage = tempfile.TemporaryDirectory(prefix="uefn-ducky-panel-build-")
    panel_snap = Path(panel_stage.name) / "dist"
    shutil.copytree(root / "ducky_app" / "frontend" / "ui_web" / "web" / "dist", panel_snap)
    from frontend.ui_web.panel_assets import create_panel_archive, verify_bundled_panel

    panel_archive = Path(panel_stage.name) / "panel-dist.zip"
    create_panel_archive(panel_snap, panel_archive)
    os.environ["UEFN_DUCKY_PANEL_ARCHIVE"] = str(panel_archive)
    os.environ["UEFN_DUCKY_PANEL_DIST"] = str(panel_snap)

    app_version = _read_package_version(init_py) if args.no_bump else _bump_package_version(init_py)
    programs = build_mac_programs(root / "native_launcher", app_version=app_version, run=run)

    pip = [sys.executable, "-m", "pip", "install", "--upgrade", "pyinstaller==6.22.3", "-r", str(req)]
    stamp = pip_stamp([req, here / "build_exes.py"])
    if pip_fresh(stamp):
        print(f"pip: same requirements installed under a day ago ({stamp.name}): skipped")
    else:
        print(">", " ".join(pip))
        run(pip, check=True, cwd=str(root))
        stamp.parent.mkdir(parents=True, exist_ok=True)
        stamp.write_text(time.strftime("%Y-%m-%d %H:%M:%S"), encoding="utf-8")

    build_pictures(root / "native_launcher", run=run)
    from frontend.tray_icon import resolve_status_png_path, write_ico
    from make_icns import make_icns

    ico_path = here / "app_icon.ico"
    write_ico(ico_path)  # the spec ships it under frontend/ (tray, window icon)
    icns = make_icns(resolve_status_png_path("online"), work / "UEFN-Ducky.icns")
    os.environ.update(
        UEFN_DUCKY_BUILD_ICON=str(ico_path), UEFN_DUCKY_BUILD_ICNS=str(icns), UEFN_DUCKY_APP_VERSION=app_version,
        UEFN_DUCKY_EXE_BASENAME=app_name, UEFN_DUCKY_BRIDGE_BASENAME=bridge_name,
    )
    # The spec insists on VERSIONINFO files; PyInstaller ignores them off Windows.
    for key, stem, desc in (
        ("UEFN_DUCKY_BUILD_VERSION_FILE", app_name, APP_DESCRIPTION),
        ("UEFN_DUCKY_BRIDGE_VERSION_FILE", bridge_name, BRIDGE_DESCRIPTION),
    ):
        vf = Path(tempfile.gettempdir()) / f"{stem}_version_info.txt"
        vf.write_text(_version_info_text(app_version, stem, desc), encoding="utf-8")
        os.environ[key] = str(vf)

    dist_stage = here / "pyinstaller-dist"
    (work / "unified").mkdir(parents=True, exist_ok=True)
    cmd = [sys.executable, "-m", "PyInstaller", "--noconfirm", "--distpath", str(dist_stage),
           "--workpath", str(work), str(spec)]
    env = {**os.environ, "PYTHONPATH": os.pathsep.join(
        p for p in (str(root / "ducky_app"), str(root), os.environ.get("PYTHONPATH", "")) if p)}
    print(">", " ".join(cmd))
    run(cmd, check=True, cwd=str(root), env=env)

    out = root / "dist" / MAC_APP
    if out.exists():
        shutil.rmtree(out)
    out.parent.mkdir(parents=True, exist_ok=True)
    shutil.move(str(dist_stage / MAC_APP), str(out))  # a move keeps the bundle's symlinks
    shutil.rmtree(dist_stage, ignore_errors=True)
    for name in MAC_PROGRAMS:
        place_program(programs / name, out / "Contents" / "MacOS")
    write_rust_notices(out / "Contents" / "Resources")

    missing = missing_macos_files(out, app_name, bridge_name)
    if missing:
        print(f"ERROR: {out} is missing {', '.join(missing)}", file=sys.stderr)
        return 1
    run(["plutil", "-lint", str(out / "Contents" / "Info.plist")], check=True)
    packaged_panel = out / "Contents" / "Frameworks" / "frontend" / "ui_web" / "web" / "dist"
    try:
        verify_bundled_panel(packaged_panel, packaged_panel.parent.parent / "panel-dist.zip")
    except (OSError, ValueError) as exc:
        print(f"ERROR: packaged panel is incomplete: {exc}", file=sys.stderr)
        return 1
    if _run_runtime_smoke(out / "Contents" / "MacOS" / app_name) != 0:
        return 1
    print(f"\nDone. Fresh macOS build: v{app_version}\n  {out}\n  IDEs get: {out / 'Contents' / 'MacOS' / bridge_name}")
    return 0


def main() -> int:
    args = _parse_args()
    if sys.platform.startswith("linux"):
        return main_linux(args)
    if sys.platform == "darwin":
        return main_macos(args)
    dev_build = bool(args.dev)
    exe_stem = "UEFN-Ducky-Dev" if dev_build else "UEFN-Ducky"
    here = Path(__file__).resolve().parent
    root = here.parent
    req = root / "requirements.txt"
    spec = here / "unified.spec"
    # TEMP — AppData/UEFN-Ducky/pyinstaller-work gets deleted mid-Analysis (Defender).
    # Kept between builds: PyInstaller reuses its cached bytecode and DLL scans there
    # (a clean work dir re-scans every binary). The retry below still starts it clean.
    work = Path(tempfile.gettempdir()) / "uefn-ducky-pyi-work"
    legacy_work = here / "unified-work"
    for stale in (legacy_work,):
        if stale.is_dir():
            try:
                shutil.rmtree(stale)
                print(f"Cleaned PyInstaller work dir: {stale}")
            except OSError as exc:
                print(f"Note: could not clean {stale} ({exc})", file=sys.stderr)

    for p in (req, spec):
        if not p.is_file():
            print(f"Missing {p}", file=sys.stderr)
            return 1

    exe_product = root / "dist" / "UEFN-Ducky-<version>.exe"
    print(f"Full build: PyInstaller will write → {exe_product}\n")

    init_py = root / "ducky_app" / "frontend" / "__init__.py"
    if not init_py.is_file():
        print(f"Missing {init_py}", file=sys.stderr)
        return 1

    stale = missing_hidden_imports(spec.read_text(encoding="utf-8"), root / "ducky_app")
    if stale:
        print(f"ERROR: {spec.name} names modules that do not exist: {', '.join(stale)}", file=sys.stderr)
        return 1

    _validate_listener_source(root / "ducky_app" / "uefn_listener")  # spec bundles plaintext uefn_listener/ → bundle/uefn_listener

    # Pinned ffmpeg for tools/ffmpeg (SHA-256 verified; fails the build on mismatch).
    sys.path.insert(0, str(here))
    from fetch_ffmpeg import ensure_bundle as ensure_ffmpeg_bundle

    ensure_ffmpeg_bundle()
    # Pinned search model for models/search (SHA-256 verified; fails the build on mismatch).
    from fetch_search_model import ensure_model as ensure_search_model

    ensure_search_model()

    with timed("npm run build (panel)"):
        _build_react_panel(root)
    # Freeze the panel before PyInstaller. npm rebuilds during Analysis replace
    # hashed assets, and PyInstaller then skips the missing files.
    panel_live = root / "ducky_app" / "frontend" / "ui_web" / "web" / "dist"
    panel_stage = tempfile.TemporaryDirectory(prefix="uefn-ducky-panel-build-")
    panel_snap = Path(panel_stage.name) / "dist"
    shutil.copytree(panel_live, panel_snap)
    from frontend.ui_web.panel_assets import create_panel_archive

    panel_archive = Path(panel_stage.name) / "panel-dist.zip"
    create_panel_archive(panel_snap, panel_archive)
    os.environ["UEFN_DUCKY_PANEL_ARCHIVE"] = str(panel_archive)
    os.environ["UEFN_DUCKY_PANEL_DIST"] = str(panel_snap)
    print(f"Froze panel dist -> {panel_snap}")

    # Single output: dist/UEFN-Ducky.exe (version is inside the binary, not the filename).
    if args.no_bump:
        app_version = _read_package_version(init_py)
        print(f"Using package version (no bump) -> {app_version} ({init_py})")
    else:
        app_version = _bump_package_version(init_py)

    # Required Rust launcher (stops the build when Rust is missing): cargo runs only when
    # native_launcher/ or the app version changed. After the bump, so --version matches.
    # Both are fat-LTO builds that every release's version bump misses; they run on their own
    # thread beside pip and PyInstaller (mostly one core) instead of before them.
    # Ducky-Backend.exe is the forwarder (place_launcher): no separate backend build here.
    def _rust() -> Path:
        with timed("cargo (launcher + forwarder)"):
            return build_launcher(root / "native_launcher", app_version=app_version)

    rust_pool = ThreadPoolExecutor(max_workers=1)
    rust = rust_pool.submit(_rust)

    # --upgrade: a ">=" floor already met by an old, vulnerable copy would otherwise ship.
    # PyInstaller is exact so every build freezes with the tested version.
    pip = [sys.executable, "-m", "pip", "install", "--upgrade", "pyinstaller==6.22.3", "-r", str(req)]
    stamp = pip_stamp([req, here / "build_exes.py"])
    if pip_fresh(stamp):
        print(f"pip: same requirements installed under a day ago ({stamp.name}): skipped")
    else:
        print(">", " ".join(pip))
        with timed("pip (requirements)"):
            subprocess.run(pip, check=True, cwd=str(root))
        stamp.parent.mkdir(parents=True, exist_ok=True)
        stamp.write_text(time.strftime("%Y-%m-%d %H:%M:%S"), encoding="utf-8")
    from runtime_versions import validate as validate_runtime_versions

    print(f"Verified MCP runtime: {validate_runtime_versions(req)}")

    # Branded .ico for the frozen EXE + Windows taskbar
    ducky_app = root / "ducky_app"
    for p in (root, ducky_app):
        s = str(p)
        if s not in sys.path:
            sys.path.insert(0, s)
    with timed("cargo (picture library)"):
        build_pictures(root / "native_launcher")
    ico_path = here / "app_icon.ico"
    try:
        from frontend.tray_icon import write_ico

        write_ico(ico_path)
        print(f"Wrote {ico_path}")
    except Exception as exc:
        print(f"ERROR: could not write app_icon.ico ({exc})", file=sys.stderr)
        return 1

    # PyInstaller icon embedding can fail silently when the path contains spaces — stage a copy.
    stage_ico = Path(tempfile.gettempdir()) / "uefn_ducky_pyinstaller.ico"
    shutil.copy2(ico_path, stage_ico)
    os.environ["UEFN_DUCKY_BUILD_ICON"] = str(stage_ico)
    os.environ["UEFN_DUCKY_EXE_BASENAME"] = exe_stem
    print(f"Staged PyInstaller icon -> {stage_ico}")
    print(f"PyInstaller EXE basename -> {exe_stem}")

    # Windows VERSIONINFO resource: EXEs with no company/product/version metadata
    # are a top trigger for Defender ML false positives (Wacatac.B!ml).
    version_file = Path(tempfile.gettempdir()) / "uefn_ducky_version_info.txt"
    version_file.write_text(_version_info_text(app_version, exe_stem, HOST_DESCRIPTION), encoding="utf-8")
    os.environ["UEFN_DUCKY_BUILD_VERSION_FILE"] = str(version_file)
    print(f"Staged VERSIONINFO -> {version_file}")

    # The bridge ships as its own small EXE beside the app, sharing the one-dir
    # payload. Its only purpose is a distinct FileDescription: IDE-spawned MCP
    # workers used to be indistinguishable from the app in Task Manager because
    # both were the same file.
    bridge_stem = f"{exe_stem}-Bridge"
    bridge_version_file = Path(tempfile.gettempdir()) / "uefn_ducky_bridge_version_info.txt"
    bridge_version_file.write_text(
        _version_info_text(app_version, bridge_stem, BRIDGE_DESCRIPTION), encoding="utf-8"
    )
    os.environ["UEFN_DUCKY_BRIDGE_VERSION_FILE"] = str(bridge_version_file)
    os.environ["UEFN_DUCKY_BRIDGE_BASENAME"] = bridge_stem
    print(f"Staged bridge VERSIONINFO -> {bridge_version_file}")

    # Staging under build/ (gitignored); final EXE goes to dist/ (avoids locking a running copy).
    dist_stage = here / "pyinstaller-dist"
    dist_stage.mkdir(parents=True, exist_ok=True)
    # PyInstaller writes base_library.zip under work/<specstem>/ — ensure that
    # dir exists after our rmtree (some PyInstaller versions don't recreate it).
    (work / "unified").mkdir(parents=True, exist_ok=True)
    cmd = [
        sys.executable,
        "-m",
        "PyInstaller",
        "--noconfirm",
        "--distpath",
        str(dist_stage),
        "--workpath",
        str(work),
        str(spec),
    ]
    print(">", " ".join(cmd))
    print(f"(PyInstaller --workpath: {work}, --distpath: {dist_stage})")
    env = os.environ.copy()
    # Spec collect_submodules("backend") needs ducky_app on path in the child.
    sep = os.pathsep
    env["PYTHONPATH"] = sep.join(
        p for p in (str(ducky_app), str(root), env.get("PYTHONPATH", "")) if p
    )

    def _run_pyinstaller() -> None:
        (work / "unified").mkdir(parents=True, exist_ok=True)
        subprocess.run(cmd, check=True, cwd=str(root), env=env)

    pyi_start = time.monotonic()
    try:
        _run_pyinstaller()
    except subprocess.CalledProcessError:
        # Defender can delete work/<specstem> mid-Analysis → FileNotFoundError
        # on base_library.zip. One retry after a clean work dir is enough.
        print("PyInstaller failed; recreating work dir and retrying once")
        try:
            if work.is_dir():
                shutil.rmtree(work)
        except OSError:
            pass
        _run_pyinstaller()
    print(f"[time] PyInstaller: {time.monotonic() - pyi_start:.0f}s", flush=True)

    # One-dir: PyInstaller writes a folder (EXEs + their payload), not a single file.
    staged = dist_stage / exe_stem
    out_dir = root / "dist"
    out_dir.mkdir(parents=True, exist_ok=True)
    if not (staged / f"{exe_stem}.exe").is_file():
        print(f"Missing PyInstaller output: {staged / (exe_stem + '.exe')}", file=sys.stderr)
        return 1
    bridge_stem = os.environ.get("UEFN_DUCKY_BRIDGE_BASENAME", f"{exe_stem}-Bridge")
    if not (staged / f"{bridge_stem}.exe").is_file():
        print(f"Missing bridge EXE: {staged / (bridge_stem + '.exe')}", file=sys.stderr)
        return 1

    out = out_dir / f"{exe_stem}-{app_version}"
    wrote = out
    try:
        if out.exists():
            shutil.rmtree(out)
        shutil.copytree(staged, out / HOST_DIR)
        print(f"Wrote {out / HOST_DIR}\\  ({exe_stem}.exe + {bridge_stem}.exe)")
    except OSError as exc:
        print(
            f"ERROR: could not write {out} ({exc}).\n"
            "  Close any running panel or bridge holding files in that folder.",
            file=sys.stderr,
        )
        return 1

    with timed("waiting for cargo after PyInstaller"):
        launcher_exe = rust.result()  # re-raises the build's SystemExit
    rust_pool.shutdown()
    try:
        place_launcher(launcher_exe, wrote, f"{exe_stem}.exe")
    except OSError as exc:
        print(f"ERROR: could not copy {LAUNCHER_EXE} / {BACKEND_EXE} into {wrote} ({exc})", file=sys.stderr)
        return 1
    try:
        write_rust_notices(wrote)
    except (OSError, subprocess.CalledProcessError, ValueError) as exc:
        print(f"ERROR: could not write the Rust licence notices into {wrote} ({exc})", file=sys.stderr)
        return 1

    host = wrote / HOST_DIR
    packaged_panel = host / "_internal" / "frontend" / "ui_web" / "web" / "dist"
    try:
        from frontend.ui_web.panel_assets import verify_bundled_panel

        verify_bundled_panel(packaged_panel, packaged_panel.parent.parent / "panel-dist.zip")
    except (OSError, ValueError) as exc:
        print(f"ERROR: packaged panel is incomplete: {exc}", file=sys.stderr)
        return 1
    print(f"Verified packaged panel: {packaged_panel}")

    doubled = duplicate_ffmpeg_dlls(host)
    if doubled:
        print(f"ERROR: ffmpeg DLLs shipped twice (tools/ffmpeg and _internal): {', '.join(doubled)}", file=sys.stderr)
        return 1
    missing_model = missing_search_model_files(host)
    if missing_model:
        print(f"ERROR: search model files missing from _internal/models/search: {', '.join(missing_model)}", file=sys.stderr)
        return 1

    if not (host / "_internal" / PICTURES_LIB).is_file():
        print(f"ERROR: the picture library is missing: _internal/{PICTURES_LIB}", file=sys.stderr)
        return 1

    missing_webview = missing_webview_dlls(host)
    if missing_webview:
        print(f"ERROR: WebView2 DLLs missing from _internal/webview/lib: {', '.join(missing_webview)}", file=sys.stderr)
        return 1

    smoke_exe = host / f"{exe_stem}.exe"
    with timed("runtime smoke"):
        smoke_rc = _run_runtime_smoke(smoke_exe)
    if smoke_rc != 0:
        return 1

    # Guarantee "always NEW": dist/ must contain exactly the EXE we just built. Sweep older
    # versioned builds and stale .pending files so the user can never double-click an old copy.
    stale_exes: list[Path] = []
    for pattern in _stale_artifact_patterns(dev_build=dev_build):
        stale_exes.extend(out_dir.glob(pattern))
    extra = [
        out_dir / f"{exe_stem}.exe",
        here / f"{exe_stem}.exe",
        root / "build" / "UEFN-Ducky-Windows.zip",
    ]
    if not dev_build:
        extra.append(out_dir / "UEFN-Ducky.exe")
    stale_exes.extend(p for p in extra if p.is_file())
    # One-dir build folders from earlier versions (and the one-file EXEs that
    # preceded them) must go too, or dist/ accumulates ~200 MB per build.
    stale_dirs = [
        d
        for d in out_dir.glob(f"{exe_stem}-*")
        if d.is_dir() and d != wrote and (d / f"{exe_stem}.exe").is_file()
    ]

    locked: list[Path] = []
    for stale in dict.fromkeys(stale_exes):
        if not _is_stale_artifact(stale, dev_build=dev_build, keep=wrote):
            continue
        try:
            stale.unlink()
            print(f"Removed old artifact {stale.name}")
        except OSError:
            locked.append(stale)
    for stale_dir in stale_dirs:
        try:
            shutil.rmtree(stale_dir)
            print(f"Removed old build folder {stale_dir.name}")
        except OSError:
            locked.append(stale_dir)

    if locked:
        names = ", ".join(p.name for p in locked)
        print(
            f"\nWARNING: could not delete {names} — it is almost certainly RUNNING.\n"
            f"  Close that app (tray → Exit all, or Task Manager) so you don't keep using the\n"
            f"  old frozen build, then delete it. The new build is {wrote.name}.",
            file=sys.stderr,
        )

    try:
        shutil.rmtree(dist_stage)
        print(f"Removed staging dir: {dist_stage}")
    except OSError as exc:
        print(f"Note: could not remove {dist_stage} ({exc}). Delete manually if you want it gone.", file=sys.stderr)

    remaining = sorted(
        [p.name for p in out_dir.glob("*.exe")]
        + [f"{d.name}/" for d in out_dir.iterdir() if d.is_dir()]
    )
    print()
    print(f"Done. Fresh build: v{app_version}  ({time.strftime('%Y-%m-%d %H:%M:%S')})")
    if dev_build:
        print("  Dev build: WebView inspector ON; runs Vite at http://127.0.0.1:5173 when available.")
    print(f"  {wrote}")
    print(f"  dist/ now contains: {remaining}")
    if remaining != [f"{wrote.name}/"]:
        print(
            "  ^ More than one build in dist/ — launch the one named above; the others are stale.",
            file=sys.stderr,
        )
    print()
    print(
        f"Run: {wrote / (exe_stem + '.exe')}\n"
        f"IDEs get: {wrote / (bridge_stem + '.exe')}  (same code, its own name in Task Manager)"
    )
    print(
        "Distribution: ship the WHOLE folder, or the Setup installer — this is a one-dir build,\n"
        "  so the EXE needs the files beside it. In exchange nothing is unpacked to %TEMP%\n"
        "  (no _MEI… folders to leak), startup skips the unpack, and each role is one process."
    )
    print(
        "  Bytecode is packed, not encrypted; PyInstaller 6 removed optional “encryption” "
        "(it did not provide real secrecy)."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
