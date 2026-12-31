"""The Browser's page tabs, for plugins (``backend.plugin_api.browser_overlay``).

The launcher hosts them itself (native_launcher app/src/browser_pane.rs); no Python process
has one. The functions here ask the window's page (``panel_rpc`` ``browser_pane``, answered
by ``UiRpcBridge.tsx``), which asks the launcher.
"""

from __future__ import annotations

import json
import time
from pathlib import Path
from typing import Any
from urllib.parse import unquote, urlparse

# The page and the launcher each pass a DevTools call on: that much past its own time.
_HOP_S = 5.0
# A question in a box on screen: no clock of ours decides for the person.
_PERSON_S = 24 * 3600.0
_CDP_KEYS = ("user_data_dir", "ebwebview_dir", "devtools_port", "devtools_path", "cdp_enabled",
             "chrome_devtools_mcp_args", "hint")
_GONE = "Ducky's window isn't open"
_LATE = "Ducky's window didn't answer"


# --- addresses -------------------------------------------------------------------


def normalize_url(url: str) -> str:
    u = (url or "").strip()
    if not u:
        return ""
    low = u.lower()
    if low.startswith(("http://", "https://", "about:")):
        return u
    if " " in u or "." not in u:
        # Not URL-shaped — let the toolbar turn it into a search; refuse here.
        return ""
    return "https://" + u


def is_app_ui_url(url: str) -> bool:
    """True when *url* points at this app's own panel UI (self-embed / Droste risk)."""
    u = (url or "").strip()
    if not u:
        return False
    try:
        parsed = urlparse(u)
    except Exception:
        return False
    host = (parsed.hostname or "").lower()
    if host not in ("127.0.0.1", "localhost", "::1"):
        return False
    port = parsed.port
    if port is None:
        port = 443 if (parsed.scheme or "").lower() == "https" else 80
    try:
        from frontend.ui_web.panel_httpd import PANEL_UI_HTTP_PORT
    except Exception:
        PANEL_UI_HTTP_PORT = 4199  # ponytail: fallback if panel_httpd unavailable
    return port in (PANEL_UI_HTTP_PORT, 5173)


# Pages Ducky's own code may script or capture over DevTools: sandbox dev servers on loopback,
# the YouTube player (video frames) and the sites the person let agents use. Only the launcher
# keeps that list, from the person's own answer: a plugin pref any plugin can write never counts.
_SCRIPT_DOMAINS = ("youtube.com",)

# Account, payment, bank and password pages agents never script, even with every site allowed:
# there an agent fooled by a page could change a password, 2-step, recovery email or card.
# The launcher checks the same file for its own panes (api/browser_sites.rs).
_NEVER = json.loads(Path(__file__).with_name("browser_never_hosts.json").read_text(encoding="utf-8"))


def sensitive_site(url: str) -> bool:
    try:
        parsed = urlparse((url or "").strip().replace("\\", "/"))
        host = (parsed.hostname or "").rstrip(".")
    except ValueError:
        return False
    path = [part for part in unquote(parsed.path).lower().split("/") if part]
    for entry in _NEVER:
        site, *start = entry.split("/")
        if (host == site or host.endswith("." + site)) and path[: len(start)] == start:
            return True
    return False


def site_of(url: str) -> str:
    """The host a site grant is for: ``https://www.x.com/home`` -> ``x.com``."""
    try:
        host = (urlparse((url or "").strip()).hostname or "").lower()
    except ValueError:
        return ""
    return host[4:] if host.startswith("www.") else host


def script_allowed(url: str) -> bool:
    try:
        parsed = urlparse((url or "").strip())
    except ValueError:
        return False
    if (parsed.scheme or "").lower() not in ("http", "https"):
        return False
    host = (parsed.hostname or "").lower()
    if host in ("127.0.0.1", "localhost", "::1"):
        return not is_app_ui_url(url)
    if sensitive_site(url):
        return False
    sites = agent_sites()
    if "*" in sites:
        return True
    return any(host == d or host.endswith("." + d) for d in (*_SCRIPT_DOMAINS, *sites))


# --- asking the launcher ---------------------------------------------------------


def _ask(fn: str, *args: Any, timeout: float = 15.0) -> dict[str, Any]:
    """One pane call (a ``browser_pane_*`` page method), answered by the launcher."""
    from backend.panel.rpc import panel_rpc

    return _plain(panel_rpc("browser_pane", {"fn": fn, "args": list(args)}, timeout=timeout))


def _plain(out: dict[str, Any]) -> dict[str, Any]:
    error = str(out.get("error") or "")
    if error == "panel not open":
        return {"ok": False, "error": _GONE}
    if error == "timeout":
        return {"ok": False, "error": _LATE}
    return {"ok": False, **out} if error and "ok" not in out else out


# --- the sites agents may use ----------------------------------------------------


def _sites(action: str, **params: str) -> dict[str, Any]:
    """The backend keeps them, the window's page passes the ask on."""
    from backend.panel.rpc import panel_rpc

    return _plain(panel_rpc("browser_sites", {"action": action, **params}, timeout=15.0))


def _all_open(until: Any) -> bool:
    try:
        at = float(until or 0)
    except (TypeError, ValueError):
        return False
    return (at / 1000.0 if at > 1e11 else at) > time.time()  # seconds or milliseconds


def _allowed(listed: dict[str, Any]) -> list[str]:
    if _all_open(listed.get("all_until")):
        return ["*"]
    rows = listed.get("sites") if isinstance(listed.get("sites"), list) else []
    return [str(r["host"]) for r in rows if isinstance(r, dict) and r.get("host")]


def agent_sites() -> list[str]:
    """The sites the person lets agents use; ``["*"]`` while every site is allowed."""
    listed = _sites("list")
    return _allowed(listed) if listed.get("ok") else []


def _site(host: str) -> str:
    """*host* as the backend names it (``browser_sites.rs``): ``www.Example.com.`` is
    ``example.com``. Compared under any other name an open question looks answered."""
    return (host or "").strip().rstrip(".").lower().removeprefix("www.")


def ask_site(host: str, conv_id: str = "") -> str:
    """Ask the person in chat *conv_id* to let agents use *host*: "" once agents may, else why not.
    Waits as long as the person takes, and gives up only when Ducky's window is gone."""
    site = _site(host)
    asked = _sites("ask", host=site, conv_id=str(conv_id or ""))
    if not asked.get("ok"):
        return str(asked.get("error") or "The question couldn't be put up.")
    while True:
        listed = _sites("list")
        if listed.get("ok"):
            if site not in (listed.get("pending") or []):
                break
        elif listed.get("error") != _LATE:  # a busy window is still there; any other answer ends it
            return str(listed.get("error") or _GONE)
        time.sleep(1.0)
    if any(a == "*" or site == a or site.endswith(f".{a}") for a in _allowed(listed)):
        return ""
    return f"The person didn't let agents use {site}. Don't ask again in this chat unless they bring it up."


def remove_site(host: str) -> str:
    """Stop agents using *host* (``*``: every site); "" or why not."""
    got = _sites("remove", host=_site(host))
    return "" if got.get("ok") else str(got.get("error") or "the site wasn't removed")


# --- the panes -------------------------------------------------------------------


def list_panes() -> list[dict[str, Any]]:
    panes = _ask("browser_pane_list").get("panes")
    return [p for p in panes if isinstance(p, dict)] if isinstance(panes, list) else []


def _owned(app_tab: str, pane_id: str) -> bool:
    """A Browser tab's own panes: its id, or ``<tab>::<page tab>`` for the tabs inside it."""
    return pane_id == app_tab or pane_id.startswith(app_tab + "::")


def pick_pane_id(preferred: str = "", *, allow_fallback: bool = True) -> str:
    """A pane id: *preferred* itself, else the page tab on screen inside the Browser tab
    *preferred* names, else (fallback) the page tab on screen, else any pane."""
    pid = (preferred or "").strip()
    panes = list_panes()
    ids = [str(p.get("pane_id") or "") for p in panes]
    if pid and pid in ids:
        return pid
    pool = [i for i in ids if _owned(pid, i)] if pid else []
    if pid and not pool and not allow_fallback:
        return ""
    pool = pool or ids
    shown = {str(p.get("pane_id") or "") for p in panes if p.get("visible")}
    return next((i for i in pool if i in shown), pool[0] if pool else "")


def get_state(pane_id: str) -> dict[str, Any]:
    return _ask("browser_pane_state", (pane_id or "").strip())


def navigate(pane_id: str, url: str) -> dict[str, Any]:
    return _ask("browser_pane_navigate", (pane_id or "").strip(), str(url or ""))


def command(pane_id: str, cmd: str) -> dict[str, Any]:
    action = (cmd or "").strip().lower()
    if action not in ("back", "forward", "reload", "stop"):  # never a DevTools call by this door
        return {"ok": False, "error": f"unknown command: {cmd!r}"}
    return _ask("browser_pane_command", (pane_id or "").strip(), action)


def close_pane(pane_id: str) -> dict[str, Any]:
    return _ask("browser_pane_close", (pane_id or "").strip())


def devtools(pane_id: str, method: str, params: dict[str, Any] | None = None, timeout_s: float = 30.0) -> dict[str, Any]:
    """One DevTools method on a pane's page, only on a page agents may use, for plugin code
    with fixed methods."""
    pid = (pane_id or "").strip()
    state = get_state(pid)
    if not state.get("ok") or not state.get("ready"):
        return {"ok": False, "error": str(state.get("error") or "pane not open")}
    if "agents" in state:  # the launcher decides per page (and refuses again itself)
        if state["agents"] is not True:
            return {"ok": False, "error": "DevTools only runs on sites the person lets agents use"}
    # An older launcher says nothing about it: the address rule, which a navigation in flight
    # can race.
    elif not script_allowed(str(state.get("url") or "")):
        return {"ok": False, "error": "DevTools only runs on sandbox localhost pages, YouTube and sites the person allowed"}
    return _ask("browser_pane_command", pid, "devtools", {"method": str(method), "params": params or {}},
                timeout=timeout_s + _HOP_S)


def evaluate(pane_id: str, expression: str, timeout_s: float = 30.0) -> dict[str, Any]:
    """Run a fixed script in a pane's page and await its promise: ``{ok, value}``."""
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


def saved_logins() -> dict[str, Any]:
    """The logins the person saved for their agents: ``{ok, accounts: [{id, site, user}]}``. Never a
    password: the launcher keeps those and tells nobody."""
    return _ask("browser_pane_command", "", "accounts")


def sign_in(pane_id: str, login_id: str) -> dict[str, Any]:
    """The launcher signs in with a saved login in that pane: ``{ok, result, site, user, error?}``."""
    return _ask("browser_pane_command", (pane_id or "").strip(), "sign_in", str(login_id or ""), timeout=75.0)


def render_behind(pane_id: str, seconds: float = 60.0) -> dict[str, Any]:
    """Keep a pane drawing while its tab is off screen, for an agent that reads or pictures it."""
    return _ask("browser_pane_command", (pane_id or "").strip(), "behind", float(seconds or 0.0))


def push_tab_command(app_tab: str, action: str, **data: Any) -> dict[str, Any]:
    """Ask the Browser tab's page to open / switch / close a page tab: it owns its tab strip,
    and the ask reaches it as a panel event."""
    from frontend.ui_web.agent_turns.push import push_ui_event

    push_ui_event({"type": "browser_tab_command", "pane_id": app_tab, "action": action, **data})
    return {"ok": True}


def site_security_info(pane_id: str = "") -> dict[str, Any]:
    return _ask("browser_site_security", (pane_id or "").strip())


def clear_browsing_data(kinds: str = "all") -> dict[str, Any]:
    # The launcher asks the person first; they may take as long as they like to answer.
    return _ask("browser_clear_browsing_data", str(kinds or "all"), timeout=_PERSON_S)


def cdp_info() -> dict[str, Any]:
    """The launcher's profile folder and DevTools port (its runtime answer carries them);
    with no window open, only why there is none."""
    info = _ask("browser_runtime_info")
    out = {key: info.get(key) for key in _CDP_KEYS}
    return out if info.get("ok") else {**out, "cdp_enabled": False, "chrome_devtools_mcp_args": [], "hint": info.get("error")}
