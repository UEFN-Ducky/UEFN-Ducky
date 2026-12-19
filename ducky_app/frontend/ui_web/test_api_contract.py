"""The panel API surface (method names, parameters, defaults) is a checked-in contract.

The web UI calls these methods by name, and any other backend that serves the window has
to answer the same calls. After an intended change, regenerate api_contract.json from
ducky_app/:  python -m frontend.ui_web.test_api_contract

A method deleted from Python because Rust serves it (R7.3) stays in the contract: the
web UI still calls it, and Rust must serve it: ``rust_methods.txt``, a ``/__panel_api/<name>``
route in the UI port's ``lib.rs``, or a Ducky-Backend ``module::name => Window`` method.
"""

from __future__ import annotations

import inspect
import json
import re
from pathlib import Path

from frontend.ui_web.panel_api import PanelApi

CONTRACT = Path(__file__).with_name("api_contract.json")


def surface(cls: type = PanelApi) -> dict[str, list[str]]:
    """{method: ["conv_id", "refresh=False", ...]} for every public method, sorted."""
    out: dict[str, list[str]] = {}
    for name in sorted(dir(cls)):
        fn = getattr(cls, name, None)
        if name.startswith("_") or not callable(fn):
            continue
        params = inspect.signature(fn).parameters.values()
        out[name] = [str(p.replace(annotation=p.empty)) for p in params if p.name != "self"]
    return out


def diff(old: dict, new: dict) -> dict[str, list[str]]:
    return {
        "added": sorted(new.keys() - old.keys()),
        "removed": sorted(old.keys() - new.keys()),
        "changed": sorted(k for k in old.keys() & new.keys() if old[k] != new[k]),
    }


def _contract() -> dict:
    return json.loads(CONTRACT.read_text(encoding="utf-8"))


_CRATES = Path(__file__).resolve().parents[3] / "native_launcher" / "crates"
RUST_METHODS = _CRATES / "server" / "src" / "rust_methods.txt"


def rust_served() -> set[str]:
    """Every panel method Rust answers: the UI port's lists plus the backend's window-lane methods."""
    served = set(RUST_METHODS.read_text(encoding="utf-8").split())
    served |= set(re.findall(r'"/__panel_api/(\w+)"', (_CRATES / "server" / "src" / "lib.rs").read_text(encoding="utf-8")))
    for rs in (_CRATES / "backend" / "src").rglob("*.rs"):
        served |= set(re.findall(r"\b\w+::(\w+)\s*=>\s*Window\b", rs.read_text(encoding="utf-8")))
    return served


def rust_only(contract: dict) -> dict[str, list[str]]:
    """The contract's methods Python no longer has: each one Rust's to serve."""
    return {name: params for name, params in contract.items() if not hasattr(PanelApi, name)}


def test_surface_matches_the_contract() -> None:
    contract = _contract()
    gone = rust_only(contract)
    d = diff({k: v for k, v in contract.items() if k not in gone}, surface())
    assert not any(d.values()), f"PanelApi changed: {d}. Regenerate: python -m frontend.ui_web.test_api_contract"
    assert sorted(set(gone) - rust_served()) == [], "gone from Python and not served by Rust"


# The panel methods only Python serves. Port one to Rust, then take it off; a new method
# must be served by Rust from the start.
STILL_PYTHON_METHODS = frozenset({
    # The Python window's lane (Mac, Linux, Windows' fallback window).
    "begin_native_window_move", "begin_native_window_resize", "bind_tk_root", "bind_window",
    "browser_clear_browsing_data", "browser_pane_close", "browser_pane_command", "browser_pane_hide_all",
    "browser_pane_list", "browser_pane_navigate", "browser_pane_open", "browser_pane_set_bounds",
    "browser_pane_snapshot", "browser_pane_state", "browser_runtime_info", "browser_site_security",
    "capture_list_shield", "consume_dropped_file_paths", "get_window_bounds", "hide_window",
    "is_window_maximized", "minimize_window", "native_capture_start", "native_capture_stop",
    "native_menu_pick", "open_devtools", "pick_project_path", "set_window_bounds", "snip_screen",
    "toggle_maximize", "uses_native_window_chrome", "window_box", "window_input",
    # Windows speech to text.
    "voice_open_windows_settings", "voice_win_stt_cancel", "voice_win_stt_poll", "voice_win_stt_prewarm",
    "voice_win_stt_start", "voice_win_stt_stop",
    # MCP config and plugin secrets.
    "get_mcp_config", "set_mcp_config", "set_uefn_plugin_allowed_models", "set_uefn_plugin_secret",
    "test_uefn_plugin_secret",
    # Settings.
    "test_key",
})


def test_every_method_is_served_by_rust_or_on_the_still_python_list() -> None:
    served = rust_served()
    contract = _contract()
    unported = sorted(n for n in contract if n not in served and n not in STILL_PYTHON_METHODS)
    assert unported == [], f"panel methods only Python serves; port them or add to STILL_PYTHON_METHODS: {unported}"
    stale = sorted(n for n in STILL_PYTHON_METHODS if n in served or n not in contract)
    assert stale == [], f"served by Rust or gone, take off STILL_PYTHON_METHODS: {stale}"


def test_an_added_removed_or_changed_method_is_named() -> None:
    old = {"keep": ["a"], "gone": [], "edit": ["a"]}
    new = {"keep": ["a"], "edit": ["a", "b=1"], "fresh": []}
    assert diff(old, new) == {"added": ["fresh"], "removed": ["gone"], "changed": ["edit"]}


def test_a_new_method_on_the_class_shows_as_added() -> None:
    class Wider(PanelApi):
        def brand_new(self, conv_id: str, refresh: bool = False) -> None: ...

    assert surface(Wider)["brand_new"] == ["conv_id", "refresh=False"]
    assert diff(_contract(), surface(Wider))["added"] == ["brand_new"]


if __name__ == "__main__":
    CONTRACT.write_text(json.dumps(dict(sorted({**rust_only(_contract()), **surface()}.items())), indent=1) + "\n", encoding="utf-8")
    print(f"{CONTRACT.name}: {len(surface())} methods")
