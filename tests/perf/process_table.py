"""Ducky's process table: one row per role, from the window process down.

    py -3 tests/perf/process_table.py          # the table
    py -3 tests/perf/process_table.py --json   # the rows as JSON
    py -3 tests/perf/process_table.py --root 1234   # only that window's tree (a test copy)

Columns: count, private working set (Task Manager's Memory column) and committed
(private bytes), in MB.
"""

from __future__ import annotations

import ctypes
import json
import os
import subprocess
import sys
from ctypes import wintypes
from typing import Any

from test_process_budgets import MB, _Counters, private_mb

ROLES = ("window", "backend", "plugin host", "webview2", "agents", "relays", "shells", "other")
_WINDOW_NAMES = {"uefn-ducky.exe", "ducky-launcher.exe"}
_AGENTS = {"claude.exe", "codex.exe", "agy.exe", "node.exe"}
_SHELLS = {"cmd.exe", "powershell.exe", "pwsh.exe", "bash.exe", "sh.exe", "conhost.exe", "openconsole.exe", "git.exe"}


def role(proc: dict[str, Any], is_root: bool) -> str:
    name = str(proc.get("name") or "").lower()
    path = str(proc.get("path") or "").lower().replace("/", "\\")
    if name in _WINDOW_NAMES:
        if "--backend mcp" in str(proc.get("cmdline") or ""):  # an agent's tool relay
            return "relays"
        if "--backend" in str(proc.get("cmdline") or ""):
            return "backend"
        if "\\host\\" in path:
            return "plugin host"
        return "window" if is_root else "other"
    if name == "msedgewebview2.exe":
        return "webview2"
    if name in _AGENTS or name.startswith("agy"):
        return "agents"
    if name == "ducky-backend.exe":
        return "relays"
    if name in _SHELLS:
        return "shells"
    return "other"


def table(procs: list[dict[str, Any]], root: int | None = None) -> list[dict[str, Any]]:
    """Rows per role (only roles present) and a `total` row, for every process under a
    window: a UEFN-Ducky / Ducky-Launcher process whose parent is neither; with `root`,
    only under that one."""
    by_pid = {p["pid"]: p for p in procs}
    children: dict[int, list[dict[str, Any]]] = {}
    for p in procs:
        children.setdefault(p.get("ppid", 0), []).append(p)

    def windowish(p: dict[str, Any] | None) -> bool:
        return bool(p) and str(p.get("name") or "").lower() in _WINDOW_NAMES and "--backend" not in str(p.get("cmdline") or "")

    rows = {r: {"role": r, "count": 0, "ws_mb": 0.0, "commit_mb": 0.0} for r in ROLES}
    seen: set[int] = set()
    if root is not None:
        stack = [(by_pid[root], True)] if root in by_pid else []
    else:
        stack = [(p, True) for p in procs if windowish(p) and not windowish(by_pid.get(p.get("ppid", 0)))]
    while stack:
        p, is_root = stack.pop()
        if p["pid"] in seen:  # a reused pid can make a loop
            continue
        seen.add(p["pid"])
        row = rows[role(p, is_root)]
        row["count"] += 1
        row["ws_mb"] += float(p.get("ws_mb") or 0)
        row["commit_mb"] += float(p.get("commit_mb") or 0)
        stack.extend((c, False) for c in children.get(p["pid"], []))
    out = [r for r in rows.values() if r["count"]]
    out.append({
        "role": "total",
        "count": sum(r["count"] for r in out),
        "ws_mb": sum(r["ws_mb"] for r in out),
        "commit_mb": sum(r["commit_mb"] for r in out),
    })
    for r in out:
        r["ws_mb"], r["commit_mb"] = round(r["ws_mb"]), round(r["commit_mb"])
    return out


class _CountersEx2(ctypes.Structure):
    _fields_ = [*_Counters._fields_, ("PrivateWorkingSetSize", ctypes.c_size_t), ("SharedCommitUsage", ctypes.c_size_t)]


def private_ws_mb(pid: int) -> float:
    """PROCESS_MEMORY_COUNTERS_EX2.PrivateWorkingSetSize, in MB (Windows 10 1709+)."""
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    psapi = ctypes.WinDLL("psapi", use_last_error=True)
    kernel32.OpenProcess.restype = wintypes.HANDLE
    handle = kernel32.OpenProcess(0x1000, False, pid)  # QUERY_LIMITED_INFORMATION
    if not handle:
        raise OSError(ctypes.get_last_error(), f"OpenProcess({pid}) failed")
    try:
        counters = _CountersEx2()
        counters.cb = ctypes.sizeof(counters)
        if not psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb):
            raise OSError(ctypes.get_last_error(), "GetProcessMemoryInfo failed")
        return counters.PrivateWorkingSetSize / MB
    finally:
        kernel32.CloseHandle(handle)


def live_processes() -> list[dict[str, Any]]:
    # ponytail: one CIM query for names, parents and command lines; ctypes for the sizes.
    script = (
        "Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name,ExecutablePath,CommandLine"
        " | ConvertTo-Json -Compress"
    )
    shell = os.path.join(os.environ.get("SystemRoot", r"C:\Windows"), r"System32\WindowsPowerShell\v1.0\powershell.exe")
    raw = subprocess.run([shell, "-NoProfile", "-Command", script], capture_output=True, text=True, check=True).stdout
    procs = []
    for p in json.loads(raw or "[]"):
        pid = int(p["ProcessId"])
        try:
            ws, commit = private_ws_mb(pid), private_mb(pid)
        except OSError:
            ws = commit = 0.0
        procs.append({
            "pid": pid, "ppid": int(p["ParentProcessId"] or 0), "name": p["Name"],
            "path": p["ExecutablePath"], "cmdline": p["CommandLine"], "ws_mb": ws, "commit_mb": commit,
        })
    return procs


def main(argv: list[str]) -> int:
    root = int(argv[argv.index("--root") + 1]) if "--root" in argv else None
    rows = table(live_processes(), root)
    if "--json" in argv:
        print(json.dumps(rows))
        return 0
    print(f"{'role':<12}{'count':>6}{'memory MB':>11}{'committed MB':>14}")
    for r in rows:
        print(f"{r['role']:<12}{r['count']:>6}{r['ws_mb']:>11}{r['commit_mb']:>14}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
