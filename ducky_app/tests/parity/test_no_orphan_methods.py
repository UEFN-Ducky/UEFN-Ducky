"""Every method the panel calls has an answer in the app as shipped. 1.2.534 left jobs to a
Python backend that no longer started: the panel got hundreds of 404s and a chat never ran.
``test_api_contract`` checks only the methods deleted from Python; this checks them all
against what really answers: Ducky-Backend, or the launcher's own window."""

from __future__ import annotations

import json
import re
from pathlib import Path

_APP = Path(__file__).resolve().parents[2]
_CONTRACT = _APP / "frontend" / "ui_web" / "api_contract.json"
_WEB = _APP / "frontend" / "ui_web" / "web" / "src"
_CRATES = _APP.parent / "native_launcher"
# The launcher answers these itself (window chrome, browser panes, captures).
_WINDOW_SOURCES = ("crates/shim/src/lib.rs", "app/src/browser_pane.rs", "app/src/capture.rs")
# The Python window's own wiring (its Tk root and pywebview window) and the sidebar-only layout
# it had, never called by the page.
_PYTHON_WINDOW_ONLY = {"bind_tk_root", "bind_window", "get_sidebar_only_saved_bounds", "set_sidebar_only_layout"}


def _window_methods() -> set[str]:
    names: set[str] = set()
    for rel in _WINDOW_SOURCES:
        names |= set(re.findall(r'"([a-z][a-z0-9_]+)"', (_CRATES / rel).read_text(encoding="utf-8")))
    return names


def test_every_method_the_panel_calls_is_served(rust) -> None:
    assert not rust.serves("no_such_method")
    contract = json.loads(_CONTRACT.read_text(encoding="utf-8"))
    missing = sorted(m for m in set(contract) - _window_methods() - _PYTHON_WINDOW_ONLY if not rust.serves(m))
    assert missing == [], f"{len(missing)} panel methods answer 404: {missing}"


def _sent_to_the_plugin_host() -> dict[str, str]:
    """Every method name Ducky-Backend sends as the plugin host's `panel_method` op -> the file."""
    patterns = (
        r'forward\([^,()]+,\s*"(\w+)"',  # panel_methods::forward(api, "name", route, args)
        # json!({"method": "name", "args": ..}) to a host; a button the page draws has a label first.
        r'json!\(\{\s*"method":\s*"(\w+)",\s*"args"',
        r'^\s*"(\w+)"\s*=>\s*(?:Plugin|Shared|Every)\b',  # panel_methods.rs TABLE
    )
    sent: dict[str, str] = {}
    for rs in (_CRATES / "crates" / "backend" / "src").rglob("*.rs"):
        text = rs.read_text(encoding="utf-8").split("#[cfg(test)]")[0]  # tests post to other servers
        # A file with its own `fn forward` (sandbox tools) sends elsewhere, not to the plugin host.
        own_forward = rs.name != "panel_methods.rs" and re.search(r"\bfn forward\b", text)
        for pattern in patterns[1:] if own_forward else patterns:
            for name in re.findall(pattern, text, re.M):
                sent.setdefault(name, rs.name)
        if rs.name == "mod.rs" and rs.parent.name == "port_models":
            block = re.search(r"pub const FORWARDED: &\[&str\] = &\[(.*?)\];", text, re.S)
            for name in re.findall(r'"(\w+)"', block.group(1) if block else ""):
                sent.setdefault(name, rs.name)
    return sent


def test_every_method_sent_to_the_plugin_host_has_a_handler() -> None:
    # A forwarded method the sidecar doesn't know answers "unknown panel method": the same
    # dead end as a 404, one hop further.
    from backend.uefn_plugins.plugin_host import panel_methods

    sent = _sent_to_the_plugin_host()
    assert len(sent) > 50, sorted(sent)  # the scan still finds the forwarders
    assert {"update_installed_plugins", "tick_plugin_checks", "media_makers"} <= set(sent)  # and the json!({"method" ones
    unknown = sorted(f"{name} ({where})" for name, where in sent.items() if name not in panel_methods.METHODS)
    assert unknown == [], f"the plugin host has no handler for: {unknown}"


def test_the_python_window_only_methods_are_never_called_by_the_page() -> None:
    called = [p.name for p in _WEB.rglob("*.ts*") if any(n in p.read_text(encoding="utf-8") for n in _PYTHON_WINDOW_ONLY)]
    assert called == [], f"the page calls a method only the deleted Python window had: {called}"
