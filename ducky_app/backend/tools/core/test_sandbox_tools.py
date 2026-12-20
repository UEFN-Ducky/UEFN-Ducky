"""The sandbox tools Python registers are the ones ``tool_contract.json`` lists, with the same
arguments, and none lets a caller pick whose sandbox it acts on."""

from __future__ import annotations

import json
from pathlib import Path

import backend.tools.core.sandbox_tools
from backend.server import mcp

CONTRACT = Path(__file__).resolve().parents[1] / "tool_contract.json"
# The Rust catalog's UNSCOPED_ARGS (mcp/catalog.rs): the chat comes from the run, never an argument.
UNSCOPED_ARGS = ("conv_id", "chat_id", "owner", "project", "all_chats")


def _registered() -> dict[str, dict]:
    return {n: t.parameters for n, t in mcp._tool_manager._tools.items() if n.startswith("sandbox_")}


def _contract() -> dict[str, dict]:
    data = json.loads(CONTRACT.read_text(encoding="utf-8"))
    return {n: t["input"] for n, t in data.items() if n.startswith("sandbox_")}


def test_each_contract_sandbox_tool_is_registered_once() -> None:
    registered, contract = _registered(), _contract()
    assert sorted(registered) == sorted(contract)
    assert len(registered) == 36  # 34 + sandbox_volume_attach / sandbox_volume_detach
    source = Path(backend.tools.core.sandbox_tools.__file__).read_text(encoding="utf-8")
    for name, schema in registered.items():
        assert source.count(f"def {name}(") == 1, name
        assert set(schema["properties"]) == set(contract[name]["properties"]), name
        assert sorted(schema.get("required", [])) == sorted(contract[name].get("required", [])), name


def test_no_sandbox_tool_takes_a_chat_id() -> None:
    for name, schema in _registered().items():
        taken = [arg for arg in UNSCOPED_ARGS if arg in schema["properties"]]
        assert not taken, f"{name} takes {taken}"


def test_sandbox_run_takes_image_and_trace() -> None:
    props = _registered()["sandbox_run"]["properties"]
    assert props["image"]["default"] == "" and props["image"]["type"] == "string"
    assert props["trace"]["default"] is False and props["trace"]["type"] == "boolean"
    assert "command" in _registered()["sandbox_run"]["required"]
