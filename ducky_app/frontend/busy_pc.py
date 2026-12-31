"""What a busy PC did to Ducky's window, for the health report.

Nov 17 2026: 5,306 window freezes in 5 hours, 10 minutes frozen in all, and Ducky's own
scripts ran for 10 seconds of that. The window was waiting on the PC, and nothing recorded
which part of it. The backend records each freeze with the PC's last sample and keeps the
window usable (``app_services/busy_pc.rs``); ``freeze_cause`` here counts what it recorded.
"""

from __future__ import annotations

from typing import Any

SOFTWARE_ARG = "--disable-gpu"
# A long frame the page was blocked in for less than this was a wait for the screen.
BLOCKED_MS = 50.0


def without_software(env: dict[str, str]) -> dict[str, str]:
    """``env`` (changed in place) with SOFTWARE_ARG taken out of the WebView2 arguments; the
    variable goes when nothing else is left, so the next start decides afresh."""
    key = "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"
    if key in env:
        rest = " ".join(a for a in env[key].split() if a != SOFTWARE_ARG)
        if rest:
            env[key] = rest
        else:
            env.pop(key)
    return env


def freeze_cause(rows: list[dict[str, Any]]) -> str:
    """'During them the graphics card was 96% full, the CPU 36% busy and 12.2 GB of memory was
    free.' from the freezes' recorded samples (their medians), then what the window itself
    sent with them: in how many the page was busy, the plugin panel most were under, how many
    were drawn without the card and how many drew light. '' when no row has any of it."""
    def mid(key: str) -> float | None:
        vals = sorted(float(r[key]) for r in rows if isinstance(r.get(key), (int, float)))
        return vals[len(vals) // 2] if vals else None

    gpu, cpu, free = mid("pc_gpu"), mid("pc_cpu"), mid("pc_free_gb")
    parts = [f"the graphics card was {gpu * 100:.0f}% full" if gpu is not None else "",
             f"the CPU {cpu:.0f}% busy" if cpu is not None else "",
             f"{free:.1f} GB of memory was free" if free is not None else ""]
    parts = [p for p in parts if p]
    said = ["During them " + ", ".join(parts[:-1]) + (" and " if len(parts) > 1 else "") + parts[-1] + "."] if parts else []
    timed = [float(r["blocked_ms"]) for r in rows
             if isinstance(r.get("blocked_ms"), (int, float)) and not isinstance(r.get("blocked_ms"), bool)]
    if timed:
        busy = sum(1 for ms in timed if ms >= BLOCKED_MS)
        said.append(f"The page itself was busy in {busy} of {len(timed)}; in the others it waited for the screen.")
    panels: dict[str, int] = {}
    for r in rows:
        if r.get("panel"):
            panels[str(r["panel"])] = panels.get(str(r["panel"]), 0) + 1
    if panels:
        name = max(panels, key=lambda k: panels[k])
        said.append(f"With the {name} panel on screen: {panels[name]}.")
    soft, lit = sum(1 for r in rows if r.get("pc_soft")), sum(1 for r in rows if r.get("light"))
    if soft:
        said.append(f"Drawn without the graphics card: {soft}.")
    if lit:
        said.append(f"In light drawing: {lit}.")
    return " ".join(said)
