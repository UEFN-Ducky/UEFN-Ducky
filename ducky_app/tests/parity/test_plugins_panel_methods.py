"""The Store, plugin data, scope and live panel methods the Rust backend sends to the plugin
host (``panel_methods.rs`` -> the sidecar's ``panel_method`` op) answer and push as the app's
``PanelApiStoreMixin`` did. Each side runs in its own process on its own temp app data,
signed out: nothing reaches a site or the person's plugins."""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

APP = Path(__file__).resolve().parents[2]

CALLS = [
    ("plugin_cache_set", {"plugin_id": "p1", "key": "k", "data": {"a": 1}}),
    ("plugin_cache_get", {"plugin_id": "p1", "key": "k"}),
    ("plugin_cache_clear", {"plugin_id": "p1", "key": "k"}),
    ("plugin_cache_get", {"plugin_id": "p1", "key": "k"}),
    ("plugin_prefs_set", {"plugin_id": "p1", "prefs": {"x": 2}}),
    ("plugin_prefs_get_all", {}),
    ("get_uefn_plugin_secret_labels", {"plugin_id": "missing"}),
    ("set_uefn_plugin_enabled", {"plugin_id": "missing", "enabled": True}),
    ("uninstall_uefn_plugin", {"plugin_id": "missing"}),
    ("install_uefn_plugin_bytes", {"b64": "bm90IGEgemlw"}),
    ("plugin_scope_set_all", {"scope_id": ""}),
    ("plugin_scope_set_all", {"scope_id": "team-1"}),
    ("plugin_scope_retry", {"plugin_id": "p1"}),
    ("plugin_scope_drop", {"plugin_id": "p1", "kind": "doc", "key": "k"}),
    ("plugin_scope_set", {"plugin_id": "p1", "scope_id": "personal"}),
]

DRIVER = r"""
import json, sys
calls = json.loads(sys.argv[2])
pushed = []
if sys.argv[1] == "app":
    import frontend.ui_web.panel_api  # noqa: F401 - it imports the mixin last
    from frontend.ui_web.panel_api_store import PanelApiStoreMixin

    class Panel(PanelApiStoreMixin):
        def _push_panel(self, event):
            pushed.append(event)

    panel = Panel()
    run = lambda name, args: getattr(panel, name)(**args)
else:
    from backend.uefn_plugins.plugin_host import panel_methods

    panel_methods.emit = pushed.append
    run = lambda name, args: panel_methods.call({"method": name, "args": args})
rows = []
for name, args in calls:
    pushed.clear()
    try:
        answer = run(name, args)
    except Exception as exc:
        answer = {"raised": type(exc).__name__, "error": str(exc)}
    rows.append({"call": name, "answer": answer, "pushed": list(pushed)})
print("ROWS" + json.dumps(rows, default=str, sort_keys=True))
"""


def _env(tmp: Path) -> dict[str, str]:
    tmp.mkdir(parents=True, exist_ok=True)
    return {**os.environ, "LOCALAPPDATA": str(tmp), "APPDATA": str(tmp), "DUCKY_TESTS_ISOLATED_APPDATA": "1",
            "PYTHONPATH": str(APP), "DUCKYOS_BASE_URL": "https://127.0.0.1:9"}


def _run(side: str, tmp: Path) -> list[dict]:
    done = subprocess.run([sys.executable, "-c", DRIVER, side, json.dumps(CALLS)], cwd=APP, env=_env(tmp),
                          capture_output=True, text=True, timeout=120)
    line = next((ln for ln in done.stdout.splitlines() if ln.startswith("ROWS")), "")
    assert line, done.stderr[-2000:]
    return json.loads(line[4:])


def test_the_host_answers_and_pushes_as_the_app_did(tmp_path) -> None:
    app, host = _run("app", tmp_path / "app"), _run("host", tmp_path / "host")
    for was, now in zip(app, host, strict=True):
        assert now == was, was["call"]
    # The calls did something: a cache round trip and a refused switch.
    assert host[1]["answer"] == {"ok": True, "data": {"a": 1}}
    assert host[10]["answer"] == {"ok": False, "error": "Pick Local or a team."}
    assert host[13]["answer"] == {"ok": False, "error": "This plugin's data isn't shared."}


@pytest.fixture
def sidecar(tmp_path):
    with subprocess.Popen(
        [sys.executable, "-m", "backend.uefn_plugins.plugin_host.sidecar", "--plugin-host", "--skip", "nothing"],
        cwd=APP, env=_env(tmp_path), stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
    ) as proc:  # its exit closes the pipes and reaps it
        yield proc
        proc.kill()


def _ask(proc, request: dict, events: list[dict]) -> dict:
    proc.stdin.write(json.dumps(request) + "\n")
    proc.stdin.flush()
    while True:
        row = json.loads(proc.stdout.readline())
        if row.get("t") == "event":
            events.append(row["event"])
        elif row.get("id") == request["id"]:
            return row


def test_the_sidecar_op_runs_them(sidecar) -> None:
    events: list[dict] = []
    saved = _ask(sidecar, {"id": 1, "op": "panel_method", "method": "plugin_cache_set",
                           "args": {"plugin_id": "p1", "key": "k", "data": {"a": 1}}}, events)
    assert saved == {"id": 1, "ok": True, "result": {"ok": True}}
    got = _ask(sidecar, {"id": 2, "op": "panel_method", "method": "plugin_cache_get", "args": {"plugin_id": "p1", "key": "k"}}, events)
    assert got["result"] == {"ok": True, "data": {"a": 1}}
    gone = _ask(sidecar, {"id": 3, "op": "panel_method", "method": "uninstall_uefn_plugin", "args": {"plugin_id": "missing"}}, events)
    assert gone["result"] == {"ok": False, "error": "UEFN plugin not found: missing"}
    refused = _ask(sidecar, {"id": 5, "op": "panel_method", "method": "nope", "args": {}}, events)
    assert refused == {"id": 5, "ok": False, "error": "unknown panel method: 'nope'"}


def test_a_push_goes_to_emit(monkeypatch) -> None:
    from backend.uefn_plugins.plugin_host import panel_methods

    pushed: list[dict] = []
    monkeypatch.setattr(panel_methods, "emit", pushed.append)
    monkeypatch.setitem(panel_methods.METHODS, "probe", lambda: panel_methods._push({"type": "x"}) or {"ok": True})
    assert panel_methods.call({"method": "probe"}) == {"ok": True}
    assert pushed == [{"type": "x"}]


def test_installed_plugins_update_with_nobody_clicking(monkeypatch) -> None:
    """The backend's own pass (``plugins/updates.rs``): a real one each time, and the windows
    hear of it when something was updated."""
    from backend.uefn_plugins.plugin_host import panel_methods
    from frontend import duckyos_account

    pushed: list[dict] = []
    forced: list[bool] = []
    answers = iter([{"ok": True, "updated": []}, {"ok": True, "updated": ["uefn"]}])
    monkeypatch.setattr(panel_methods, "emit", pushed.append)
    monkeypatch.setattr(duckyos_account, "auto_apply_store_updates", lambda *, force=False: forced.append(force) or next(answers))
    asked = {"method": "update_installed_plugins", "args": {}}
    assert panel_methods.call(asked)["updated"] == [] and pushed == []
    assert panel_methods.call(asked)["updated"] == ["uefn"] and pushed == [{"type": "uefn_plugins_changed"}]
    assert forced == [True, True]


def test_rust_lists_every_moved_method() -> None:
    """``panel_methods.rs``'s table and the host's METHODS name the same methods."""
    from backend.uefn_plugins.plugin_host import panel_methods

    src = APP.parent / "native_launcher/crates/backend/src"
    rust = (src / "plugins/panel_methods.rs").read_text(encoding="utf-8")
    table = rust.split("forwarded! {", 1)[1].split("\n}\n", 1)[0]
    names = {line.split('"')[1] for line in table.splitlines() if line.strip().startswith('"')}
    assert names <= set(panel_methods.METHODS), sorted(names - set(panel_methods.METHODS))
    # The rest are called by name from the Rust module that owns them (live/rtc.rs sends
    # rtc_reply / rtc_event, ai_drafts.rs the ai_plugin_* work, host_cache.rs
    # plugin_cache_where, panel_methods.rs's own wrappers outside the table such as
    # tick_plugin_checks, ...): each must be named in Rust outside the table.
    outside = rust.replace(table, "")
    others = "\n".join([outside] + [p.read_text(encoding="utf-8") for p in src.rglob("*.rs") if p.name != "panel_methods.rs"])
    # Not wired yet: the nested-MCP client (mcp/**, R4) is to call it after a nested tool.
    waiting = {"auto_storage_after_nested_tool"}
    unowned = sorted(m for m in set(panel_methods.METHODS) - names - waiting if f'"{m}"' not in others)
    assert not unowned, f"host methods no Rust code calls: {unowned}"
    assert '"rtc_reply"' in others and '"rtc_event"' in others


def test_rtc_reply_and_event_reach_the_bridge(monkeypatch) -> None:
    """``live/rtc.rs`` sends the window's answers and news to the host as these two methods."""
    from backend.uefn_plugins import rtc
    from backend.uefn_plugins.plugin_host import panel_methods

    seen: list[tuple] = []

    class Fake:
        def reply(self, rid, result):
            seen.append(("reply", rid, result))
            return rid == "r1"

        def event(self, peer, kind, payload):
            seen.append(("event", peer, kind, payload))

    monkeypatch.setattr(rtc, "bridge", lambda: Fake())
    assert {"rtc_reply", "rtc_event"} <= set(panel_methods.METHODS)
    assert panel_methods.rtc_reply("r1", {"ok": True}) is True and panel_methods.rtc_reply(None) is False
    assert panel_methods.rtc_event("peer-a", "state", {"state": "open"}) is None
    assert seen == [("reply", "r1", {"ok": True}), ("reply", "", None), ("event", "peer-a", "state", {"state": "open"})]
