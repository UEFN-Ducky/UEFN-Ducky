"""The Verse digest tools on both backends: one temp island keeps two digests under its
Content folder; the same call gives the same ``CallToolResult``. Nothing reaches a running
UEFN: the calls that would fall back to its listener find digests first."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from .test_tools_core import python_call

FORTNITE = """# The Fortnite module.
Fortnite := module:
    # A device that does things.
    @editable
    button_device<public> := class<concrete>(creative_device):
        # Fires when pressed.
        InteractedWithEvent<public>:listenable(agent) = external {}
        Enable<public>():void = external {}

    Devices := module:
        timer_thing<public> := class(device_base):
            Start<public>(Agent:agent)<transacts>:void = external {}
    (Agent:agent).GetFortCharacter<public>()<transacts><decides>:fort_character = external {}
    (/UnrealEngine.com/Temporary/SpatialMath:)Distance<public>(V1:vector3, V2:vector3)<reads>:float = external {}
    if (X):
color := enum:
    Red
"""

ASSETS = """Parity := module:
    M_Ground<public>:material = external {}
    P_Tower<public> := class<final>(entity):
        Height<public>:float = external {}
"""


@pytest.fixture
def island(tmp_path: Path, monkeypatch, rust_store) -> Path:
    root = tmp_path / "digest_parity_island"
    digests = root / "Content" / "Digests"
    digests.mkdir(parents=True)
    (digests / "Fortnite.digest.verse").write_text(FORTNITE, encoding="utf-8", newline="\n")
    (digests / "Parity-Assets.digest.verse").write_text(ASSETS, encoding="utf-8", newline="\r\n")
    monkeypatch.setenv("UEFN_DUCKY_PROJECT_ROOT", str(root))
    monkeypatch.delenv("UEFN_VSCODE_WORKSPACE_FOLDERS", raising=False)
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path / "no_appdata"))
    from backend.tools.verse import verse_digests

    verse_digests.clear_cache()
    return root


def _rust(rust: Any, root: Path, name: str, args: dict[str, Any]) -> dict[str, Any]:
    status, reply = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {"project_root": str(root)}})
    assert status == 200, reply
    if reply == {"error": f"{name} is not a Rust tool"}:
        pytest.skip(f"{name} is not registered in tools::table() yet")
    return reply


def _same(rust: Any, root: Path, name: str, args: dict[str, Any]) -> None:
    theirs, ours = python_call(name, args), _rust(rust, root, name, args)
    assert ours == theirs, f"{name}({args}):\nrust   {json.dumps(ours)[:2000]}\npython {json.dumps(theirs)[:2000]}"


@pytest.mark.parametrize("args", [
    {"query": "timer_thing"},
    {"query": "device", "max_results": 2},
    {"query": "Tower"},
    {"query": "external", "digest_path": "Parity-Assets.digest.verse"},
    {"query": "nothing matches this"},
])
def test_search_verse_digest(island, rust_store, args) -> None:
    _same(rust_store, island, "search_verse_digest", args)


@pytest.mark.parametrize("args", [
    {"name": "button_device"},
    {"name": "Fortnite"},
    {"name": "Distance"},
    {"name": "GetFortCharacter"},
    {"name": "Devices", "max_chars": 1000},
    {"name": "timer"},
    {"name": "zz"},
])
def test_get_verse_api(island, rust_store, args) -> None:
    _same(rust_store, island, "get_verse_api", args)


@pytest.mark.parametrize("args", [
    {},
    {"kind": "class"},
    {"digest": "assets", "name_filter": "p_"},
    {"offset": 2, "limit": 3},
])
def test_list_verse_types(island, rust_store, args) -> None:
    _same(rust_store, island, "list_verse_types", args)


@pytest.mark.parametrize("name", ["list_verse_modules", "list_verse_devices"])
def test_modules_and_devices(island, rust_store, name) -> None:
    _same(rust_store, island, name, {})
    _same(rust_store, island, name, {"digest_path": str(island / "Content" / "Digests" / "Fortnite.digest.verse")})


def test_list_verse_digests(island, rust_store) -> None:
    def without_mtime(reply: dict[str, Any]) -> dict[str, Any]:
        # The float mtime is os.stat's against the file's own clock either side; its ISO
        # form (to the second) is compared.
        body = json.loads(reply["content"][0]["text"])
        for d in body["digests"]:
            assert isinstance(d.pop("mtime"), float)
        return body

    theirs, ours = python_call("list_verse_digests", {}), _rust(rust_store, island, "list_verse_digests", {})
    assert without_mtime(ours) == without_mtime(theirs)
