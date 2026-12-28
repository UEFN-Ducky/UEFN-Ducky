#!/usr/bin/env python3
"""Run one live case on this PC under a GitHub walls row's own set-up.

    py -3 native_launcher/crates/backend/tests/walls_row.py <row> --case <test> [--exact]

`<row>` is a walls row: on Windows a `case` of `WALLS_MATRIX` in .github/workflows/windows-tests.yml
(`fixtures-x64`, `vm-fallback-x64`, ...), read from the workflow itself; inside Linux (WSL or a
Linux PC) a linux-tests.yml row (`vm-projects-24.04`, `vm-soak-idle-22.04`, ...) with `--target`.
It does what the row's steps do, in their order and with their variables (see `windows_steps` and
`linux_steps`), for the one case named and never the row's whole filter:

- one data root for the whole run, a throwaway folder in the layout of a fresh runner's profile
  (`--root`, default `~/ducky-rows/<row>`): LOCALAPPDATA / APPDATA / TEMP on Windows and
  XDG_DATA_HOME on Linux point into it, so VM set-up, the walls level and the case share one data
  folder and one VM, as `WALLS_LIVE_DATA="$LOCALAPPDATA"` makes them share it on GitHub;
- the runner's cores: this process and every child are held to `--cpus` (4, GitHub's hosted
  Windows and Linux runners), and libtest runs as many threads as the runner has;
- VM build, VM set-up (`guests::setup_vm_on_a_fresh_machine`, its "ready after" line), the walls
  level (`report_level`, VM rows must say vm), the case, then the row's cleanup.

One thing differs from GitHub on Windows, on purpose: the run's sandboxes lie in the root too
(DUCKY_TESTS_SANDBOX_BASE), never in %ProgramData%\\UEFN-Ducky-<SID>. That folder is empty on a
runner; here it holds the person's own sandboxes, and a live run on it cleared some of them.

`--per-case-data` keeps the old local mode (no WALLS_LIVE_DATA / DUCKY_FIXTURE_DATA: each case
in its own folder). `--keep` leaves the VM and the root for another case (`--skip-setup` then
reuses them). Before each cargo command it waits for 20 GB of free commit (`--gate-gb`, 0 = off).

What it never does that GitHub's Cleanup does: stop every Ducky-Backend process and run
`wsl --shutdown`; on this PC those are the person's own. It removes only the VM its root made
(`Ducky-Backend --remove-sandbox-vm` with the root's data folder) and refuses a root that is the
person's real app data. No Mac rows here (no Mac to run them on).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[4]


def use_repo(repo: Path) -> None:
    """The checkout whose code runs (`--repo`: an older commit for a red run); its workflows too."""
    global REPO, MANIFEST, WINDOWS_WORKFLOW, LINUX_WORKFLOW
    REPO = repo.resolve()
    MANIFEST = REPO / "native_launcher" / "Cargo.toml"
    WINDOWS_WORKFLOW = REPO / ".github" / "workflows" / "windows-tests.yml"
    LINUX_WORKFLOW = REPO / ".github" / "workflows" / "linux-tests.yml"


use_repo(REPO)
RUNNER_CPUS = 4
# GitHub's windows-2025 builds with the MSVC toolchain (dtolnay/rust-toolchain `stable` on Windows)
# and the runner's Visual Studio Build Tools: link.exe, and rc.exe from a Windows SDK for the
# vendored mxc-sdk's resources. A PC whose default is the GNU toolchain builds something else.
WINDOWS_TOOLCHAIN = "+stable-x86_64-pc-windows-msvc"
# A PC without them builds as this PC's seats do (project memory `sandbox-test-build-env`): the
# GNU toolchain with a MinGW bin (dlltool, as, windres) and RC_PATH on a windres shim.
GNU_TOOLCHAIN = "+stable-x86_64-pc-windows-gnu"
MINGW_BINS = [Path.home() / "scoop" / "apps" / "mingw" / "current" / "bin"]
# rc.exe's `/fo <out> <in>` as windres reads it (the seats' rc.cmd).
RC_SHIM = '@echo off\r\nset "OUT=%~2"\r\nset "OUT=%OUT:~3%"\r\nwindres -O coff -i "%~3" -o "%OUT%"\r\n'

# The Windows Tests step's exports, verbatim: a workflow that no longer has them is not the set-up
# this script copies, and it refuses instead of running a different one.
WINDOWS_EXPORTS = {
    ("cluster-", "vm-fallback-", "fixtures-"): 'case "$CASE" in cluster-*|vm-fallback-*|fixtures-*) export WALLS_LIVE_DATA="$LOCALAPPDATA" DUCKY_FIXTURE_DATA="$LOCALAPPDATA" ;; esac',
    ("soak-",): 'case "$CASE" in soak-*) export WALLS_LIVE_DATA="$LOCALAPPDATA" DUCKY_FIXTURE_DATA="$LOCALAPPDATA" DUCKY_SOAK_MINUTES=30 ;; esac',
}
WINDOWS_LEVEL_EXPORT = 'if [ "$CAP" = wsl ]; then export WALLS_LIVE_DATA="$LOCALAPPDATA"; fi'
LINUX_EXPORTS = [
    '[ "$VM" != true ] || export WALLS_LIVE_DATA="${XDG_DATA_HOME:-$HOME/.local/share}"',
    'case "$CASE" in vm-soak-idle-*) export DUCKY_SOAK_MINUTES=30 ;; esac',
]
# The person's own sandbox VMs on the dev PC: never emptied or removed from here.
PERSON_VMS = {"uefn-ducky-304c23ac", "uefn-ducky-3e2da973"}
VM_NAME = re.compile(r"\b(uefn-ducky-[0-9a-f]{8})\b")
SETUP_CASE = "guests::setup_vm_on_a_fresh_machine"
SETUP_READY = "guests::setup_vm_on_a_fresh_machine: ready after"
# Variables of an earlier local run or the person's shell that would change what the case sees.
LEAKS = re.compile(r"^(WALLS_LIVE_|DUCKY_FIXTURE_|DUCKY_SOAK_|DUCKY_WALLS_|DUCKY_SANDBOX_WALLS$|DUCKY_TEST_VM_CPUS$|DUCKY_IMAGES_BACKEND$|DUCKY_TESTS_|RUST_TEST_THREADS$)")


def windows_matrix(text: str) -> list[dict]:
    """`WALLS_MATRIX` of windows-tests.yml: the JSON list after `WALLS_MATRIX: >-`."""
    at = text.index("WALLS_MATRIX: >-")
    start = text.index("[", at)
    end = text.index("\n    ]", start) + len("\n    ]")
    return json.loads(text[start:end])


def windows_row(text: str, name: str) -> dict:
    rows = {r["case"]: r for r in windows_matrix(text)}
    if name not in rows:
        raise SystemExit(f"{name} is not a walls row of windows-tests.yml: {', '.join(sorted(rows))}")
    for line in [WINDOWS_LEVEL_EXPORT, *WINDOWS_EXPORTS.values()]:
        if line not in text:
            raise SystemExit(f"windows-tests.yml no longer has `{line}`: its set-up changed, so update walls_row.py first")
    return rows[name]


def windows_exports(row: dict, local: Path) -> dict:
    """What the Tests step exports for this row (WINDOWS_EXPORTS), with LOCALAPPDATA = `local`."""
    out: dict[str, str] = {}
    for prefixes, line in WINDOWS_EXPORTS.items():
        if row["case"].startswith(prefixes):
            out.update({"WALLS_LIVE_DATA": str(local), "DUCKY_FIXTURE_DATA": str(local)})
            if "DUCKY_SOAK_MINUTES=30" in line:
                out["DUCKY_SOAK_MINUTES"] = "30"
    return out


def linux_exports(row: str, xdg_data: Path) -> dict:
    out: dict[str, str] = {}
    if row.startswith("vm-"):
        out["WALLS_LIVE_DATA"] = str(xdg_data)
    if row.startswith("vm-soak-idle-"):
        out["DUCKY_SOAK_MINUTES"] = "30"
    return out


def refuse_real_data(root: Path) -> None:
    """The root must be a throwaway: never the person's own app data or home."""
    real = [os.environ.get(k) for k in ("LOCALAPPDATA", "APPDATA", "XDG_DATA_HOME")]
    real += [str(Path.home() / ".local" / "share"), str(Path.home())]
    for r in filter(None, real):
        r = Path(r).resolve()
        if root.resolve() == r or root.resolve() in (r / "UEFN-Ducky").resolve().parents or (r / "UEFN-Ducky").resolve() in root.resolve().parents or root.resolve() == (r / "UEFN-Ducky").resolve():
            raise SystemExit(f"{root} is the person's own data ({r}): give a throwaway --root")
    # Windows: the installed app's sandboxes are in %ProgramData%\UEFN-Ducky-<SID>. A folder deep
    # inside one of them (an agent's own sandbox) is a throwaway; that folder itself never is.
    program_data = Path(os.environ.get("ProgramData") or r"C:\ProgramData").resolve()
    for d in (root.resolve(), root.resolve().parent):
        if d.parent == program_data and d.name.lower().startswith("uefn-ducky-"):
            raise SystemExit(f"{root} is the installed Ducky's own sandbox folder: give a throwaway --root")


def own_sandboxes(root: Path) -> dict:
    """Windows: this run's sandboxes in its own root, for the test process and every child."""
    return {"DUCKY_TESTS_ISOLATED_APPDATA": "1", "DUCKY_TESTS_SANDBOX_BASE": str(root / "sbx")}


def hold_cpus(n: int) -> None:
    """This process and every child it starts run on `n` cores, as on the runner."""
    if sys.platform == "win32":
        import ctypes

        mask = (1 << n) - 1
        k32 = ctypes.windll.kernel32
        k32.GetCurrentProcess.restype = ctypes.c_void_p
        if not k32.SetProcessAffinityMask(ctypes.c_void_p(k32.GetCurrentProcess()), ctypes.c_size_t(mask)):
            raise SystemExit(f"could not hold this run to {n} cores")
    elif hasattr(os, "sched_setaffinity"):
        os.sched_setaffinity(0, set(range(n)))


def free_commit_gb() -> int:
    """Windows' free commit (also from WSL, through powershell.exe), else Linux's MemAvailable."""
    ps = shutil.which("powershell.exe") or shutil.which("powershell")
    if ps:
        out = subprocess.run([ps, "-NoProfile", "-Command", "[int]((Get-CimInstance Win32_OperatingSystem).FreeVirtualMemory/1MB)"], capture_output=True, text=True).stdout
        try:
            return int(out.strip())
        except ValueError:
            pass
    try:
        for line in Path("/proc/meminfo").read_text().splitlines():
            if line.startswith("MemAvailable:"):
                return int(line.split()[1]) // (1 << 20)
    except OSError:
        pass
    return 0


def gate(gb: int) -> None:
    while gb and (free := free_commit_gb()) < gb:
        print(f"{time.strftime('%H:%M:%S')} gate: {free} GB free, {gb} GB needed: waiting 60 s", flush=True)
        time.sleep(60)


def windows_build_tools() -> list[str]:
    """What this PC lacks of the runner's build tools: the MSVC toolchain, its linker, rc.exe."""
    missing = []
    chains = subprocess.run(["rustup", "toolchain", "list"], capture_output=True, text=True).stdout
    if "stable-x86_64-pc-windows-msvc" not in chains:
        missing.append("the stable-x86_64-pc-windows-msvc toolchain (rustup toolchain install stable-x86_64-pc-windows-msvc)")
    pf86 = Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)"))
    vswhere = pf86 / "Microsoft Visual Studio" / "Installer" / "vswhere.exe"
    found = ""
    if vswhere.is_file():
        found = subprocess.run([str(vswhere), "-products", "*", "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64", "-property", "installationPath"], capture_output=True, text=True).stdout.strip()
    if not found:
        missing.append("Visual Studio Build Tools with the C++ x64 tools (MSVC link.exe)")
    if not list((pf86 / "Windows Kits" / "10" / "bin").glob("*/x64/rc.exe")):
        missing.append("a Windows 10/11 SDK (rc.exe)")
    return missing


def windows_toolchain(root: Path, env: dict, dry: bool) -> tuple[str, str]:
    """GitHub's MSVC when this PC has its build tools, else the GNU build the seats use here.
    Returns the toolchain and what differs from the runner (empty when nothing does)."""
    missing = windows_build_tools()
    if not missing:
        return WINDOWS_TOOLCHAIN, ""
    mingw = next((b for b in MINGW_BINS if (b / "dlltool.exe").is_file() and (b / "windres.exe").is_file()), None)
    if mingw is None:
        raise SystemExit("this PC has neither the runner's MSVC build tools (" + "; ".join(missing) + ") nor a MinGW bin with dlltool and windres (scoop install mingw)")
    shim = root / "tools" / "rc.cmd"
    if not dry:
        shim.parent.mkdir(parents=True, exist_ok=True)
        shim.write_text(RC_SHIM, encoding="ascii")
    cargo_bin = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")) / "bin"
    env["PATH"] = os.pathsep.join([str(cargo_bin), str(mingw), env.get("PATH", "")])
    env.update({"RC_PATH": str(shim), "CARGO_INCREMENTAL": "0"})
    return GNU_TOOLCHAIN, f"built with the GNU toolchain and {mingw} (this PC lacks {'; '.join(missing)}); GitHub builds with MSVC"


class Run:
    def __init__(self, root: Path, env: dict, gate_gb: int, dry: bool, toolchain: str = ""):
        self.root, self.env, self.gate_gb, self.dry = root, env, gate_gb, dry
        self.toolchain = [toolchain] if toolchain else []
        self.results = root / "results"
        if not dry:
            self.results.mkdir(parents=True, exist_ok=True)
        self.log: list[str] = []

    def cargo(self, step: str, args: list[str], extra: dict | None = None, unset: tuple = ()) -> tuple[int, str]:
        env = {k: v for k, v in {**self.env, **(extra or {})}.items() if k not in unset}
        shown = " ".join(f"{k}={v}" for k, v in (extra or {}).items())
        args = [*self.toolchain, *args]
        line = f"[{step}] {shown + ' ' if shown else ''}cargo {' '.join(args)}"
        print(line, flush=True)
        self.log.append(line)
        if self.dry:
            return 0, ""
        gate(self.gate_gb)
        out = self.results / f"{step}.txt"
        with open(out, "w", encoding="utf-8", errors="replace") as fh:
            p = subprocess.Popen(["cargo", *args], cwd=REPO, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, encoding="utf-8", errors="replace")
            for chunk in p.stdout:
                sys.stdout.write(chunk)
                fh.write(chunk)
            code = p.wait()
        return code, out.read_text(encoding="utf-8", errors="replace")


def base_env(root: Path) -> dict:
    env = {k: v for k, v in os.environ.items() if not LEAKS.match(k)}
    env["PYTHONUTF8"] = "1"
    env["DUCKY_KEEP_SANDBOX_VM"] = "1"  # as the workflows' own env: a closed Ducky leaves the row's VM on
    env["RUST_TEST_THREADS"] = str(RUNNER_CPUS)
    return env


def summary(name: str, text: str) -> str:
    lines = [l for l in text.splitlines() if l.startswith("test result:") or "panicked at" in l]
    after = [text.splitlines()[i + 1] for i, l in enumerate(text.splitlines()) if "panicked at" in l and i + 1 < len(text.splitlines())]
    return f"{name}: " + " | ".join(lines + after)[:2000]


def windows_steps(args, root: Path) -> int:
    text = WINDOWS_WORKFLOW.read_text(encoding="utf-8")
    row = windows_row(text, args.row)
    local, roaming = root / "AppData" / "Local", root / "AppData" / "Roaming"
    runner_temp = root / "runner-temp"
    for d in (local / "Temp", roaming, runner_temp / "walls-work", runner_temp / "walls-result"):
        if not args.dry_run:
            d.mkdir(parents=True, exist_ok=True)
    env = base_env(root)
    env.update({
        "LOCALAPPDATA": str(local), "APPDATA": str(roaming), "TEMP": str(local / "Temp"), "TMP": str(local / "Temp"),
        "RUNNER_TEMP": str(runner_temp), "DUCKY_WALLS_WORK": str(runner_temp / "walls-work"), "RESULT_DIR": str(runner_temp / "walls-result"),
        "CASE": row["case"], "ARCH": row["arch"], "CAP": row["cap"], "REQUIRED": str(row["required"]).lower(),
        "TARGET": row["target"], "FILTER": row["filter"], "FIXTURES": "native_launcher/crates/backend/tests/fixtures/desktop",
        "WALLS_MIN_WINDOWS_BUILD": "17763", "WALLS_MIN_WSL": "2.0.0",
        "COMMIT": subprocess.run(["git", "rev-parse", "HEAD"], cwd=REPO, capture_output=True, text=True).stdout.strip(),
    })
    env.pop("DUCKY_SANDBOX_WALLS", None)  # no Windows walls step sets it
    env.update(own_sandboxes(root))
    if args.target_dir:
        env["CARGO_TARGET_DIR"] = str(args.target_dir)
    toolchain, differs = windows_toolchain(root, env, args.dry_run)
    if differs:
        print(f"differs from the runner: {differs}", flush=True)
    run = Run(root, env, args.gate_gb, args.dry_run, toolchain)
    m = ["--manifest-path", str(MANIFEST), "-p", "backend"]
    j = ["-j", str(RUNNER_CPUS)]
    report = []
    vm = row["cap"] == "wsl"
    if vm and not args.skip_setup:
        code, _ = run.cargo("vm-build", ["test", *j, *m, "--test", "walls_live", "--no-run"])
        if code:
            return finish(run, args, report + [f"VM build failed (exit {code})"], 1)
        code, out = run.cargo("vm-setup", ["test", *j, *m, "--test", "walls_live", "--", "--ignored", "--exact", SETUP_CASE, "--nocapture"], {"WALLS_LIVE_SETUP_VM": "1"})
        if code or (not args.dry_run and SETUP_READY not in out):
            return finish(run, args, report + [summary("VM set-up failed", out)], 1)
        report.append("VM set-up: " + ("not run (dry run)" if args.dry_run else "ready"))
    if vm or row["case"].startswith("native-"):
        level_file = runner_temp / "walls-result" / "level.json"
        extra = {"WALLS_LIVE_LEVEL_FILE": str(level_file), **({"WALLS_LIVE_DATA": str(local)} if vm else {})}
        run.cargo("level", ["test", *j, *m, "--test", "walls_live", "--", "report_level", "--include-ignored"], extra, unset=("DUCKY_SANDBOX_WALLS",))
        if not args.dry_run:
            try:
                level = json.loads(level_file.read_text(encoding="utf-8-sig"))
            except (OSError, ValueError) as e:
                return finish(run, args, report + [f"report_level wrote no walls level: {e}"], 1)
            report.append(f"walls level {level.get('level')}: {' '.join(str(level.get('reason') or '').split())}")
            if vm and level.get("level") not in ("vm", "native"):
                report.append(f"{row['case']}: the VM is set up but the walls level is {level.get('level')}, not vm")
    tests_env = {} if args.per_case_data else windows_exports(row, local)
    filt = [args.case, *(["--exact"] if args.exact else [])]
    code, out = run.cargo("tests", ["test", *j, *m, "--test", row["target"], "--", *filt, "--include-ignored"], tests_env)
    ran = sum(int(a) + int(b) for a, b in re.findall(r"(\d+) passed; (\d+) failed", out))
    report.append(summary(f"{args.case} (exit {code})", out))
    if not args.dry_run and ran == 0:
        report.append(f"'{args.case}' matched no test in {row['target']}")
        code = code or 1
    return finish(run, args, report, code)


def linux_steps(args, root: Path) -> int:
    text = LINUX_WORKFLOW.read_text(encoding="utf-8")
    for line in LINUX_EXPORTS:
        if line not in text:
            raise SystemExit(f"linux-tests.yml no longer has `{line}`: its set-up changed, so update walls_row.py first")
    data, runner_temp = root / ".local" / "share", root / "runner-temp"
    for d in (data, root / ".config", runner_temp / "ducky-walls"):
        if not args.dry_run:
            d.mkdir(parents=True, exist_ok=True)
    env = base_env(root)
    vm = args.row.startswith("vm-")
    env.update({"XDG_DATA_HOME": str(data), "XDG_CONFIG_HOME": str(root / ".config"), "RUNNER_TEMP": str(runner_temp),
                "DUCKY_WALLS_TMP": str(runner_temp / "ducky-walls"), "CASE": args.row, "DUCKY_WALLS_CASE": args.row, "TARGET": args.target})
    if vm:
        env["DUCKY_SANDBOX_WALLS"] = "vm"  # The VM switch
    if args.target_dir:
        env["CARGO_TARGET_DIR"] = str(args.target_dir)
    run = Run(root, env, args.gate_gb, args.dry_run)
    m = ["--manifest-path", str(MANIFEST), "-p", "backend"]
    j = ["-j", str(RUNNER_CPUS)]
    sel = ["--lib"] if args.target == "lib" else ["--test", args.target]
    ign = ["--ignored"] if args.ignored else []
    report = []
    if vm and not args.skip_setup:
        code, _ = run.cargo("vm-build", ["build", *j, *m, "--bin", "Ducky-Backend"])
        code = code or run.cargo("vm-build-tests", ["test", *j, *m, "--test", "walls_live", "--no-run"])[0]
        if code:
            return finish(run, args, report + [f"VM build failed (exit {code})"], 1)
        code, out = run.cargo("vm-setup", ["test", *j, *m, "--test", "walls_live", "--", "--ignored", "--exact", SETUP_CASE, "--nocapture"], {"WALLS_LIVE_SETUP_VM": "1"})
        if code or (not args.dry_run and SETUP_READY not in out):
            return finish(run, args, report + [summary("VM set-up failed", out)], 1)
        report.append("VM set-up: " + ("not run (dry run)" if args.dry_run else "ready"))
    tests_env = {} if args.per_case_data else linux_exports(args.row, data)
    # As the row's Tests step: each listed test alone, --exact, --nocapture, one thread.
    code, listed = run.cargo("list", ["test", *j, *m, *sel, "--", "--list", *ign, args.case])
    names = [l[: -len(": test")] for l in listed.splitlines() if l.endswith(": test")]
    if args.exact:
        names = [n for n in names if n == args.case]
    if not args.dry_run and not names:
        return finish(run, args, report + [f"'{args.case}' lists no test in {args.target}"], 1)
    worst = 0
    for name in names or [args.case]:
        code, out = run.cargo(f"test-{name.replace(':', '_')}", ["test", *j, *m, *sel, "--", *ign, "--exact", name, "--nocapture", "--test-threads=1"], tests_env)
        report.append(summary(f"{name} (exit {code})", out))
        worst = worst or code
    return finish(run, args, report, worst)


def finish(run: Run, args, report: list[str], code: int) -> int:
    """The row's cleanup for what this root made, then the result."""
    if not args.keep and not args.dry_run:
        target = Path(run.env.get("CARGO_TARGET_DIR") or REPO / "native_launcher" / "target")
        exe = target / "debug" / ("Ducky-Backend.exe" if sys.platform == "win32" else "Ducky-Backend")
        if not exe.is_file():
            run.cargo("cleanup-build", ["build", "-j", str(RUNNER_CPUS), "--manifest-path", str(MANIFEST), "-p", "backend", "--bin", "Ducky-Backend"])
        if exe.is_file():
            p = subprocess.run([str(exe), "--remove-sandbox-vm"], env=run.env, capture_output=True, text=True, timeout=600)
            if p.returncode != 0 and sys.platform == "win32":
                # A red case leaves its containers and test volumes behind, and the product keeps a
                # VM with work or data in it. The runner is thrown away; here this root's own VM is
                # emptied (the name the refusal gives, never the person's) and removed once more.
                m = VM_NAME.search(p.stdout + p.stderr)
                if m and m.group(1) not in PERSON_VMS:
                    empty = subprocess.run(
                        ["wsl.exe", "-d", "podman-" + m.group(1), "--", "sh", "-c", "podman rm -af -t 5; podman volume rm -af"],
                        env={**run.env, "WSLENV": ""}, capture_output=True, text=True, timeout=600,
                    )
                    report.append(f"emptied {m.group(1)} (containers and volumes) -> exit {empty.returncode}")
                    p = subprocess.run([str(exe), "--remove-sandbox-vm"], env=run.env, capture_output=True, text=True, timeout=600)
            report.append(f"--remove-sandbox-vm -> exit {p.returncode}: {' '.join((p.stdout + p.stderr).split())[:600]}")
            # The VM is gone: so is the root's data, all but this run's results.
            if p.returncode == 0:
                for child in run.root.iterdir():
                    if child.name != "results":
                        shutil.rmtree(child, ignore_errors=True) if child.is_dir() else child.unlink(missing_ok=True)
        else:
            report.append(f"the root's VM was left: {exe} was not built")
    text = "\n".join(run.log + [""] + report)
    if not args.dry_run:
        (run.results / "summary.txt").write_text(text + f"\nEXIT={code}\n", encoding="utf-8")
    print("\n== " + args.row + "\n" + "\n".join(report) + f"\nEXIT={code}", flush=True)
    return code


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0], formatter_class=argparse.RawDescriptionHelpFormatter, epilog=__doc__)
    ap.add_argument("row", help="the walls row, as GitHub names it (fixtures-x64, vm-fallback-x64, vm-projects-24.04, ...)")
    ap.add_argument("--case", required=True, help="the one test (a libtest filter; --exact for a full path)")
    ap.add_argument("--exact", action="store_true")
    ap.add_argument("--root", type=Path, help="the throwaway data root (default ~/ducky-rows/<row>)")
    ap.add_argument("--target", default="walls_live", help="Linux rows: the row's test target (walls_live, desktop_cases, lib)")
    ap.add_argument("--ignored", action=argparse.BooleanOptionalAction, default=True, help="Linux rows: the row's IGNORED (default on)")
    ap.add_argument("--cpus", type=int, default=RUNNER_CPUS, help="cores this run is held to (the runner's: 4)")
    ap.add_argument("--per-case-data", action="store_true", help="the old local mode: no shared data root for the case")
    ap.add_argument("--skip-setup", action="store_true", help="reuse the VM a --keep run set up in this root")
    ap.add_argument("--keep", action="store_true", help="leave the root and its VM")
    ap.add_argument("--target-dir", type=Path, help="CARGO_TARGET_DIR (an already built one saves a cold build)")
    ap.add_argument("--repo", type=Path, help="the checkout to run (default: the one this script is in)")
    ap.add_argument("--gate-gb", type=int, default=20, help="free commit needed before each cargo command (0 = off)")
    ap.add_argument("--dry-run", action="store_true", help="print the steps and variables only")
    args = ap.parse_args(argv)
    if args.repo:
        use_repo(args.repo)
    root = (args.root or Path.home() / "ducky-rows" / args.row).resolve()
    refuse_real_data(root)
    if not args.dry_run:
        hold_cpus(args.cpus)
    print(f"row {args.row} · case {args.case} · root {root} · {args.cpus} cores", flush=True)
    if sys.platform == "win32":
        return windows_steps(args, root)
    if sys.platform.startswith("linux"):
        return linux_steps(args, root)
    raise SystemExit("no Mac rows here: macos-tests.yml's VM rows need a Mac with nested virtualization")


if __name__ == "__main__":
    sys.exit(main())
