"""The UEFN listener tools, Python's (``@plugin_mcp_tool("uefn")`` wrappers and the system
listener tools) and Rust's (``src/tools_uefn``): the params each sends and the text it answers.

Only a stand-in listener on 127.0.0.1 is reached, never a running UEFN or a real island.
"""

from __future__ import annotations

import ast
import functools
import importlib
import inspect
import re
import typing
from pathlib import Path
from typing import Any

import pytest

from .parity_harness import RustBackend, backend_exe
from .test_bridge import FakeListener, PythonBridge

ROOT = Path(__file__).resolve().parents[2]
SIMPLE_RS = ROOT.parent / "native_launcher/crates/backend/src/tools_uefn/simple.rs"
HAND_PORTED = ["execute_python", "listener_command", "reload_listener", "shutdown", "spawn_actor", "set_actor_transform"]


@functools.cache
def _modules() -> dict[str, str]:
    """Tool name -> the module that defines it."""
    found: dict[str, str] = {}
    tools = ROOT / "backend/tools"
    for path in tools.rglob("*.py"):
        if path.name.startswith("test_"):
            continue
        module = "backend.tools." + ".".join(path.relative_to(tools).with_suffix("").parts)
        for node in ast.walk(ast.parse(path.read_text(encoding="utf-8"))):
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.decorator_list:
                found.setdefault(node.name, module)
    return found


def _python_tool(name: str):
    return getattr(importlib.import_module(_modules()[name]), name)


def _simple_names() -> list[str]:
    return re.findall(r'Simple \{ name: "([a-z0-9_]+)"', SIMPLE_RS.read_text(encoding="utf-8"))


def _sample(annotation: Any) -> Any:
    """A valid value for a required argument of this annotation."""
    origin = typing.get_origin(annotation)
    if origin is typing.Union or str(origin) == "types.UnionType":
        annotation = next(a for a in typing.get_args(annotation) if a is not type(None))
        origin = typing.get_origin(annotation)
    if annotation is str:
        return "x"
    if annotation is int:
        return 2
    if annotation is float:
        return 1.5
    if annotation is bool:
        return True
    if annotation is list or origin is list:
        inner = (typing.get_args(annotation) or (str,))[0]
        return [_sample(inner)]
    if annotation is dict or origin is dict:
        return {"k": "v"}
    return "x"


def _required_args(fn) -> dict[str, Any]:
    sig = inspect.signature(inspect.unwrap(fn), eval_str=True)
    return {n: _sample(p.annotation) for n, p in sig.parameters.items() if p.default is inspect.Parameter.empty}


class PythonTools:
    """Calls the Python function itself: arguments are already the annotated types, as
    pydantic would hand them over."""

    def __init__(self, monkeypatch, listener: FakeListener) -> None:
        from backend.tools.support import plugin_gate

        self.bridge = PythonBridge(monkeypatch)
        self.bridge.client.set_port_override(listener.port)
        monkeypatch.setattr(plugin_gate, "require_plugin", lambda plugin_id: None)

    def call(self, name: str, args: dict) -> str:
        try:
            return str(_python_tool(name)(**args))
        except Exception as exc:  # FastMCP's ToolError text
            return f"Error executing tool {name}: {exc}"

    def close(self) -> None:
        self.bridge.close()


class RustTools:
    def __init__(self, backend: RustBackend, listener: FakeListener) -> None:
        self.backend, self.port = backend, listener.port

    def call(self, name: str, args: dict) -> str:
        status, reply = self.backend.request(f"/__rs/tools_uefn/call/{name}", {"args": args, "port": self.port})
        assert status == 200, reply
        assert "error" not in reply, reply
        return reply["content"][0]["text"]

    def close(self) -> None:
        self.backend.close()


@pytest.fixture
def listener():
    fake = FakeListener()
    yield fake
    fake.close()


@pytest.fixture
def both(monkeypatch, tmp_path, listener):
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend` in native_launcher/")
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    python, rust = PythonTools(monkeypatch, listener), RustTools(RustBackend(exe), listener)
    yield python, rust
    listener.release.set()
    python.close()
    rust.close()


def _same(both, listener: FakeListener, name: str, args: dict) -> str:
    python, rust = both
    before = len(listener.calls)
    py_text = python.call(name, args)
    py_sent = [(c.get("command"), c.get("params")) for c in listener.calls[before:]]
    before = len(listener.calls)
    rs_text = rust.call(name, args)
    rs_sent = [(c.get("command"), c.get("params")) for c in listener.calls[before:]]
    assert rs_sent == py_sent, name
    # The stand-in counts each command, so the second backend's count is one more.
    assert re.sub(r'"count":\d+', "", rs_text) == re.sub(r'"count":\d+', "", py_text), name
    return py_text


# import_asset: Rust looks at the file first, so it needs a real one (below).
@pytest.mark.parametrize("name", [n for n in _simple_names() if n != "import_asset"])
def test_every_generated_tool_sends_and_answers_as_python(both, listener, name) -> None:
    _same(both, listener, name, _required_args(_python_tool(name)))


@pytest.mark.parametrize("past_verse_errors", [False, True])
def test_an_import_is_sent_the_same_and_never_saved_past_verse_errors(both, listener, tmp_path, past_verse_errors) -> None:
    picture = tmp_path / "a picture é.png"
    picture.write_bytes(b"png")
    if past_verse_errors:
        skip = tmp_path / "UEFN-Ducky" / "uefn_verse_skip.json"
        skip.parent.mkdir(exist_ok=True)
        skip.write_text('{"uefn_pids": []}', encoding="utf-8")
    _same(both, listener, "import_asset", {"source_file": str(picture), "destination_path": "/P/Textures"})
    assert listener.calls[-1]["params"].get("save") is (False if past_verse_errors else None)


def test_a_broken_model_never_reaches_uefn(both, listener, tmp_path) -> None:
    _python, rust = both
    half = tmp_path / "half.fbx"
    half.write_bytes(b"Kaydara FBX Binary  \0\x1a\0" + (7400).to_bytes(4, "little") + b"\xff" * 40)
    before = len(listener.calls)
    for name, args in [("import_asset", {}), ("listener_command", {})]:
        params = {"source_file": str(half), "destination_path": "/P/Meshes"}
        said = rust.call(name, params if name == "import_asset" else {"command": "import_asset", "params": params})
        assert "half.fbx is cut off: its end is missing. Export or download it again." in said
    assert len(listener.calls) == before


@pytest.mark.parametrize("name", ["get_all_actors", "spawn_actor", "set_actor_transform"])
def test_pretty_and_defaults(both, listener, name) -> None:
    args = {**_required_args(_python_tool(name)), "pretty": True}
    _same(both, listener, name, args)


@pytest.mark.parametrize("args", [
    {"actor_class": "item_granter_device"},
    {"asset_path": "/Game/A.A_C", "actor_class": "trigger_device", "location": [1.0, 2.0, 3.0], "tags": ["t"]},
    {"asset_path": "/Game/A.A_C", "label": "L", "folder": "F", "select": True, "rotation": [0.0, 90.0, 0.0]},
])
def test_spawn_actor(both, listener, args) -> None:
    _same(both, listener, "spawn_actor", args)


@pytest.mark.parametrize("args", [
    {"actor_path": "PersistentLevel.BP_Creative_Button_C_3", "scale": [2.0, 1.0, 1.0]},
    {"actor_path": "PersistentLevel.BP_Creative_Button_C_3", "scale": [1.0, 1.0, 1.0], "location": [0.0, 0.0, 5.0]},
    {"actor_path": "PersistentLevel.SM_Rock_2", "scale": [2.0, 2.0, 2.0]},
])
def test_set_actor_transform(both, listener, args) -> None:
    _same(both, listener, "set_actor_transform", args)


@pytest.mark.parametrize("name,args", [
    ("listener_command", {"command": "get_level_info"}),
    ("listener_command", {"command": "spawn_actor", "params": {"a": 1}}),
    ("listener_command", {"command": "ducky_revert_run", "params": {}}),
    ("listener_command", {"command": "fail_cmd"}),
    ("execute_python", {"code": "print(1)"}),
    ("reload_listener", {}),
    ("shutdown", {"pretty": True}),
])
def test_system_listener_tools(both, listener, name, args) -> None:
    _same(both, listener, name, args)


def test_the_rust_table_is_every_simple_python_tool_and_the_hand_ports() -> None:
    names = _simple_names()
    assert len(names) == len(set(names))
    for name in names + HAND_PORTED:
        assert name in _modules(), name
