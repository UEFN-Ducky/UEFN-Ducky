---
description: "Plugins on Windows and Linux: code that runs on both, which build each platform gets, releasing Windows + Linux x86_64 + Linux arm64, and the fixes for Linux-only failures"
metadata:
  order: 4
  label: "Plugins: Windows and Linux"
  default_enabled: false
  load_condition: "Writing or fixing a plugin that must run on Linux as well as Windows, a 'Windows only' / 'no Linux build yet' message, a Linux user's plugin bug, or releasing a plugin for more than one platform"
---

# Plugins on Windows and Linux

UEFN Ducky runs on **Windows x64**, **Linux x86_64** and **Linux arm64**. Write every
plugin so it runs on all three, then ship a build for each.

## Which build runs where

| What | Runs on |
|---|---|
| A draft (`ducky_plugin_*`, source) | Any platform: it runs from its `.py` files. |
| A compiled Store build | Only the platform it was compiled on. Windows builds a `.pyd`, Linux a `.so`; `plugin.json` names it in `python_abi` (`cp313-win_amd64`, `cpython-313-x86_64-linux-gnu`, `cpython-313-aarch64-linux-gnu`). |

- The Store keeps **one build per platform** for each version, and every app downloads
  its own. With no build for the viewer's platform, the Store card says **Windows only**
  and an installed copy says **This plugin has no Linux build yet**. That is a missing
  build, not a bug in the code.
- `ducky_plugin_publish` (Ducky Account) compiles **on this PC, for this PC's OS and
  CPU only**: Nuitka can't cross-compile. Published from Windows, the version ships
  Windows only. Tell the user which platforms a release covers before publishing.
- A plugin with its own repo ships all three in one release (below).

## Write code that runs on both

A draft that works on Windows can still fail to even load on Linux. Check every row.

| Windows habit | Do this instead |
|---|---|
| `C:\…`, `%LOCALAPPDATA%`, `os.environ["LOCALAPPDATA"]` / `APPDATA` / `USERPROFILE` (a `KeyError` on Linux) | `api.local_dir()` for this PC's files, `api.data` for records, `Path.home()` and `pathlib` joins. Ducky's own data is `%LOCALAPPDATA%/UEFN-Ducky/` on Windows and `~/.local/share/UEFN-Ducky/` on Linux. |
| `import winreg`, `ctypes.windll`, `win32api` / `win32gui`, `msvcrt` at the top of a module | The plugin fails to load on Linux (`ImportError` / `AttributeError`). Import inside `if sys.platform == "win32":` and give Linux its own branch, or a clear `{"ok": False, "error": "Windows only"}`. |
| `subprocess.CREATE_NO_WINDOW`, `STARTUPINFO`, `creationflags=` | Those names exist only on Windows: pass them only when `sys.platform == "win32"`. |
| `"blender.exe"`, `C:\Program Files\…`, `py -3`, `cmd /c`, `start`, `powershell` | `shutil.which("blender")`, `sys.executable` for Python, a list of arguments with no shell. Search Ducky's own finders first: `ducky_find_tools("blender")`. |
| `os.startfile(path)` (missing on Linux) | Links: `webbrowser.open(url)`. Files and folders: `os.startfile` on Windows, `subprocess.Popen(["xdg-open", path])` on Linux. |
| `open(path)` with no encoding; `subprocess` text with no encoding | Always `encoding="utf-8"`; for program output also `errors="replace"`. Windows and Linux default to different encodings. |
| `Assets/Icon.png` in code, `assets/icon.png` on disk | Linux file names are case-sensitive: match the exact case everywhere, `plugin.json` included. |
| Shipped shell scripts saved with CRLF | `bash` fails with `$'\r': command not found`. Save scripts with LF line endings. |
| `os.kill(pid, signal.CTRL_C_EVENT)`, `taskkill` | `proc.terminate()` / `proc.kill()`. |
| Replacing a file another process has open | Windows raises `PermissionError`, Linux allows it. Close the file before `os.replace`, and retry a few times on Windows. |
| Pictures: `from PIL import Image` | Works on every platform, and is Ducky's own library, not Pillow: open/save (PNG, JPEG, WebP, GIF, BMP, ICO, TIFF, TGA), resize, transforms, filters, `ImageDraw`, text. No palettes, CMYK or `ImageMath`; a missing feature raises an error naming it. Text needs a font file you ship or one the computer has. |
| `win32gui` windows, `PIL.ImageGrab`, `pyautogui` for the screen | Linux has X11 and Wayland, and Wayland allows no grabbing. Call Ducky's capture and window tools with `api.call_tool` (`ducky_find_tools("screenshot")`). |
| Assuming UEFN runs on this PC | On Linux UEFN runs under Proton, or on a linked Windows PC. Reach it only through `api.listener` and the UEFN tools. |

`ducky_plugin_validate` doesn't catch these: search your own backend for `windll`,
`winreg`, `win32`, `LOCALAPPDATA`, `APPDATA`, `.exe`, `startfile`, `CREATE_NO_WINDOW` and
`powershell` before you say it's done.

## Release Windows, Linux x86_64 and Linux arm64 together

This applies to a plugin with its own repo and these scripts:
- `scripts/build_zip.py` with `build_compiled_zip(release=True, target="")`. Each
  build writes `deploy/<id>-<version>[-<target>]-compiled.ducky-plugin.zip`.
- `.github/workflows/release.yml`, which calls the shared
  `UEFN-Ducky/plugin-build/.github/workflows/build-plugin.yml`. It builds all six
  targets (Windows x64/arm64, Linux x86_64/arm64, macOS arm64/x64) in the plugin's own
  GitHub Actions with its built-in token. No secrets, no PATs.

1. **Raise `version`** in `plugin.json`, then commit and push. The Store never takes the
   same number twice, including a number from a failed upload.
2. **Run it** with the "Release a desktop Store plugin" workflow, or from UEFN Ducky's
   repo with `DUCKYOS_API_KEY` set:
   ```bash
   cd <UEFN-Ducky>/ducky_app
   python -m backend.uefn_plugins.release_platforms <plugin repo> --publish --changelog "What changed"
   ```
   It runs the plugin repo's `release.yml` once on the pushed commit and watches it.
   Then it downloads the six zips and publishes one release that lists every build. A
   failed run uploads nothing and is never retried. A plugin with no GitHub remote or
   no `release.yml` builds Windows x64 only, on this PC.

## Build failures and their fixes

| Error | Fix |
|---|---|
| `build failed: https://github.com/...` | Open the run link. If the commit isn't on GitHub, push it and release again. |
| `Build failed: The build does not load…` with `ImportError: winreg` or `ctypes.windll` | A Windows-only import at module level: move it inside `if sys.platform == "win32":`. |
| `version already exists` | Raise `version` and release again. |

After a release, the Store card shows every platform and no **Windows only** badge. On
a Linux PC, `ducky_store_install` of the plugin loads it with no "no Linux build" error.
