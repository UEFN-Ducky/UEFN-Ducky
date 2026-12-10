"""Browser panes under the Windows launcher: its window hosts them itself
(native_launcher app/src/browser_pane.rs), so no Python process has one.

Since Dec 2 2026 ``browser_overlay`` found no pane in the plugin host: browser_status said
0 panes with the Browser tab open, and browser_open, the Apps menu's Open and the workflow
node waited 20 s for a pane and gave up. The functions here ask the window's page
(``panel_rpc`` ``browser_pane``, answered by ``UiRpcBridge.tsx``), which asks the launcher.

``browser_overlay`` rebinds its pane functions to them on Windows (``install``). A process
that hosts panes itself (the Python window, a test with fake panes) keeps the WebView2 code.
"""

from __future__ import annotations

import functools
import sys
from typing import Any

# The page and the launcher each pass a DevTools call on: that much past its own time.
_HOP_S = 5.0
_CDP_KEYS = ("user_data_dir", "ebwebview_dir", "devtools_port", "devtools_path", "cdp_enabled",
             "chrome_devtools_mcp_args", "hint")
_NAMES = ("list_panes", "pick_pane_id", "get_state", "navigate", "command", "devtools", "evaluate",
          "render_behind", "push_tab_command", "site_security_info", "clear_browsing_data",
          "runtime_info", "cdp_info")


def _bo() -> Any:
    from frontend.ui_web import browser_overlay

    return browser_overlay


def hosted_here() -> bool:
    """This process hosts the panes: it has the window, or a pane."""
    bo = _bo()
    return bo._main_window is not None or bool(bo._panes)


def ask(fn: str, *args: Any, timeout: float = 15.0) -> dict[str, Any]:
    """One pane call (a ``browser_pane_*`` page method), answered by the launcher."""
    from backend.panel.rpc import panel_rpc

    out = panel_rpc("browser_pane", {"fn": fn, "args": list(args)}, timeout=timeout)
    error = str(out.get("error") or "")
    if error == "panel not open":
        return {"ok": False, "error": "Ducky's window isn't open"}
    if error == "timeout":
        return {"ok": False, "error": "Ducky's window didn't answer"}
    return {"ok": False, **out} if error and "ok" not in out else out


def list_panes() -> list[dict[str, Any]]:
    panes = ask("browser_pane_list").get("panes")
    return [p for p in panes if isinstance(p, dict)] if isinstance(panes, list) else []


def pick_pane_id(preferred: str = "", *, allow_fallback: bool = True) -> str:
    """``browser_overlay.pick_pane_id`` over the launcher's panes."""
    pid = (preferred or "").strip()
    panes = list_panes()
    ids = [str(p.get("pane_id") or "") for p in panes]
    if pid and pid in ids:
        return pid
    owned = _bo()._owned
    pool = [i for i in ids if owned(pid, i)] if pid else []
    if pid and not pool and not allow_fallback:
        return ""
    pool = pool or ids
    shown = {str(p.get("pane_id") or "") for p in panes if p.get("visible")}
    return next((i for i in pool if i in shown), pool[0] if pool else "")


def get_state(pane_id: str) -> dict[str, Any]:
    return ask("browser_pane_state", (pane_id or "").strip())


def navigate(pane_id: str, url: str) -> dict[str, Any]:
    return ask("browser_pane_navigate", (pane_id or "").strip(), str(url or ""))


def command(pane_id: str, cmd: str) -> dict[str, Any]:
    action = (cmd or "").strip().lower()
    if action not in ("back", "forward", "reload", "stop"):  # never a DevTools call by this door
        return {"ok": False, "error": f"unknown command: {cmd!r}"}
    return ask("browser_pane_command", (pane_id or "").strip(), action)


def devtools(pane_id: str, method: str, params: dict[str, Any] | None = None, timeout_s: float = 30.0) -> dict[str, Any]:
    """One DevTools method on a pane's page, as ``browser_overlay.devtools``: only on a page
    agents may use, for plugin code with fixed methods."""
    pid = (pane_id or "").strip()
    state = get_state(pid)
    if not state.get("ok") or not state.get("ready"):
        return {"ok": False, "error": str(state.get("error") or "pane not open")}
    # ponytail: checks the url the launcher last saw; a navigation in flight can race it.
    if not _bo().script_allowed(str(state.get("url") or "")):
        return {"ok": False, "error": "DevTools only runs on sandbox localhost pages, YouTube and sites the person allowed"}
    return ask("browser_pane_command", pid, "devtools", {"method": str(method), "params": params or {}},
               timeout=timeout_s + _HOP_S)


def evaluate(pane_id: str, expression: str, timeout_s: float = 30.0) -> dict[str, Any]:
    """Run a fixed script in a pane's page and await its promise, as ``browser_overlay.evaluate``."""
    got = devtools(pane_id, "Runtime.evaluate",
                   {"expression": expression, "awaitPromise": True, "returnByValue": True}, timeout_s=timeout_s)
    if not got.get("ok"):
        return got
    reply = got.get("reply") or {}
    details = reply.get("exceptionDetails")
    if details:
        text = (details.get("exception") or {}).get("description") or details.get("text") or "script error"
        return {"ok": False, "error": str(text)[:500]}
    return {"ok": True, "value": (reply.get("result") or {}).get("value")}


def render_behind(pane_id: str, seconds: float = 60.0) -> dict[str, Any]:
    """Keep a pane drawing while its tab is off screen, for an agent that reads or pictures it."""
    return ask("browser_pane_command", (pane_id or "").strip(), "behind", float(seconds or 0.0))


def push_tab_command(app_tab: str, action: str, **data: Any) -> dict[str, Any]:
    """Ask the Browser tab's page to open / switch / close a page tab: it owns its tab strip,
    and the ask reaches it as a panel event."""
    from frontend.ui_web.agent_turns.push import push_ui_event

    push_ui_event({"type": "browser_tab_command", "pane_id": app_tab, "action": action, **data})
    return {"ok": True}


def site_security_info(pane_id: str = "") -> dict[str, Any]:
    return ask("browser_site_security", (pane_id or "").strip())


def clear_browsing_data(kinds: str = "all") -> dict[str, Any]:
    return ask("browser_clear_browsing_data", str(kinds or "all"), timeout=30.0)


def runtime_info() -> dict[str, Any]:
    return ask("browser_runtime_info")


def cdp_info() -> dict[str, Any]:
    """The launcher's profile folder and DevTools port (its runtime answer carries them); with
    no window open, the folder as this process reads it."""
    info = runtime_info()
    return {key: info.get(key) for key in _CDP_KEYS} if info.get("ok") else _bo()._webview2["cdp_info"]()


def _either(local: Any, remote: Any) -> Any:
    @functools.wraps(local)
    def call(*args: Any, **kwargs: Any) -> Any:
        return (local if hosted_here() else remote)(*args, **kwargs)

    return call


def install(bo: Any) -> None:
    """Point browser_overlay's pane functions at the launcher's panes, for a process that hosts
    none. The WebView2 originals stay in ``bo._webview2`` (its tests drive them with fakes)."""
    originals = bo.__dict__.setdefault("_webview2", {})
    for name in _NAMES:
        setattr(bo, name, _either(originals.setdefault(name, getattr(bo, name)), globals()[name]))


# browser_overlay imports this module on Windows (its last lines); either import order lands here
# once both modules are defined.
if sys.platform == "win32":
    install(_bo())
