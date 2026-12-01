"""A plugin's Settings rows (its secrets, Allowed models, the secret Test button) answer and
push from the plugin host (``panel_methods.rs`` -> the sidecar's ``panel_method`` op) as the
app's ``PanelApiStoreMixin`` did, and stay this-PC only. Each side runs in its own process on
its own temp app data, signed out."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

from .test_plugins_panel_methods import APP, DRIVER, _env

CALLS = [
    ("set_uefn_plugin_secret", {"plugin_id": "kit", "key": "KIT_KEY", "value": "v1"}),
    ("set_uefn_plugin_secret", {"plugin_id": "kit", "key": " KIT_KEY ", "value": "  "}),
    ("set_uefn_plugin_secret", {"plugin_id": "kit", "key": "OTHER", "value": "v"}),
    ("set_uefn_plugin_secret", {"plugin_id": "kit", "key": "duckyos_account", "value": "v"}),
    ("set_uefn_plugin_secret", {"plugin_id": "gone", "key": "KIT_KEY", "value": "v"}),
    ("set_uefn_plugin_secret", {"plugin_id": "Bad Id!", "key": "KIT_KEY", "value": "v"}),
    ("set_uefn_plugin_allowed_models", {"plugin_id": "kit", "models": ["a/m1", "m2", "m2"]}),
    ("set_uefn_plugin_allowed_models", {"plugin_id": "kit"}),
    ("set_uefn_plugin_allowed_models", {"plugin_id": "Bad Id!", "models": ["m"]}),
    ("test_uefn_plugin_secret", {"plugin_id": "kit", "key": "KIT_KEY", "value": "draft"}),
    ("test_uefn_plugin_secret", {"plugin_id": "gone", "key": "KIT_KEY"}),
]


def _run(side: str, tmp: Path) -> list[dict]:
    env = _env(tmp)
    folder = tmp / "UEFN-Ducky" / "uefn_plugins" / "kit"
    folder.mkdir(parents=True, exist_ok=True)
    manifest = {"id": "kit", "label": "kit", "version": "1.0.0", "secret_keys": ["KIT_KEY", "duckyos_account"]}
    (folder / "plugin.json").write_text(json.dumps(manifest), encoding="utf-8")
    done = subprocess.run([sys.executable, "-c", DRIVER, side, json.dumps(CALLS)], cwd=APP, env=env,
                          capture_output=True, text=True, timeout=120)
    line = next((ln for ln in done.stdout.splitlines() if ln.startswith("ROWS")), "")
    assert line, done.stderr[-2000:]
    return json.loads(line[4:])


def test_the_host_answers_and_pushes_as_the_app_did(tmp_path) -> None:
    app, host = _run("app", tmp_path / "app"), _run("host", tmp_path / "host")
    for was, now in zip(app, host, strict=True):
        assert now == was, was["call"]
    # The calls did something: a saved key with its push, and both refusals.
    assert host[0] == {"call": "set_uefn_plugin_secret", "answer": {"ok": True, "plugin_id": "kit", "key": "KIT_KEY", "set": True},
                       "pushed": [{"type": "uefn_plugins_changed"}]}
    assert "not declared" in host[2]["answer"]["error"] and "reserved" in host[3]["answer"]["error"]
    assert host[6]["answer"]["ok"] is True and host[6]["pushed"] == [{"type": "uefn_plugins_changed"}]


def test_an_agent_update_refuses_as_the_app_did(tmp_path) -> None:
    """``update_agent_plugin`` with no plugin behind the agent: the app raised, the host
    answers the same text as ``{ok: False}`` (Rust turns it back into the error)."""
    driver = r"""
import json
import frontend.ui_web.panel_api  # noqa: F401 - it imports the mixins last
from backend.uefn_plugins.plugin_host import panel_methods
from frontend.ui_web.panel_chats import permissions
try:
    permissions.update_agent_plugin(None, "conv-1", "no-such-agent")
    app = None
except ValueError as exc:
    app = str(exc)
pushed = []
panel_methods.emit = pushed.append
host = panel_methods.call({"method": "update_agent_plugin", "args": {"agent": "no-such-agent"}})
info = panel_methods.call({"method": "coding_agent_permission_info", "args": {"agent_id": "no-such-agent"}})
print("ROWS" + json.dumps({"app": app, "host": host, "info": info, "pushed": pushed}))
"""
    done = subprocess.run([sys.executable, "-c", driver], cwd=APP, env=_env(tmp_path), capture_output=True, text=True, timeout=120)
    line = next((ln for ln in done.stdout.splitlines() if ln.startswith("ROWS")), "")
    assert line, done.stderr[-2000:]
    got = json.loads(line[4:])
    assert got["app"] == "Ducky can't tell which plugin adds this agent."
    assert got["host"] == {"ok": False, "error": got["app"]}
    assert got["info"] == {} and got["pushed"] == []
    rust = (APP.parent / "native_launcher/crates/backend/src/plugins/mod.rs").read_text(encoding="utf-8")
    assert '"update_agent_plugin", Method' in rust


def test_settings_stay_on_this_pc() -> None:
    """Rust forwards them to Ducky's own window only (Python's REMOTE_DENY), and the
    off-PC deny list names each."""
    src = APP.parent / "native_launcher/crates/backend/src"
    rust = (src / "plugins/panel_methods.rs").read_text(encoding="utf-8")
    deny = (src / "panel_rest/workspace.rs").read_text(encoding="utf-8")
    for name in ("set_uefn_plugin_secret", "set_uefn_plugin_allowed_models", "test_uefn_plugin_secret"):
        assert f'"{name}" => Plugin, Window;' in rust, name
        assert f'"{name}"' in deny, name
