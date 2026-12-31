"""The PC's memory in words: how much is free and which programs use the most. The warnings while
Ducky runs are the backend's (``app_services/low_memory.rs``), the one at launch the launcher's.
On Linux free memory is /proc/meminfo MemAvailable and memory pressure /proc/pressure/memory.
"""

from __future__ import annotations

import os
import re
from typing import Any

DUCKY_LABEL = "UEFN Ducky + agents"
# Windows' own memory accounting, not programs the person can close.
_NOT_PROGRAMS = {"system", "registry", "memory compression", "secure system", "idle", "system idle process"}


def _gb(size: int) -> float:
    return round(size / 1024**3, 1)


def meminfo(path: str = "/proc/meminfo") -> dict[str, int]:
    """Linux /proc/meminfo in bytes (``{"MemTotal": ..., "MemAvailable": ...}``), {} when unreadable."""
    out: dict[str, int] = {}
    try:
        with open(path, encoding="ascii", errors="replace") as fh:
            for line in fh:
                key, _, rest = line.partition(":")
                parts = rest.split()
                if parts and parts[0].isdigit():
                    out[key] = int(parts[0]) * (1024 if parts[1:] == ["kB"] else 1)
    except OSError:
        pass
    return out


def pressure(path: str = "/proc/pressure/memory") -> dict[str, float] | None:
    """Linux PSI avg10 percentages ``{"some": 1.2, "full": 0.3}``; None without PSI (old kernel, off Linux)."""
    out: dict[str, float] = {}
    try:
        with open(path, encoding="ascii", errors="replace") as fh:
            for line in fh:
                kind, *fields = line.split()
                for field in fields:
                    name, _, value = field.partition("=")
                    if name == "avg10":
                        out[kind] = float(value)
    except (OSError, ValueError):
        return None
    return out or None


def biggest(n: int = 3) -> list[dict[str, Any]]:
    """The ``n`` programs holding the most private memory: ``[{name, gb}]``, [] when the process
    list can't be read. Ducky and everything it started (WebView2, agent CLIs, the bridge) are
    one "UEFN Ducky + agents" row; other programs are summed by name without ".exe"."""
    try:
        from backend.util import proc_table

        procs = proc_table.table()
        mine = set(proc_table.tree(procs, os.getpid()))
        by_name: dict[str, int] = {}
        ducky = 0
        for pid, proc in procs.items():
            if pid in mine:
                ducky += int(proc.private)
            elif proc.name and proc.name.lower() not in _NOT_PROGRAMS:
                name = re.sub(r"(?i)[.]exe$", "", proc.name)
                by_name[name] = by_name.get(name, 0) + int(proc.private)
        if ducky:
            by_name[DUCKY_LABEL] = by_name.get(DUCKY_LABEL, 0) + ducky
    except Exception:
        return []
    rows = sorted(by_name.items(), key=lambda kv: kv[1], reverse=True)[:n]
    return [{"name": name, "gb": _gb(size)} for name, size in rows]


def _names(rows: list[dict[str, Any]]) -> str:
    return ", ".join(f"{r['name']} {float(r['gb']):g} GB" for r in rows)


def _uefn_growth() -> dict[str, float] | None:
    try:
        from backend.bridge.editor_gateway import uefn_growth

        return uefn_growth()
    except Exception:
        return None


def uefn_growth_line(rows: list[dict[str, Any]]) -> str:
    """When UEFN is the biggest user and grew past ``uefn_memory_growth_limit_gb`` since its
    island loaded: the sentence saying so and the fix; '' otherwise."""
    if not rows or not str(rows[0].get("name") or "").lower().startswith("unrealeditor"):
        return ""
    growth = _uefn_growth() or {}
    grown, limit = float(growth.get("grown_gb") or 0), float(growth.get("limit_gb") or 0)
    if not limit or grown <= limit:
        return ""
    return f"UEFN grew {grown:.1f} GB since the island loaded: save and restart UEFN to get it back."


def ram_text(free: float, total: Any) -> str:
    """'Low RAM: 0.3 GB of 16 GB free' (the total left out when unknown)."""
    try:
        total_gb = float(total)
    except (TypeError, ValueError):
        total_gb = 0.0
    return f"Low RAM: {free:.1f} GB of {total_gb:.0f} GB free" if total_gb > 0 else f"Low RAM: {free:.1f} GB free"


def describe(free: float, total: Any, *, freed: dict[str, Any] | None = None, falling: bool = False,
             rows: list[dict[str, Any]] | None = None) -> str:
    """The real cause in one paragraph: 'Low RAM: 0.6 GB of 16 GB free. Ducky already freed 1.4 GB
    (…). Biggest users: UnrealEditorFortnite 10.8 GB, … UEFN grew 6.2 GB since the island loaded:
    save and restart UEFN to get it back.'"""
    rows = biggest() if rows is None else rows
    parts = [ram_text(free, total) + (" and falling fast." if falling else ".")]
    if freed:
        parts.append(_freed_text(freed).strip())
    if rows:
        parts.append(f"Biggest users: {_names(rows)}.")
    parts.append(uefn_growth_line(rows))
    return " ".join(p for p in parts if p)


def _freed_text(freed: dict[str, Any]) -> str:
    """'Ducky already freed 1.4 GB (2 leftover bridges, 3 idle terminals). ', or '' when it freed nothing."""
    did = [str(d) for d in freed.get("did") or []]
    mb = float(freed.get("freed_mb") or 0)
    if not did and mb < 50:
        return ""
    amount = f" {mb / 1024:.1f} GB" if mb >= 50 else ""
    return f"Ducky already freed{amount}" + (f" ({', '.join(did)})" if did else "") + ". "
