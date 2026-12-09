"""Extract the built Inno payload and test frozen panel recovery before upload.

This does not run Setup, register an installation, or touch user data.
Use an innoextract version supporting the Inno version used by this build.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
LAUNCHER = "Ducky-Launcher.exe"
# The window's name: the launcher runs as UEFN-Ducky.exe (its backend and the plugin host in
# host\ too, one Task Manager app); Ducky-Launcher.exe stays for older shortcuts.
WINDOW = "UEFN-Ducky.exe"
HOST = Path("host") / "UEFN-Ducky.exe"
LOADER_DLL = "WebView2Loader.dll"  # loaded at start: the launcher cannot run without it
BACKEND = "Ducky-Backend.exe"
# Run against the Ducky-Backend this installer ships: every method the panel calls is
# served, every forwarded one has a handler, and a chat answers. 1.2.534 passed its own
# tests and still answered the panel with 404s.
SHIPPED_BACKEND_TESTS = ("tests/parity/test_no_orphan_methods.py", "tests/parity/test_app_smoke.py")


def app_version(root: Path = REPO) -> str:
    init = (root / "ducky_app" / "frontend" / "__init__.py").read_text(encoding="utf-8")
    match = re.search(r'^__version__\s*=\s*["\']([^"\']+)["\']', init, re.M)
    if match is None:
        raise RuntimeError("no __version__ in ducky_app/frontend/__init__.py")
    return match.group(1)


def _signature_status(path: Path) -> str:
    sys.path.insert(0, str(REPO / "release"))
    from sign_windows import signature_info

    return str(signature_info(path).get("status") or "Unknown")


def check_launcher(app: Path, version: str, *, signed: bool,
                   run=subprocess.run, signature=_signature_status) -> None:
    """The native launcher (as UEFN-Ducky.exe and Ducky-Launcher.exe) and its dll, always
    (no build ships without them): signed when the release is, and ``--version`` prints the
    app version."""
    for name in (WINDOW, LAUNCHER):
        if not (app / name).is_file():
            raise RuntimeError(f"{name} missing from the installer payload")
    if not (app / LOADER_DLL).is_file():
        raise RuntimeError(f"{LAUNCHER} ships without {LOADER_DLL} beside it")
    for name in (WINDOW, LAUNCHER):
        exe = app / name
        if signed and (status := signature(exe)) != "Valid":
            raise RuntimeError(f"{name} is not signed (Authenticode status {status})")
        result = run([str(exe), "--version"], capture_output=True, text=True, timeout=30, check=False)
        printed = (result.stdout or "").strip()
        if result.returncode != 0 or printed != version:
            raise RuntimeError(f"{name} --version: exit={result.returncode}, printed {printed!r}, want {version!r}")
    print(f"PASS: {WINDOW} + {LAUNCHER} + {LOADER_DLL} present{', signed' if signed else ''}, --version {version}", flush=True)


def check_backend(app: Path, run=subprocess.run) -> None:
    exe = (app / BACKEND).resolve()  # pytest runs in ducky_app/
    if not exe.is_file():
        raise RuntimeError(f"{BACKEND} missing from the installer payload")
    result = run(
        [sys.executable, "-m", "pytest", "-q", "-rs", "-p", "no:cacheprovider", *SHIPPED_BACKEND_TESTS],
        cwd=REPO / "ducky_app", env={**os.environ, "DUCKY_BACKEND_EXE": str(exe)},
        capture_output=True, text=True, timeout=900, check=False,
    )
    out = (result.stdout or "") + (result.stderr or "")
    print(out, flush=True)
    # A skip means the shipped backend was never asked: as bad as a failure here.
    if result.returncode != 0 or "skipped" in out:
        raise RuntimeError(f"the shipped {BACKEND} failed its app checks (exit {result.returncode})")
    print(f"PASS: shipped {BACKEND} serves every panel method and runs a chat", flush=True)


ISS = REPO / "release" / "installer" / "UEFN-Ducky.iss"


def check_launch_targets(iss: str) -> None:
    """Start menu / desktop shortcuts and the Open with commands start the launcher.

    innoextract cannot give back the compiled script, so this reads the .iss the engine
    was built from (the release builds it from this checkout)."""
    if f'#define MyLauncherExeName "{WINDOW}"' not in iss:
        raise RuntimeError(f"installer script does not define MyLauncherExeName as {WINDOW}")
    lines = iss.splitlines()
    shortcuts = [l for l in lines if l.startswith('Name: "{auto')]
    commands = [l for l in lines if l.startswith("Root: HKA;") and "\\command" in l]
    if len(shortcuts) < 2 or len(commands) < 2:
        raise RuntimeError("installer script lost its shortcuts or Open with commands")
    for line in shortcuts:
        if 'Filename: "{app}\\{#MyLauncherExeName}"' not in line:
            raise RuntimeError(f"shortcut does not start {WINDOW}: {line}")
    for line in commands:
        if '""{app}\\{#MyLauncherExeName}""' not in line:
            raise RuntimeError(f"Open with command does not start {WINDOW}: {line}")
    print(f"PASS: shortcuts and Open with start {WINDOW}", flush=True)


def expect_signed(app: Path, signed: bool | None, signature=_signature_status) -> bool:
    """None means decide from the build: signed when the app EXE in the same install is."""
    if signed is None:
        signed = signature(app / "UEFN-Ducky.exe") == "Valid"
    return signed


def run_check(exe: Path, flag: str, output: Path, *, succeeds: bool, recovered=None):
    result = subprocess.run([str(exe), flag, str(output)], timeout=120, check=False)
    report = json.loads(output.read_text(encoding="utf-8"))
    if (result.returncode == 0) != succeeds or report["ok"] != succeeds:
        raise RuntimeError(f"{flag}: exit={result.returncode}, report={report}")
    if recovered is not None and report.get("recovered") != recovered:
        raise RuntimeError(f"{flag}: expected recovered={recovered}, report={report}")
    return report


def verify(extractor: Path, engine: Path, *, version: str = "", signed: bool | None = None) -> None:
    version = version or app_version()
    check_launch_targets(ISS.read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="ducky-installer-panel-proof-") as scratch:
        root = Path(scratch)
        subprocess.run(
            [str(extractor), "--silent", "--extract", "--output-dir", str(root), str(engine)],
            timeout=300, check=True,
        )
        exe = root / "app" / WINDOW
        panel = root / "app" / "host" / "_internal" / "frontend" / "ui_web" / "web" / "dist"
        output = root / "result.json"
        run_check(exe, "--verify-panel", output, succeeds=True)
        # The smoke is the Python app's own (the frozen plugin host), in host\.
        run_check(root / "app" / HOST, "--runtime-smoke", output, succeeds=True)
        print("PASS: extracted installer, strict asset check and frozen plugin host", flush=True)
        check_launcher(root / "app", version, signed=expect_signed(root / "app", signed))
        check_backend(root / "app")

        index = panel / "index.html"
        match = re.search(r'(?:src|href)=["\'](?:\./|/)?(assets/[^"\']+\.js)["\']',
                          index.read_text(encoding="utf-8"))
        if match is None:
            raise RuntimeError("Installer panel has no JavaScript entrypoint")
        entry = panel / match.group(1)
        lazy = next(path for path in (panel / "assets").glob("*.js") if path != entry)
        for label, damaged, corrupt in (
            ("missing entrypoint", entry, False),
            ("missing lazy chunk", lazy, False),
            ("corrupted entrypoint", entry, True),
            ("missing index", index, False),
        ):
            original = damaged.read_bytes()
            try:
                if corrupt:
                    damaged.write_bytes(b"x" * len(original))
                else:
                    damaged.unlink()
                run_check(exe, "--verify-panel", output, succeeds=False)
                print(f"PASS: {label} rejected by installer", flush=True)
            finally:
                damaged.write_bytes(original)
        run_check(exe, "--verify-panel", output, succeeds=True)
        print("PASS: restored installer payload", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--extractor", type=Path, required=True)
    parser.add_argument("--engine", type=Path, default=Path("dist/Setup-engine.exe"))
    parser.add_argument("--version", default="", help="app version the launcher must print (default: the repo's)")
    parser.add_argument("--expect-signed", action=argparse.BooleanOptionalAction, default=None,
                        help="launcher must be signed (default: when UEFN-Ducky.exe is)")
    # No launcher opt-out flag on purpose: every install must carry Ducky-Launcher.exe.
    args = parser.parse_args()
    opts = {"version": args.version or None, "signed": args.expect_signed}
    # Unset options stay out, so verify() decides them from the build.
    verify(args.extractor.resolve(), args.engine.resolve(), **{k: v for k, v in opts.items() if v is not None})


if __name__ == "__main__":
    main()
