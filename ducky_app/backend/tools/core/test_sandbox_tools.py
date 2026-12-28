"""The sandbox tools Python registers are the ones ``tool_contract.json`` lists, with the same
arguments, and none lets a caller pick whose sandbox it acts on."""

from __future__ import annotations

import json
import re
import urllib.error
import urllib.request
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
    assert len(registered) == 50  # 44 + stack_job / k8s_port / template / connections / image_save / disk
    source = Path(backend.tools.core.sandbox_tools.__file__).read_text(encoding="utf-8")
    for name, schema in registered.items():
        assert source.count(f"def {name}(") == 1, name
        assert set(schema["properties"]) == set(contract[name]["properties"]), name
        assert sorted(schema.get("required", [])) == sorted(contract[name].get("required", [])), name


def test_no_sandbox_tool_takes_a_chat_id() -> None:
    for name, schema in _registered().items():
        taken = [arg for arg in UNSCOPED_ARGS if arg in schema["properties"]]
        assert not taken, f"{name} takes {taken}"


def test_a_secret_value_in_a_build_call_is_refused(monkeypatch) -> None:
    tools, sent = backend.tools.core.sandbox_tools, []
    monkeypatch.setattr(tools, "_forward", lambda call, **args: sent.append((call, args)) or {"ok": True})
    for value in ("npm=abc", "id=npm,src=/x", "", "npm\n"):
        out = json.loads(tools.sandbox_image_build("work/api", "api:1", secrets=["pip", value]))
        assert out == {"ok": False, "error": tools._SECRET_NAMES_ONLY}, value
    assert sent == []
    assert json.loads(tools.sandbox_image_build("work/api", "api:1", secrets=["npm"], ssh=True))["ok"] is True
    assert sent[0][0] == "image_build" and sent[0][1]["secrets"] == ["npm"] and sent[0][1]["ssh"] is True


def test_a_cluster_stop_keeps_it_unless_remove_is_said(monkeypatch) -> None:
    tools, sent = backend.tools.core.sandbox_tools, []
    monkeypatch.setattr(tools, "_forward", lambda call, **args: sent.append((call, args)) or {"ok": True})
    tools.sandbox_k8s_stop()
    tools.sandbox_k8s_stop(remove=True)
    assert sent == [("k8s_stop", {"remove": False}), ("k8s_stop", {"remove": True})]
    said = json.loads(CONTRACT.read_text(encoding="utf-8"))["sandbox_k8s_stop"]["description"]
    assert " ".join((tools.sandbox_k8s_stop.__doc__ or "").split()) == " ".join(said.split())


def test_a_cut_call_and_a_closed_window_give_different_sentences(monkeypatch) -> None:
    from frontend.ui_web.agent_turns import push

    tools = backend.tools.core.sandbox_tools
    monkeypatch.setattr(push, "_in_bridge_process", lambda: True)

    def said(exc: Exception) -> str:
        def answer(*_a, **_k):
            raise exc

        monkeypatch.setattr(urllib.request, "urlopen", answer)
        out = tools._forward("clone", conv_id="chat-1", repo="a/b")
        assert out["ok"] is False
        return out["error"]

    def http(code: int) -> urllib.error.HTTPError:
        return urllib.error.HTTPError("http://127.0.0.1", code, "no", {}, None)

    for cut in (http(504), TimeoutError("timed out")):
        text = said(cut)
        assert "Is Ducky open?" not in text
        assert "sandbox_clone took longer" in text and "sandbox_output" in text and "sandbox_job_status" in text
    assert "Is Ducky open?" in said(urllib.error.URLError(ConnectionRefusedError(10061, "refused")))
    assert "Is Ducky open?" not in said(http(403))


def test_a_caller_waits_as_long_as_each_tool_may_take() -> None:
    catalog = Path(__file__).resolve().parents[4] / "native_launcher/crates/backend/src/mcp/catalog.rs"
    rows = catalog.read_text(encoding="utf-8").split("pub const SANDBOX_TOOLS", 1)[1].split("\n];", 1)[0]
    limits = re.findall(r'SandboxTool \{ name: "sandbox_(\w+)".*?timeout_s: ([\d_]+)', rows, re.S)
    assert len(limits) > 30
    waits = backend.tools.core.sandbox_tools._TIMEOUTS
    short = {name: limit for name, limit in limits if waits.get(name, 180.0) <= float(limit)}
    assert not short, short
    assert waits["output"] > 1800.0  # sandbox_output(wait_for=...) waits up to that


def test_sandbox_run_takes_image_and_trace() -> None:
    props = _registered()["sandbox_run"]["properties"]
    assert props["image"]["default"] == "" and props["image"]["type"] == "string"
    assert props["trace"]["default"] is False and props["trace"]["type"] == "boolean"
    assert "command" in _registered()["sandbox_run"]["required"]
