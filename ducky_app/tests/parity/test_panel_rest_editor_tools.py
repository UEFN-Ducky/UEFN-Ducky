"""The project and UEFN-process tools in Rust (``panel_rest/editor_tools.rs``) against
``ducky_panel.py`` / ``window_view.py`` / ``project_switch.py``.

No UEFN, listener or Epic MCP is reached: both point at dead loopback ports, Epic's
launcher files are temp ones, the processes Rust would start or stop are recorded
(``/__rs/os/opened``), and UEFN "runs" while ``test_uefn_running`` is in the app data
folder (its text ``graceful``: it closes when asked)."""

from __future__ import annotations

import json
import os
import socket
import sys
from pathlib import Path
from typing import Any

import pytest

from backend.store.repos import settings

from .test_tools_core import first_text, python_call, rust_call

# A Mac has no UEFN: both backends point the person at their PC's Ducky instead.
pytestmark = pytest.mark.skipif(sys.platform == "darwin", reason="UEFN runs on Windows; a Mac points at the PC")

TOOLS = ("ducky_get_status", "ducky_get_local_project", "ducky_set_project", "ducky_sync_project_to_uefn",
         "ducky_launch_uefn", "ducky_close_uefn", "ducky_restart_uefn", "ducky_wait_uefn_ready",
         "ducky_publish_private_version")


def _dead_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


@pytest.fixture
def epic(tmp_path, monkeypatch) -> dict[str, Path]:
    """Epic's launcher folders with Fortnite Studio installed, set before the backend starts."""
    data, files = tmp_path / "ProgramData", tmp_path / "ProgramFiles"
    exe = tmp_path / "Studio" / "FortniteGame" / "Binaries" / "Win64" / "UnrealEditorFortnite-Win64-Shipping.exe"
    exe.parent.mkdir(parents=True)
    exe.write_bytes(b"")
    manifests = data / "Epic" / "EpicGamesLauncher" / "Data" / "Manifests"
    manifests.mkdir(parents=True)
    item = {"AppName": "Fortnite_Studio", "DisplayName": "Unreal Editor for Fortnite", "InstallLocation": str(tmp_path / "Studio"),
            "LaunchExecutable": "FortniteGame/Binaries/Win64/UnrealEditorFortnite-Win64-Shipping.exe",
            "LaunchCommand": '-epicapp=Fortnite_Studio "-a b"'}
    (manifests / "A.item").write_text(json.dumps(item), encoding="utf-8")
    files.mkdir()
    monkeypatch.setenv("PROGRAMDATA", str(data))
    monkeypatch.setenv("PROGRAMFILES", str(files))
    monkeypatch.setenv("PORT", str(_dead_port()))
    monkeypatch.setenv("DUCKY_TESTS_EPIC_MCP_URL", f"http://127.0.0.1:{_dead_port()}/mcp")
    monkeypatch.setenv("DUCKY_TESTS_UEFN_CLOSE_WAIT_S", "0.5")
    return {"data": data, "files": files, "exe": exe}


@pytest.fixture
def rust(epic, rust_store):
    status, reply = rust_store.request("/__rs/tools/list")
    names = {row["name"] for row in reply.get("tools") or []} if status == 200 else set()
    if not set(TOOLS) <= names:
        pytest.skip("editor_tools::tools() is not in tools::table() yet")
    return rust_store


@pytest.fixture
def island(tmp_path) -> Path:
    root = tmp_path / "Documents" / "Fortnite Projects" / "Smash"
    (root / "Content").mkdir(parents=True)
    (root / "Smash.uefnproject").write_text(json.dumps({"title": "Smash", "plugins": [{"name": "SmashMount", "bIsRoot": True}]}), encoding="utf-8")
    return root


def _probe(rust_store, what: str, **body: Any) -> Any:
    status, reply = rust_store.request(f"/__rs/editor_tools/{what}", body)
    assert status == 200, (what, reply)
    return reply


def _call(rust, name: str, args: dict[str, Any], chat: str = "") -> Any:
    status, reply = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {"conv_id": chat}})
    assert status == 200, reply
    return reply


def _said(reply: dict[str, Any]) -> Any:
    text = first_text(reply)
    return text if reply.get("isError") else json.loads(text)


def _opened(rust) -> list[list[str]]:
    status, reply = rust.request("/__rs/os/opened", {})
    assert status == 200, reply
    return reply


def _marker(tmp_path: Path) -> Path:
    return tmp_path / "UEFN-Ducky" / "test_uefn_running"


# ------------------------------------------------------------------ the launcher's parsers


@pytest.mark.parametrize("item", [
    {"AppName": "Fortnite_Studio", "InstallLocation": "C:/F", "LaunchExecutable": "a/b.exe", "LaunchCommand": '-x "-y z" w'},
    {"DisplayName": "Unreal Editor for Fortnite", "InstallLocation": " C:/F ", "LaunchExecutable": "b.exe"},
    {"AppName": "Fortnite", "InstallLocation": "C:/F", "LaunchExecutable": "b.exe"},
    {"AppName": "Fortnite_Studio", "InstallLocation": "", "LaunchExecutable": "b.exe"},
    [1, 2],
])
def test_an_epic_item_names_studio_as_python_reads_it(rust_store, item):
    from frontend.window_view import fortnite_studio_launch_from_item

    raw = json.dumps(item)
    theirs = fortnite_studio_launch_from_item(raw)
    assert _probe(rust_store, "item", raw=raw) == (list(theirs) if theirs else None)
    assert _probe(rust_store, "item", raw="{nope") is None


def test_launcher_dat_roots_match(rust_store):
    from frontend.window_view import fortnite_roots_from_launcher_dat

    raw = json.dumps({"InstallationList": [{"InstallLocation": "D:/Epic/Fortnite", "AppName": "x"}, {"InstallLocation": "D:/Other", "AppName": "Rocket"},
                                           {"InstallLocation": "D:/G", "ArtifactId": "Fortnite"}, 3, {"InstallLocation": " "}]})
    assert _probe(rust_store, "dat", raw=raw) == fortnite_roots_from_launcher_dat(raw)
    assert _probe(rust_store, "dat", raw="nope") == fortnite_roots_from_launcher_dat("nope") == []


@pytest.mark.parametrize("said", ["code 1234-5678-9012?v=3 copied", "1234-5678-9012?v=", "x 0000-1111-2222 y", "12-34", ""])
def test_island_codes_match(rust_store, said):
    from backend.tools.core.uefn_windows import island_code_in

    assert _probe(rust_store, "code", raw=said) == island_code_in(said)


def test_the_editor_is_found_where_python_finds_it(epic, rust_store, monkeypatch):
    from frontend.window_view import uefn_editor_launch

    exe, extra = uefn_editor_launch()
    assert _probe(rust_store, "editor_launch", programdata=str(epic["data"]), programfiles=str(epic["files"])) == [exe, extra]
    empty = epic["data"].parent / "Empty"
    assert _probe(rust_store, "editor_launch", programdata=str(empty), programfiles=str(empty)) == {
        "error": "Unreal Editor for Fortnite not found. Install UEFN from the Epic Games Launcher."}


def test_the_island_file_and_names_match(rust_store, island, tmp_path):
    from frontend.project_kind import is_island_identity, island_mount_name
    from frontend.window_view import uefnproject_path

    assert _probe(rust_store, "uefnproject", raw=str(island)) == str(uefnproject_path(island))
    assert _probe(rust_store, "uefnproject", raw=str(tmp_path)) == {"error": f"No .uefnproject in {tmp_path}"}
    assert _probe(rust_store, "mount", raw=str(island)) == island_mount_name(island) == "SmashMount"
    nested = island / "Plugins" / "Inner" / "InnerMount.uplugin"
    nested.parent.mkdir(parents=True)
    nested.write_text("{}", encoding="utf-8")
    assert is_island_identity(island, "innermount")  # the old layout names the island too
    for name in ("smashmount", "Smash", "innermount", "Other", ""):
        assert _probe(rust_store, "identity", raw=str(island), name=name) == is_island_identity(island, name)


# ------------------------------------------------------------------ the tools


def test_the_local_project_reads_as_python_reads_it(rust, island):
    settings.replace_all({"uefn_project_root": str(island)}, {})
    ours = _said(_call(rust, "ducky_get_local_project", {}))
    assert ours == json.loads(first_text(python_call("ducky_get_local_project", {})))
    assert ours["mount"] == "SmashMount" and ours["kind"] == "uefn"


@pytest.mark.parametrize("args", [{"name": "nope-zz"}, {"path": "  "}])
def test_a_project_switch_refuses_as_python_does(rust, island, args):
    settings.replace_all({"uefn_project_root": str(island)}, {})
    assert rust_call(rust, island, "ducky_set_project", args) == python_call("ducky_set_project", args)


def test_a_project_switch_by_path_selects_the_island(rust, island):
    ours = _said(_call(rust, "ducky_set_project", {"path": str(island)}))
    assert ours["path"].lower() == os.path.normpath(str(island)).lower() and ours["kind"] == "uefn"
    assert _said(_call(rust, "ducky_get_local_project", {})) == ours


def test_status_answers_offline_without_a_listener(rust, island):
    settings.replace_all({"uefn_project_root": str(island)}, {})
    ours = _said(_call(rust, "ducky_get_status", {}))
    assert ours["online"] is False and ours["plugin_connections"] == []
    assert ours["next_step"], "an agent hears what to do, not only that it is offline"


def test_a_sync_with_no_live_island_asks_for_it(rust):
    reply = _call(rust, "ducky_sync_project_to_uefn", {})
    assert reply["isError"] and first_text(reply) == (
        "Error executing tool ducky_sync_project_to_uefn: Could not read the live UEFN project — is an island map open in UEFN? "
        "Ask the user to open the island (ducky_ask_user), then end the turn.")


def test_the_person_launches_uefn_on_the_island(rust, epic, island):
    from frontend.window_view import launch_uefn_cmd, uefn_editor_launch

    _opened(rust)
    ours = _said(_call(rust, "ducky_launch_uefn", {"project": str(island)}))
    path = island / "Smash.uefnproject"
    assert ours == {"ok": True, "exe": str(epic["exe"]), "path": str(path)}
    exe, extra = uefn_editor_launch()
    assert _opened(rust) == [launch_uefn_cmd(exe, path, extra)]


def test_an_agents_launch_card_is_the_one_the_panel_answers(rust, epic, island):
    """The Allow card went to a question list the panel never answers: the launch waited forever."""
    import threading
    import time

    _opened(rust)
    out: dict[str, Any] = {}
    asking = threading.Thread(target=lambda: out.update(
        reply=_call(rust, "ducky_launch_uefn", {"project": str(island), "reason": "test"}, chat="agent-chat")))
    asking.start()
    question = None
    for _ in range(100):
        question = rust.request("/__rs/ui_rpc/pending_question", {"conv_id": "agent-chat"})[1].get("result")
        if question:
            break
        time.sleep(0.05)
    assert question, "no card in the agent's chat"
    answer = {"ok": True, "answers": {"editor_process": {"selected": ["yes"]}}}
    status, said = rust.request("/__rs/ui_rpc/respond", {"request_id": question["request_id"], "payload": answer})
    assert status == 200 and said == {"ok": True, "result": True}
    asking.join(10)
    assert _said(out["reply"])["ok"] is True
    assert len(_opened(rust)) == 1


def test_an_unknown_island_is_refused_before_anything_starts(rust):
    reply = _call(rust, "ducky_launch_uefn", {"project": "nope-zz"})
    assert reply["isError"] and "Unknown project 'nope-zz'. Known projects:" in first_text(reply)
    assert _opened(rust) == []


def test_close_when_uefn_is_not_running_kills_nothing(rust):
    _opened(rust)
    assert _said(_call(rust, "ducky_close_uefn", {})) == {"ok": True, "graceful": False, "killed": False}
    assert _opened(rust) == [["taskkill", "/IM", "UnrealEditorFortnite-Win64-Shipping.exe", "/IM", "UnrealEditorFortnite.exe", "/F"]]


def test_close_asks_first_then_kills_after_the_wait(rust, tmp_path):
    _marker(tmp_path).write_text("graceful", encoding="utf-8")
    _opened(rust)
    assert _said(_call(rust, "ducky_close_uefn", {})) == {"ok": True, "graceful": True, "killed": False}
    assert _opened(rust) == [["taskkill", "/IM", "UnrealEditorFortnite-Win64-Shipping.exe", "/IM", "UnrealEditorFortnite.exe"]]
    _marker(tmp_path).write_text("stuck", encoding="utf-8")
    assert _said(_call(rust, "ducky_close_uefn", {})) == {"ok": True, "graceful": False, "killed": True}
    assert not _marker(tmp_path).exists()


def test_waiting_on_a_folder_with_no_island_says_so(rust, tmp_path):
    folder = tmp_path / "plain"
    folder.mkdir()
    assert _said(_call(rust, "ducky_wait_uefn_ready", {"project": str(folder), "timeout": 1})) == {
        "ok": False, "error": f"Not a UEFN island: No .uefnproject in {folder}", "seconds": 0.0, "project_name": "", "project_match": False}


def test_a_restart_with_no_listener_times_out(rust, island):
    ours = _said(_call(rust, "ducky_restart_uefn", {"project": str(island), "timeout": 1}))
    assert ours["ok"] is False and ours["killed"] is False and ours["graceful"] is False
    assert ours["ready"]["ok"] is False and ours["error"] == ours["ready"]["error"]
    assert ours["error"].startswith("timed out waiting for UEFN")


def test_publish_with_no_popup_says_so(rust):
    reply = _call(rust, "ducky_publish_private_version", {"timeout": 1})
    assert not reply["isError"]
    assert _said(reply)["ok"] is False
