# One EXE: GUI + ``bridge`` MCP stdio. Run: py build/build_exes.py
import os
import re
from pathlib import Path

from PyInstaller.utils.hooks import collect_submodules, copy_metadata

# SPECPATH is the directory containing this file (PyInstaller); a str, so never index it.
_spec_root = Path(SPECPATH).resolve()  # type: ignore[name-defined]
ROOT = _spec_root if (_spec_root / "ducky_app" / "frontend" / "launcher.py").is_file() else _spec_root.parent
DUCKY_APP = ROOT / "ducky_app"
FRONTEND = DUCKY_APP / "frontend"

# collect_submodules runs at spec parse time — before Analysis pathex. Without
# ducky_app on sys.path it can miss `backend.*`, and Store gateway plugins that
# import host helpers (cli_shared / cli_pty / proc_exec) then fail to register.
import sys

for _p in (str(ROOT), str(DUCKY_APP)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

sys.path.insert(0, str(ROOT / "build"))
from runtime_versions import validate as validate_runtime_versions

_runtime_versions = validate_runtime_versions(ROOT / "requirements.txt")

# Linux freezes on ubuntu-22.04 (glibc 2.35) into dist/uefn-ducky/ (build_exes.main_linux).
# Windows keeps every line below exactly as before; Linux-only parts sit behind LINUX.
LINUX = sys.platform.startswith("linux")
# macOS freezes on the macos-26 (arm64) and macos-15-intel (x86_64) runners into
# dist/UEFN Ducky.app (build_exes.main_macos). Mac-only parts sit behind MAC.
MAC = sys.platform == "darwin"
MAC_DIR = ROOT / "build" / "macos"
LINUX_DIR = ROOT / "build" / "linux" / "appimage"
# PortAudio for sounddevice (backend/voice/linux_speech.py): the AppImage has no package
# manager to pull it in. Bundled next to the Python libs; pyi_rth_portaudio.py points
# sounddevice's find_library("portaudio") at it.
LINUX_PORTAUDIO = "libportaudio.so.2"
LINUX_LIB_DIRS = ("/usr/lib/x86_64-linux-gnu", "/usr/lib/aarch64-linux-gnu", "/usr/lib64", "/usr/lib")
# The desktop's own audio stack: a bundled copy breaks PipeWire/Pulse ALSA plugins
# (AppImage excludelist). PortAudio loads the system ones.
LINUX_SYSTEM_AUDIO = ("libasound.so", "libjack.so", "libpulse")
# The window is pywebview's GTK backend (webview_app.py: gui="gtk"), so PyGObject ships: the gi
# package, pycairo and the GI typelibs (PyInstaller's gi hooks, versions pinned below, as
# pywebview requires them). The GTK + WebKitGTK stack itself is the host's, never bundled:
# libwebkit2gtk-4.1 is ~100 MB, runs its own helper processes from the system path, and every
# target distro ships it (the .deb/.rpm/AUR depend on it; the AppImage start check installs it).
# A bundled glib/GTK beside the host's WebKitGTK would load two glibs into one process.
LINUX_GI_VERSIONS = {"Gtk": "3.0", "Gdk": "3.0", "WebKit2": "4.1", "Soup": "3.0"}
LINUX_GI_MODULES = ("GLib", "GObject", "Gio", "Gdk", "Gtk", "WebKit2", "JavaScriptCore", "Soup")
# Shared libraries (basename prefixes) and module folders that stay the host's.
LINUX_HOST_LIBS = (
    "libglib-2.0.", "libgobject-2.0.", "libgio-2.0.", "libgmodule-2.0.", "libgthread-2.0.",
    "libgtk-3.", "libgdk-3.", "libgdk_pixbuf-2.0.", "libpixbufloader", "libwebkit2gtk-",
    "libjavascriptcoregtk-", "libsoup-", "libcairo", "libpango", "libharfbuzz", "libatk",
    "libatspi", "libepoxy", "libfontconfig", "libfreetype", "libX", "libxcb", "libxkbcommon",
    "libwayland", "libdbus-1.",
)
LINUX_WEBKIT = "libwebkit2gtk-4.1.so.0"
# Tk's X screensaver library: the frozen _tkinter links it (webview_app imports tkinter on every
# start), WebKitGTK does not, so a host with WebKitGTK may lack it (no libxss1: fatal ImportError).
LINUX_XSS = "libXss.so.1"
LINUX_HOST_DIRS = ("gio_modules", "lib/gio", "lib/gdk-pixbuf", "lib/gtk-3.0")
# PyInstaller's GTK/GIO/pixbuf runtime hooks point GTK at bundled data and modules (themes,
# input methods, TLS); with the host's GTK the host's own must stay. pyi_rth_gi (typelibs) stays.
LINUX_HOST_RTH = ("pyi_rth_gtk", "pyi_rth_gio", "pyi_rth_gdkpixbuf")

backend_hidden = collect_submodules("backend")
mcp_hidden = collect_submodules("mcp")

# Always ship coding-agent host helpers used only via Store plugins (no core import).
_PLUGIN_HOST_CODING = [
    "backend.agent.coding_agents.cli_shared",
    "backend.agent.coding_agents.cli_pty",
    "backend.agent.coding_agents.proc_exec",
    "backend.agent.coding_agents.mcp_inject",
    "backend.agent.coding_agents.settings_helpers",
]
for _mod in _PLUGIN_HOST_CODING:
    if _mod not in backend_hidden:
        backend_hidden.append(_mod)

# AI plugins import stdlib html at runtime (PyInstaller misses it).
for _mod in ("html", "html.parser", "html.entities"):
    if _mod not in backend_hidden:
        backend_hidden.append(_mod)

# Plugins use the app's cryptography: the shared-spaces provider seals and opens team
# data with AES-GCM. Core itself imports only ed25519, so without this the EXE ships
# no ciphers.aead and every team sync round dies on its first change.
for _mod in collect_submodules("cryptography.hazmat.primitives"):
    if _mod not in backend_hidden:
        backend_hidden.append(_mod)

# Keep the one-file EXE lean — block heavy optional deps PyInstaller may trace from the global env.
_HEAVY_EXCLUDES = [
    "torch",
    "torchvision",
    "torchaudio",
    "tensorflow",
    "keras",
    "transformers",
    "datasets",
    "sklearn",
    "scipy",
    "pandas",
    "matplotlib",
    "boto3",
    "botocore",
    "s3transfer",
    "pytest",
    "_pytest",
    "py",
    "imageio",
    "pyarrow",
    "fsspec",
    "numba",
    "cv2",
    "IPython",
    "notebook",
    # Not app dependencies (not in requirements.txt): PyInstaller follows optional
    # imports in third-party code into whatever the builder's Python has installed.
    # pycryptodome ~1.6 MB. numpy is a real dependency since skill and tool search
    # (backend/search); only its Fortran bridge is left out.
    "numpy.f2py",
    "Crypto",
]

_listener = ROOT / "ducky_app" / "uefn_listener"  # plaintext listener source → bundle/uefn_listener

# PyInstaller ``datas`` tuples are (src, dest_dir): the file is placed *inside* dest_dir under its
# basename. Using ``bundle/uefn_listener/listener/foo.pyc`` as dest_dir wrongly creates
# ``listener/foo.pyc/foo.pyc`` in the bundle (Deploy then sees ``foo.pyc`` as a directory).
_datas = []
_seen_listener_leaf = set()
if _listener.is_dir():
    for path in _listener.rglob("*"):
        if not path.is_file():
            continue
        rel = path.relative_to(_listener)
        # Folders named like *.py (e.g. listener/bootstrap.py/extra.pyc) become directories in the
        # frozen bundle and break Deploy / Unreal — refuse at freeze time.
        for _part in rel.parts[:-1]:
            if _part.endswith((".py", ".pyc")):
                raise RuntimeError(
                    f"unified.spec: invalid listener path (directory named like a module): {_listener / rel}"
                )
        if "__pycache__" in path.parts or path.suffix.lower() == ".pyc":
            continue
        _leaf = "bundle/uefn_listener/" + rel.as_posix()
        if _leaf in _seen_listener_leaf:
            raise RuntimeError(f"unified.spec: duplicate bundle/uefn_listener output: {_leaf}")
        _seen_listener_leaf.add(_leaf)
        _parent = rel.parent.as_posix()
        _dest_dir = "bundle/uefn_listener" if _parent == "." else f"bundle/uefn_listener/{_parent}"
        _datas.append((str(path), _dest_dir))
# ffmpeg (LGPL, pinned) ships under tools/ffmpeg; build/fetch_ffmpeg.py populates the folder.
_ffmpeg_bundle = ROOT / "build" / "ffmpeg-bundle"
# ponytail: Linux uses the distro's ffmpeg (fetch_ffmpeg.py pins Windows and macOS only).
# macOS: static ffmpeg/ffprobe per arch; the .app keeps them in Contents/Resources/tools/ffmpeg.
if not LINUX and not (_ffmpeg_bundle / ("ffmpeg" if MAC else "ffmpeg.exe")).is_file():
    raise RuntimeError("unified.spec: ffmpeg bundle missing - run build/fetch_ffmpeg.py")
for path in [] if LINUX else sorted(_ffmpeg_bundle.iterdir()):
    if path.is_file() and path.name != ".installed":
        _datas.append((str(path), "tools/ffmpeg"))
# Skill and tool search model (MIT, pinned); build/fetch_search_model.py populates the folder.
_search_model = ROOT / "build" / "search-model"
_SEARCH_MODEL_FILES = ("embeddings.f16.npy", "tokenizer.json", "config.json", "manifest.json", "MODEL_CARD.md")
if not all((_search_model / name).is_file() for name in _SEARCH_MODEL_FILES):
    raise RuntimeError("unified.spec: search model missing - run build/fetch_search_model.py")
for name in _SEARCH_MODEL_FILES:
    _datas.append((str(_search_model / name), "models/search"))
# One boot file — island stub, Documents Python, and Engine Toolset hook.
_init = FRONTEND / "init_unreal.py"
if _init.is_file():
    _datas.append((str(_init), "frontend"))
_skill = FRONTEND / "uefn_skill.md"
if _skill.is_file():
    _datas.append((str(_skill), "frontend"))
_skill_packs = FRONTEND / "skill_packs"
if _skill_packs.is_dir():
    for path in _skill_packs.rglob("*"):
        if not path.is_file():
            continue
        rel = path.relative_to(_skill_packs)
        parent = rel.parent.as_posix()
        dest = (
            "frontend/skill_packs"
            if parent == "."
            else f"frontend/skill_packs/{parent.replace(chr(92), '/')}"
        )
        _datas.append((str(path), dest))
_mcp_plugins = FRONTEND / "mcp_plugins"
if _mcp_plugins.is_dir():
    for path in _mcp_plugins.rglob("*"):
        if not path.is_file():
            continue
        rel = path.relative_to(_mcp_plugins)
        parent = rel.parent.as_posix()
        dest = (
            "frontend/mcp_plugins"
            if parent == "."
            else f"frontend/mcp_plugins/{parent.replace(chr(92), '/')}"
        )
        _datas.append((str(path), dest))
_bridge_host_js = DUCKY_APP / "backend" / "agent" / "coding_agents" / "mcp_bridge_host.mjs"
if _bridge_host_js.is_file():
    _datas.append((str(_bridge_host_js), "backend/agent/coding_agents"))
# The Store's signing public key: written by the release from the Store just before this
# freeze (release/publish_app.py, release/build_all.ps1); absent in dev builds.
_store_signing_key = DUCKY_APP / "backend" / "uefn_plugins" / "store_signing_key.json"
if _store_signing_key.is_file():
    _datas.append((str(_store_signing_key), "backend/uefn_plugins"))
# ADR 0003: the store's SQL migrations ship as data (importlib cannot find .sql in the PYZ).
_migrations = DUCKY_APP / "backend" / "store" / "migrations"
if _migrations.is_dir():
    _sql = sorted(_migrations.glob("*.sql"))
    if not _sql:
        raise RuntimeError("unified.spec: backend/store/migrations has no .sql files")
    for path in _sql:
        _datas.append((str(path), "backend/store/migrations"))
# Desktop plugins are Store-only — never pack frontend/uefn_plugins or
# plugins/uefn-plugin-* into the EXE. Users install via Settings → Store.
_bundled_duckies = FRONTEND / "bundled_duckies.json"
if _bundled_duckies.is_file():
    _datas.append((str(_bundled_duckies), "frontend"))
_appearance_builtin_profiles = FRONTEND / "appearance_builtin_profiles.json"
if _appearance_builtin_profiles.is_file():
    _datas.append((str(_appearance_builtin_profiles), "frontend"))
_bundled_agent_profiles = FRONTEND / "bundled_agent_profiles.json"
if _bundled_agent_profiles.is_file():
    _datas.append((str(_bundled_agent_profiles), "frontend"))
# Account, bank and password pages agents never touch: ui_web/browser_overlay.py reads it.
_datas.append((str(FRONTEND / "ui_web" / "browser_never_hosts.json"), "frontend/ui_web"))
# Epic's verse-lsp, when the builder extracted it (scripts/extract_vscode_ext.py): the
# launcher names this folder to Ducky-Backend (DUCKY_VERSE_LSP_BIN). Without it the app
# takes the copy from the person's UEFN install, as before.
_verse_lsp_bin = FRONTEND / "ui_web" / "verse_editor" / "lsp" / "bin" / "win64"
if not LINUX and not MAC and _verse_lsp_bin.is_dir():
    for path in sorted(_verse_lsp_bin.iterdir()):
        if path.is_file():
            _datas.append((str(path), "frontend/ui_web/verse_editor/lsp/bin/win64"))
_panel_archive = os.environ.get("UEFN_DUCKY_PANEL_ARCHIVE", "").strip()
if not _panel_archive or not Path(_panel_archive).is_file():
    raise RuntimeError("unified.spec: panel recovery archive missing; run build_exes.py")
_datas.append((_panel_archive, "frontend/ui_web"))
# The UI port's route lists: the Python window forwards the same methods (ui_web/rust_forward.py).
_server_src = ROOT / "native_launcher" / "crates" / "server" / "src"
for _name in ("rust_methods.txt", "lib.rs"):
    _datas.append((str(_server_src / _name), "frontend/ui_web/rust_routes"))

# Snapshot from build_exes. A later npm rebuild rewrites hashed filenames in the
# live dist; packaging that moving tree ships index.html without its JS.
_panel_snap = os.environ.get("UEFN_DUCKY_PANEL_DIST", "").strip()
_web_dist = Path(_panel_snap) if _panel_snap else FRONTEND / "ui_web" / "web" / "dist"
if (_web_dist / "index.html").is_file():
    _index_text = (_web_dist / "index.html").read_text(encoding="utf-8")
    for _m in re.finditer(r"""(?:src|href)=["'](\./[^"']+)["']""", _index_text):
        _rel = _m.group(1).removeprefix("./")
        _asset = _web_dist / _rel
        if not _asset.is_file():
            raise RuntimeError(
                f"unified.spec: panel index.html references {_rel} but file is missing at {_asset}. "
                "Run: cd ducky_app/frontend/ui_web/web && npm run build"
            )
    for path in _web_dist.rglob("*"):
        if not path.is_file():
            continue
        rel = path.relative_to(_web_dist)
        parent = rel.parent.as_posix()
        dest = (
            "frontend/ui_web/web/dist"
            if parent == "."
            else f"frontend/ui_web/web/dist/{parent.replace(chr(92), '/')}"
        )
        _datas.append((str(path), dest))
else:
    raise RuntimeError(
        "unified.spec: React UI dist missing. Run: cd ducky_app/frontend/ui_web/web && npm ci && npm run build"
    )
_app_icon = _spec_root / "app_icon.ico"
_staged_icon = os.environ.get("UEFN_DUCKY_BUILD_ICON", "").strip()
if _staged_icon and Path(_staged_icon).is_file():
    _app_icon = Path(_staged_icon)
if not _app_icon.is_file():
    raise RuntimeError(
        f"unified.spec: app icon missing ({_app_icon}). build_exes.py must write build/app_icon.ico first."
    )
_build_ico = _spec_root / "app_icon.ico"
if _build_ico.is_file():
    _datas.append((str(_build_ico), "frontend"))

for _src, _dest in list(_datas):
    _p = Path(_src)
    if not _p.is_file():
        raise RuntimeError(f"unified.spec: DATA source is not a file: {_src}")

# Distribution metadata uses directory sources supported by PyInstaller. Keep
# it separate from the file-only application payload validation above.
_runtime_datas = []
for _distribution in _runtime_versions:
    _runtime_datas.extend(copy_metadata(_distribution))

_tz_datas, _tz_bins, _tz_hidden = [], [], []
try:
    from PyInstaller.utils.hooks import collect_all

    _tz_datas, _tz_bins, _tz_hidden = collect_all("tzdata")
except Exception:
    pass

_pty_datas, _pty_bins, _pty_hidden = [], [], []
try:
    from PyInstaller.utils.hooks import collect_all

    # The pip distribution is "pywinpty" but the importable package is "winpty".
    # collect_all("pywinpty") silently collects NOTHING, which drops conpty.dll /
    # OpenConsole.exe / winpty.dll / winpty-agent.exe from the frozen exe — shells
    # then die instantly with STATUS_CONTROL_C_EXIT (shown as exit 130).
    if not LINUX and not MAC:
        _pty_datas, _pty_bins, _pty_hidden = collect_all("winpty")
        # Its metadata names the distribution too, which no import finds (a build ERROR line).
        _pty_hidden = [name for name in _pty_hidden if name != "pywinpty"]
except Exception:
    pass
if not LINUX and not MAC and not _pty_bins and not _pty_datas:
    raise RuntimeError(
        "unified.spec: collect_all('winpty') found no binaries — terminal shells "
        "would break in the frozen exe. Is pywinpty installed in the build env?"
    )

_v8_datas, _v8_bins, _v8_hidden = [], [], []
try:
    from PyInstaller.utils.hooks import collect_all

    # Custom code workflow nodes run in V8. The pip distribution is "mini-racer",
    # the package "py_mini_racer"; it loads mini_racer.dll and icudtl.dat from its
    # own folder, so both must be frozen next to it.
    _v8_datas, _v8_bins, _v8_hidden = collect_all("py_mini_racer")
except Exception:
    pass
if not any("mini_racer" in str(entry[0]).lower() for entry in _v8_bins + _v8_datas):
    raise RuntimeError(
        "unified.spec: collect_all('py_mini_racer') found no mini_racer.dll: Custom "
        "code nodes would fail in the frozen exe. Is mini-racer installed in the build env?"
    )

# Ducky's picture library: ducky_app/PIL (the name plugins import) and its native half, which
# build_exes.build_pictures compiled.
_pictures_lib = Path(os.environ.get("DUCKY_PICTURES_LIB", "").strip() or ".")
if not _pictures_lib.is_file():
    raise RuntimeError("unified.spec: DUCKY_PICTURES_LIB missing - run via build_exes.py")
_pictures_bins = [(str(_pictures_lib), ".")]
_pictures_hidden = [f"PIL.{p.stem}" for p in sorted((DUCKY_APP / "PIL").glob("*.py")) if p.stem != "__init__"]

# Linux only: the terminal's pty, keyring + D-Bus (secrets), X11, the microphone.
_linux_bins, _linux_hidden, _linux_rth = [], [], []
if LINUX:
    import importlib.util

    _pa = next((Path(d) / LINUX_PORTAUDIO for d in LINUX_LIB_DIRS if (Path(d) / LINUX_PORTAUDIO).is_file()), None)
    if _pa is None:
        raise RuntimeError(
            f"unified.spec: {LINUX_PORTAUDIO} not found in {LINUX_LIB_DIRS}: the microphone would "
            "not work in the AppImage. Install libportaudio2 on the build machine."
        )
    _linux_bins.append((str(_pa), "."))
    _xss = next((Path(d) / LINUX_XSS for d in LINUX_LIB_DIRS if (Path(d) / LINUX_XSS).is_file()), None)
    if _xss is None:
        raise RuntimeError(f"unified.spec: {LINUX_XSS} not found in {LINUX_LIB_DIRS}: apt install libxss1")
    _linux_bins.append((str(_xss), "."))
    _linux_hidden = ["ptyprocess", "sounddevice", "_sounddevice", "jeepney", "keyring"]
    # sounddevice's wheel data package (PortAudio builds for Windows/macOS) when present.
    if importlib.util.find_spec("_sounddevice_data") is not None:
        _linux_hidden.append("_sounddevice_data")
    for _pkg in ("keyring.backends", "jeepney", "Xlib", "ptyprocess"):
        _linux_hidden += collect_submodules(_pkg)
    _linux_rth = [str(LINUX_DIR / "pyi_rth_portaudio.py")]
    if importlib.util.find_spec("gi") is None:
        raise RuntimeError(
            "unified.spec: PyGObject (gi) is not installed: the Linux window would not open. "
            "build_exes.py installs build/linux/appimage/requirements-gi.txt."
        )
    _linux_hidden += ["gi", "cairo"] + [f"gi.repository.{m}" for m in LINUX_GI_MODULES]
    _linux_hidden.append("frontend.native_host.gtk_panes")  # browser_overlay's browser panes

# macOS only: pywebview's Cocoa backend (WKWebView through PyObjC), the pty, Keychain, the mic.
_mac_hidden = []
if MAC:
    import importlib.util

    if importlib.util.find_spec("objc") is None or importlib.util.find_spec("WebKit") is None:
        raise RuntimeError("unified.spec: PyObjC (objc, WebKit) is not installed: the macOS window would not open.")
    _mac_hidden = [
        "webview.platforms.cocoa", "objc", "Foundation", "AppKit", "WebKit", "Quartz", "Security",
        "UniformTypeIdentifiers", "PyObjCTools", "PyObjCTools.AppHelper",
        "ptyprocess", "sounddevice", "_sounddevice", "keyring",
        # browser_overlay's browser panes: 1.2.530 started without it and died at import.
        "frontend.native_host.cocoa_panes",
    ]
    if importlib.util.find_spec("_sounddevice_data") is not None:
        _mac_hidden.append("_sounddevice_data")
    for _pkg in ("keyring.backends", "ptyprocess"):
        _mac_hidden += collect_submodules(_pkg)

a = Analysis(
    [str(FRONTEND / "launcher.py")],
    pathex=[str(ROOT), str(DUCKY_APP)],
    binaries=_tz_bins + _pty_bins + _v8_bins + _pictures_bins + _linux_bins,
    datas=_datas + _runtime_datas + _tz_datas + _pty_datas + _v8_datas,
    hiddenimports=list(backend_hidden)
    + list(mcp_hidden)
    + list(_tz_hidden)
    + list(_pty_hidden)
    + list(_v8_hidden)
    # Compiled plugin builds are disassembled before they ship (uefn_plugins/cpu_check.py).
    + collect_submodules("iced_x86")
    + list(_PLUGIN_HOST_CODING)
    # HTTPS verified by Windows (frontend/ssl_boot.py); runtime smoke fails without it.
    + collect_submodules("truststore")
    + _linux_hidden
    + _mac_hidden
    + _pictures_hidden
    + [
        "frontend",
        "frontend.launcher",
        "frontend.ide_apply",
        "frontend.ui_web",
        "frontend.ui_web.panel_api",
        "frontend.appearance_builtin_profiles",
        "frontend.ui_web.agent_modes",
        "frontend.ui_web.webview_app",
        "frontend.ui_web.win_frameless",
        "frontend.ui_web.recent_projects",
        "frontend.ui_web.context_tokens",
        "frontend.ui_web.project_deploy",
        "frontend.ui_web.shutdown",
        "frontend.ui_web.terminal",
        "frontend.ui_web.terminal.manager",
        "frontend.ui_web.terminal.session",
        "frontend.ui_web.terminal.bridge",
        "winpty",
        "pywinpty",
        "frontend.chat_store",
        "frontend.tray_icon",
        "frontend.frozen_process",
        "webview",
        "webview.platforms.edgechromium",
        "anthropic",
        "openai",
        "google.genai",
        "PIL",
        # Workflow document nodes (backend/automations/pdfops.py).
        "pypdf",
        "toon_format",
        # Skill and tool search: imported lazily, so name them for the analysis.
        "numpy",
        "tokenizers",
        "backend.search.embedder",
        "backend.search.query",
        "backend.search.indexer",
        # ADR 0003: ducky.db. Nothing else imports sqlite3, so the analysis
        # would otherwise leave _sqlite3.pyd + sqlite3.dll out of the EXE.
        "sqlite3",
        "sqlite3.dbapi2",
        "backend.store",
        "backend.store.db",
        # 1.2.133: a SyntaxError in prompt.py dropped this from the PYZ and the
        # panel died on boot with ModuleNotFoundError. Keep it explicit.
        "backend.agent.prompt",
        "backend.agent.runner",
        "backend.agent.hard_rules",
    ],
    # WebKit2 / JavaScriptCore: PyInstaller has no hooks for them (their typelibs).
    hookspath=[str(LINUX_DIR / "pyi_hooks")] if LINUX else [],
    hooksconfig={"gi": {"module-versions": LINUX_GI_VERSIONS, "icons": [], "themes": [], "languages": []}}
    if LINUX
    else {},
    runtime_hooks=_linux_rth,
    excludes=_HEAVY_EXCLUDES,
    noarchive=False,
)

# ffmpeg.exe and ffprobe.exe load their DLLs from their own folder, tools/ffmpeg.
# PyInstaller's dependency scan of those EXEs also put the same DLLs at the top of
# _internal: a second byte-identical copy (~130 MB, ~40 MB of the download) that
# nothing loads. build_exes.py fails the build if one comes back.
_ffmpeg_dlls = set() if LINUX else {p.name.lower() for p in _ffmpeg_bundle.iterdir() if p.suffix.lower() == ".dll"}


def _top_level_ffmpeg_dll(entry) -> bool:
    dest = str(entry[0]).replace("\\", "/")
    return "/" not in dest and dest.lower() in _ffmpeg_dlls


a.binaries = [entry for entry in a.binaries if not _top_level_ffmpeg_dll(entry)]
a.datas = [entry for entry in a.datas if not _top_level_ffmpeg_dll(entry)]
if LINUX:
    a.binaries = [e for e in a.binaries if not Path(str(e[0])).name.startswith(LINUX_SYSTEM_AUDIO)]
    if not any(Path(str(e[0])).name == LINUX_PORTAUDIO for e in a.binaries):
        raise RuntimeError(f"unified.spec: frozen build is missing {LINUX_PORTAUDIO} (microphone)")

    # Everything the host's WebKitGTK links is on every machine that has it, and a bundled older
    # copy (ubuntu-22.04's) shadows the host's: libsoup on ubuntu 24.04 died on 22.04's libnghttp2.
    # So the whole closure, as ldd sees it on the freeze host, stays the host's too. The same for
    # whatever the host-side GIO modules / pixbuf loaders link: the bootloader puts _internal on
    # LD_LIBRARY_PATH, so the host's GIO loaded 22.04's libgnutls (needs libunistring.so.2, which
    # fedora 41 does not have).
    import subprocess

    def _ldd(path) -> set:
        out = subprocess.run(["ldd", str(path)], capture_output=True, text=True).stdout
        return {line.split()[0] for line in out.splitlines() if "=>" in line}

    _webkit = next((Path(d) / LINUX_WEBKIT for d in LINUX_LIB_DIRS if (Path(d) / LINUX_WEBKIT).is_file()), None)
    if _webkit is None:
        raise RuntimeError(f"unified.spec: {LINUX_WEBKIT} not found in {LINUX_LIB_DIRS}: apt install gir1.2-webkit2-4.1")
    _webkit_libs = _ldd(_webkit)
    # Whatever Tk links beyond WebKitGTK's closure is not on every WebKitGTK host: it ships.
    _tk_keep = {LINUX_XSS}
    for _e in a.binaries:
        if Path(str(_e[0])).name.startswith(("_tkinter", "libtk", "libtcl")):
            _tk_keep |= _ldd(_e[1]) - _webkit_libs

    def _host_side(entry) -> bool:
        dest = str(entry[0]).replace("\\", "/")
        if dest in _tk_keep:
            return False
        # Top level only: system libraries land there; wheels keep their own (numpy.libs/...).
        top = "/" not in dest and (dest.startswith(LINUX_HOST_LIBS) or dest in _webkit_libs)
        return top or dest.startswith(LINUX_HOST_DIRS)

    for _e in [e for e in a.binaries if _host_side(e)]:
        _webkit_libs |= _ldd(_e[1])  # ldd is transitive: one pass covers the closure
    _webkit_libs.discard(LINUX_PORTAUDIO)
    _webkit_libs -= _tk_keep
    a.binaries = [e for e in a.binaries if not _host_side(e)]
    if not any(str(e[0]) == LINUX_XSS for e in a.binaries):
        raise RuntimeError(f"unified.spec: frozen build is missing {LINUX_XSS} (tkinter)")
    a.datas = [e for e in a.datas if not str(e[0]).startswith(LINUX_HOST_DIRS)]
    a.scripts = [e for e in a.scripts if e[0] not in LINUX_HOST_RTH]

# Fail the freeze if Store plugin host modules were tree-shaken out (empty LLMs).
# TOC entries are (name, path, typecode).
_pure_names = set()
for _m in a.pure:
    if isinstance(_m, tuple) and _m:
        _pure_names.add(str(_m[0]))
    else:
        _pure_names.add(str(_m))
_missing_host = [m for m in _PLUGIN_HOST_CODING if m not in _pure_names]
if _missing_host:
    raise RuntimeError(
        "unified.spec: frozen build missing Store plugin host modules: "
        + ", ".join(_missing_host)
        + ". Gateways would show as Installed but LLMs would stay empty."
    )

# ADR 0003: fail the freeze if the SQLite extension module did not make it in.
_binary_names = {str(_b[0]) for _b in a.binaries if isinstance(_b, tuple) and _b}
# Linux puts extension modules under lib-dynload/: compare the file name.
if not any(_n.replace("\\", "/").rsplit("/", 1)[-1].startswith("_sqlite3") for _n in _binary_names):
    raise RuntimeError(
        "unified.spec: frozen build is missing _sqlite3 (sqlite3.dll). ducky.db cannot open. "
        "Check the sqlite3 hidden import and the Python install's DLLs folder."
    )
if "backend.store.db" not in _pure_names:
    raise RuntimeError("unified.spec: frozen build is missing backend.store.db")
# Skill and tool search: without these it silently falls back to keywords only.
if not any("tokenizers" in _n.lower() for _n in _binary_names):
    raise RuntimeError("unified.spec: frozen build is missing the tokenizers extension (skill search model)")
if not any(_n.startswith("numpy") for _n in _pure_names):
    raise RuntimeError("unified.spec: frozen build is missing numpy (skill search model)")
_REQUIRED_PURE = (
    "backend.agent.prompt",
    "backend.agent.runner",
    "backend.agent.hard_rules",
)
_missing_pure = [m for m in _REQUIRED_PURE if m not in _pure_names]
if _missing_pure:
    raise RuntimeError(
        "unified.spec: frozen build missing modules (panel would crash on boot): "
        + ", ".join(_missing_pure)
    )
# Pillow in the builder's Python would answer to the same name: ours has PIL._native.
if "PIL._native" not in _pure_names or any("_imaging" in _n for _n in _binary_names):
    raise RuntimeError("unified.spec: the frozen PIL is Pillow, not ducky_app/PIL (pip uninstall pillow)")
if "cryptography.hazmat.primitives.ciphers.aead" not in _pure_names:
    raise RuntimeError(
        "unified.spec: frozen build is missing cryptography.hazmat.primitives.ciphers.aead: "
        "team data could not be encrypted, so every team sync round would fail."
    )

pyz = PYZ(a.pure)

_exe_basename = os.environ.get("UEFN_DUCKY_EXE_BASENAME", "UEFN-Ducky").strip() or "UEFN-Ducky"

# VERSIONINFO resource (build_exes.py stages it). Metadata-less EXEs trip
# Defender ML heuristics — refuse to freeze without it.
_version_file = os.environ.get("UEFN_DUCKY_BUILD_VERSION_FILE", "").strip()
if not _version_file or not Path(_version_file).is_file():
    raise RuntimeError(
        "unified.spec: UEFN_DUCKY_BUILD_VERSION_FILE missing — run via build_exes.py "
        "so the EXE gets a Windows VERSIONINFO resource."
    )

_bridge_version_file = os.environ.get("UEFN_DUCKY_BRIDGE_VERSION_FILE", "").strip()
if not _bridge_version_file or not Path(_bridge_version_file).is_file():
    raise RuntimeError(
        "unified.spec: UEFN_DUCKY_BRIDGE_VERSION_FILE missing — run via build_exes.py "
        "so the bridge EXE gets its own VERSIONINFO resource."
    )
_bridge_basename = os.environ.get("UEFN_DUCKY_BRIDGE_BASENAME", "").strip() or f"{_exe_basename}-Bridge"

# One-dir, not one-file. One-file re-execs itself: a bootstrap stub unpacks ~130 MB
# into %TEMP%\_MEI… and runs the real program as a *child*, so every Ducky showed up
# in Task Manager as a pair, cold start paid for the unpack, and a killed process
# stranded its _MEI folder (the temp leak). COLLECT ships those files next to the EXE
# instead: one process per role, nothing written to TEMP, and a second small EXE for
# the IDE bridge costs a few hundred KB rather than another full copy.
_exe_kwargs = dict(
    debug=False,
    bootloader_ignore_signals=False,
    strip=False,
    upx=False,
    console=False,
    disable_windowed_traceback=False,
    argv_emulation=False,
    target_arch=None,
    codesign_identity=None,
    entitlements_file=None,
    icon=str(_app_icon),
)
if MAC:
    import platform

    # Each Mac runner freezes its own arch (arm64 on macos-26, x86_64 on macos-15-intel).
    # Signing happens after the freeze (release/sign_macos.py), so PyInstaller never signs.
    _exe_kwargs["target_arch"] = platform.machine()

exe = EXE(
    pyz,
    a.scripts,
    [],
    exclude_binaries=True,
    name=_exe_basename,
    version=_version_file,
    **_exe_kwargs,
)

# Same entry point; launcher.py sees the "-Bridge" stem and runs MCP stdio mode.
bridge_exe = EXE(
    pyz,
    a.scripts,
    [],
    exclude_binaries=True,
    name=_bridge_basename,
    version=_bridge_version_file,
    **_exe_kwargs,
)

coll = COLLECT(
    exe,
    bridge_exe,
    a.binaries,
    a.datas,
    strip=False,
    upx=False,
    name=_exe_basename,
)

if MAC:
    import plistlib

    # build_exes.main_macos stages both: the version it bumped and the .icns (build/macos/make_icns.py).
    _app_version = os.environ.get("UEFN_DUCKY_APP_VERSION", "").strip()
    _icns = os.environ.get("UEFN_DUCKY_BUILD_ICNS", "").strip()
    if not _app_version or not _icns or not Path(_icns).is_file():
        raise RuntimeError("unified.spec: UEFN_DUCKY_APP_VERSION / UEFN_DUCKY_BUILD_ICNS missing; run build_exes.py")
    _info_plist = plistlib.loads(
        (MAC_DIR / "Info.plist.in").read_text(encoding="utf-8").replace("@VERSION@", _app_version).encode("utf-8")
    )
    # Contents/MacOS gets both executables: the app and UEFN-Ducky-Bridge (IDE MCP stdio).
    app = BUNDLE(
        coll,
        name="UEFN Ducky.app",
        icon=_icns,
        bundle_identifier=_info_plist["CFBundleIdentifier"],
        version=_app_version,
        info_plist=_info_plist,
    )
